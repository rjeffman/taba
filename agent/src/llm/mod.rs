//! OpenAI-compatible chat-completions client.
//!
//! One endpoint shape: `POST {base_url}/chat/completions` with bearer
//! auth. Retries on connect errors, timeouts, `429`, and `5xx` with
//! exponential backoff; other `4xx` fail fast. Requests are blocking.
//! The HTTP transport is behind the [`Transport`] trait so tests (and
//! future embedders) can script responses without sockets.

pub mod openai;

pub use openai::{ChatCompletionResponse, ChatMessage, Role};

use std::time::Duration;

/// Resolved settings for one LLM role (specialist, synthesizer, ...).
#[derive(Debug, Clone)]
pub struct LlmConfig {
    pub base_url: String,
    /// Model to request; `None` asks the provider to use its default
    /// model (the `model` field is omitted from the request).
    pub model: Option<String>,
    pub temperature: f32,
    pub max_tokens: Option<u32>,
    /// Request `response_format: {"type": "json_object"}`.
    pub json_mode: bool,
    pub timeout: Duration,
    pub max_retries: u32,
    pub retry_base_delay: Duration,
}

impl LlmConfig {
    pub fn new(base_url: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            model: Some(model.into()),
            temperature: 0.0,
            max_tokens: None,
            json_mode: true,
            timeout: Duration::from_secs(120),
            max_retries: 3,
            retry_base_delay: Duration::from_millis(500),
        }
    }
}

#[derive(Debug, Clone)]
pub enum LlmError {
    /// HTTP status with (truncated) response body.
    Http(u16, String),
    Network(String),
    Timeout,
}

impl std::fmt::Display for LlmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LlmError::Http(code, body) => write!(f, "provider returned HTTP {code}: {body}"),
            LlmError::Network(msg) => write!(f, "network error: {msg}"),
            LlmError::Timeout => write!(f, "request timed out"),
        }
    }
}

impl std::error::Error for LlmError {}

impl LlmError {
    fn is_retryable(&self) -> bool {
        match self {
            LlmError::Network(_) | LlmError::Timeout => true,
            LlmError::Http(code, _) => *code == 429 || *code >= 500,
        }
    }
}

/// One chat-completions round trip: POST `url` with `body` (serialized
/// JSON), returning the response body text. `Send + Sync` is required
/// because clients are shared across fan-out worker threads.
pub trait Transport: Send + Sync {
    fn send(&self, url: &str, body: &str) -> Result<String, LlmError>;
}

/// Blocking reqwest transport with bearer auth and per-request timeout.
pub struct HttpTransport {
    http: reqwest::blocking::Client,
    api_key: Option<String>,
}

impl HttpTransport {
    pub fn new(timeout: Duration, api_key: Option<String>) -> anyhow::Result<Self> {
        let http = reqwest::blocking::Client::builder().timeout(timeout).build()?;
        Ok(Self { http, api_key })
    }
}

impl Transport for HttpTransport {
    fn send(&self, url: &str, body: &str) -> Result<String, LlmError> {
        let mut request = self.http.post(url).body(body.to_owned());
        if let Some(key) = &self.api_key {
            request = request.bearer_auth(key);
        }
        let response = request.send().map_err(|e| {
            if e.is_timeout() {
                LlmError::Timeout
            } else {
                LlmError::Network(e.to_string())
            }
        })?;
        let status = response.status();
        if !status.is_success() {
            let mut body = response.text().unwrap_or_default();
            if body.len() > 512 {
                body.truncate(512);
            }
            return Err(LlmError::Http(status.as_u16(), body));
        }
        response.text().map_err(|e| LlmError::Network(e.to_string()))
    }
}

/// Result of one successful completion call.
#[derive(Debug, Clone)]
pub struct LlmOutput {
    pub content: String,
    pub model: String,
    pub attempts: u32,
    pub latency: Duration,
    pub usage: Option<openai::Usage>,
    /// Finish reason of the first choice, when reported.
    pub finish_reason: Option<String>,
}

pub struct LlmClient {
    transport: Box<dyn Transport>,
    config: LlmConfig,
    url: String,
}

impl LlmClient {
    pub fn new(config: LlmConfig, api_key: Option<String>) -> anyhow::Result<Self> {
        let transport = HttpTransport::new(config.timeout, api_key)?;
        Ok(Self::with_transport(config, Box::new(transport)))
    }

    /// Build a client over a custom transport (tests, embedders).
    pub fn with_transport(config: LlmConfig, transport: Box<dyn Transport>) -> Self {
        let url = openai::chat_url(&config.base_url);
        Self { transport, config, url }
    }

    pub fn config(&self) -> &LlmConfig {
        &self.config
    }

    /// Run one chat completion, retrying retryable failures.
    pub fn complete(&self, messages: &[ChatMessage]) -> Result<LlmOutput, LlmError> {
        let body = openai::build_request_body(&self.config, messages);
        let started = std::time::Instant::now();
        let mut attempt: u32 = 0;
        loop {
            attempt += 1;
            let result = self.transport.send(&self.url, &body).and_then(|text| {
                openai::parse_response(&text)
                    .map_err(|e| LlmError::Network(format!("invalid response body: {e}")))
            });
            match result {
                Ok(response) => {
                    return Ok(LlmOutput {
                        content: response
                            .choices
                            .first()
                            .and_then(|c| c.message.content.clone())
                            .unwrap_or_default(),
                        model: response.model,
                        attempts: attempt,
                        latency: started.elapsed(),
                        usage: response.usage,
                        finish_reason: response.choices.first().and_then(|c| c.finish_reason.clone()),
                    });
                }
                Err(err) if err.is_retryable() && attempt <= self.config.max_retries => {
                    let backoff = self
                        .config
                        .retry_base_delay
                        .saturating_mul(2u32.saturating_pow(attempt - 1));
                    std::thread::sleep(backoff);
                }
                Err(err) => return Err(err),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retryable_classification() {
        assert!(LlmError::Network("x".into()).is_retryable());
        assert!(LlmError::Timeout.is_retryable());
        assert!(LlmError::Http(429, String::new()).is_retryable());
        assert!(LlmError::Http(503, String::new()).is_retryable());
        assert!(!LlmError::Http(400, String::new()).is_retryable());
        assert!(!LlmError::Http(401, String::new()).is_retryable());
    }
}
