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
    /// Cap on completion tokens per round; `None` omits the field from
    /// the request. Sized above any legitimate (bounded-JSON) answer so
    /// it only ever stops runaway generation; hitting it surfaces as
    /// [`LlmError::Truncated`] rather than a silently cut-off reply.
    pub max_output_tokens: Option<u32>,
    /// Thinking depth to request from reasoning models
    /// (`reasoning_effort`: "minimal"|"low"|"medium"|"high"|"xhigh").
    /// `None` omits the field so the provider default applies. Not
    /// validated locally: providers that don't support it ignore or
    /// reject it.
    pub reasoning_effort: Option<String>,
    /// Request `response_format: {"type": "json_object"}`.
    pub json_mode: bool,
    /// Stream the response over SSE (`"stream": true`). Streaming gives
    /// the caller per-delta progress and avoids waiting for the entire
    /// (possibly long, reasoning-heavy) generation before first feedback.
    pub stream: bool,
    /// Tools (skill scripts) offered to the model; serialized as the
    /// request's `tools` + `tool_choice: "auto"` fields. `None` (the
    /// default) keeps tool-free requests byte-identical.
    pub tools: Option<Vec<openai::ToolDef>>,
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
            max_output_tokens: None,
            reasoning_effort: None,
            json_mode: true,
            stream: true,
            tools: None,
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
    /// The provider stopped the completion at the output token cap
    /// (`finish_reason=length`). Not retryable: the reply is truncated
    /// and would parse as invalid output.
    Truncated,
}

impl std::fmt::Display for LlmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LlmError::Http(code, body) => write!(f, "provider returned HTTP {code}: {body}"),
            LlmError::Network(msg) => write!(f, "network error: {msg}"),
            LlmError::Timeout => write!(f, "request timed out"),
            LlmError::Truncated => write!(
                f,
                "output token limit reached (finish_reason=length); raise \
                 limits.max_output_tokens or disable it"
            ),
        }
    }
}

impl std::error::Error for LlmError {}

impl LlmError {
    fn is_retryable(&self) -> bool {
        match self {
            LlmError::Network(_) | LlmError::Timeout => true,
            LlmError::Http(code, _) => *code == 429 || *code >= 500,
            LlmError::Truncated => false,
        }
    }
}

/// One chat-completions round trip: POST `url` with `body` (serialized
/// JSON), returning the response body text. `Send + Sync` is required
/// because clients are shared across fan-out worker threads.
pub trait Transport: Send + Sync {
    fn send(&self, url: &str, body: &str) -> Result<String, LlmError>;

    /// Streaming variant: POST `url` with `body` and invoke `on_progress`
    /// (cumulative counters) as deltas arrive, returning the assembled
    /// completion. The default implementation degrades to a plain
    /// `send` and never reports progress — scripted test transports
    /// therefore work unchanged.
    fn send_streaming(
        &self,
        url: &str,
        body: &str,
        on_progress: &dyn Fn(&StreamProgress),
    ) -> Result<StreamedCompletion, LlmError> {
        let _ = on_progress;
        let text = self.send(url, body)?;
        let parsed = openai::parse_response(&text)
            .map_err(|e| LlmError::Network(format!("invalid response body: {e}")))?;
        Ok(completion_from_response(parsed))
    }
}

/// Cumulative streaming progress for one in-flight completion.
#[derive(Debug, Clone, Copy, Default)]
pub struct StreamProgress {
    /// Characters of answer text received so far.
    pub content_chars: usize,
    /// Characters of reasoning-model thinking received so far (not part
    /// of the answer, but proof the connection is alive).
    pub reasoning_chars: usize,
}

/// A completion assembled from a streamed (or plain) response.
#[derive(Debug, Clone, Default)]
pub struct StreamedCompletion {
    pub content: String,
    pub reasoning_chars: usize,
    pub usage: Option<openai::Usage>,
    pub finish_reason: Option<String>,
    pub model: Option<String>,
    /// Tool invocations requested by the model; empty for plain
    /// (streamed) content replies.
    pub tool_calls: Vec<openai::ToolCall>,
}

fn completion_from_response(response: openai::ChatCompletionResponse) -> StreamedCompletion {
    let first = response.choices.first();
    StreamedCompletion {
        content: first
            .and_then(|choice| choice.message.content.clone())
            .unwrap_or_default(),
        reasoning_chars: 0,
        usage: response.usage,
        finish_reason: first.and_then(|choice| choice.finish_reason.clone()),
        model: Some(response.model),
        tool_calls: first
            .and_then(|choice| choice.message.tool_calls.clone())
            .unwrap_or_default(),
    }
}

/// Blocking reqwest transport with bearer auth and per-request timeout.
pub struct HttpTransport {
    http: reqwest::blocking::Client,
    api_key: Option<String>,
}

fn http_error(response: reqwest::blocking::Response) -> LlmError {
    let status = response.status();
    let request_id = ["x-request-id", "request-id", "x-correlation-id"]
        .iter()
        .find_map(|name| response.headers().get(*name))
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let mut body = response.text().unwrap_or_else(|err| {
        format!(
            "<could not read error response body: {}>",
            err.without_url()
        )
    });
    const MAX_ERROR_BODY_BYTES: usize = 2048;
    if body.len() > MAX_ERROR_BODY_BYTES {
        let mut boundary = MAX_ERROR_BODY_BYTES;
        while !body.is_char_boundary(boundary) {
            boundary -= 1;
        }
        body.truncate(boundary);
        body.push_str("… [response body truncated]");
    }
    if let Some(request_id) = request_id {
        body = format!("request id: {request_id}\n{body}");
    }
    LlmError::Http(status.as_u16(), body)
}

impl HttpTransport {
    pub fn new(timeout: Duration, api_key: Option<String>) -> anyhow::Result<Self> {
        let http = reqwest::blocking::Client::builder()
            .timeout(timeout)
            .build()?;
        Ok(Self { http, api_key })
    }
}

impl Transport for HttpTransport {
    fn send(&self, url: &str, body: &str) -> Result<String, LlmError> {
        let mut request = self
            .http
            .post(url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::ACCEPT, "application/json")
            .body(body.to_owned());
        if let Some(key) = &self.api_key {
            request = request.bearer_auth(key);
        }
        let response = request.send().map_err(|e| {
            if e.is_timeout() {
                LlmError::Timeout
            } else {
                LlmError::Network(e.without_url().to_string())
            }
        })?;
        if !response.status().is_success() {
            return Err(http_error(response));
        }
        response
            .text()
            .map_err(|e| LlmError::Network(e.without_url().to_string()))
    }

    fn send_streaming(
        &self,
        url: &str,
        body: &str,
        on_progress: &dyn Fn(&StreamProgress),
    ) -> Result<StreamedCompletion, LlmError> {
        use std::io::BufRead;

        let mut request = self
            .http
            .post(url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .body(body.to_owned());
        if let Some(key) = &self.api_key {
            request = request.bearer_auth(key);
        }
        let response = request.send().map_err(|e| {
            if e.is_timeout() {
                LlmError::Timeout
            } else {
                LlmError::Network(e.without_url().to_string())
            }
        })?;
        if !response.status().is_success() {
            return Err(http_error(response));
        }

        // OpenAI-compatible servers normally return one JSON object per
        // SSE `data:` event. Also accept a regular JSON response in case a
        // compatible gateway ignores `stream: true`.
        let mut completion = StreamedCompletion::default();
        let mut progress = StreamProgress::default();
        let mut event_data: Vec<String> = Vec::new();
        let mut plain_response = String::new();
        let mut saw_sse = false;
        let reader = std::io::BufReader::new(response);
        for line in reader.lines() {
            let line = line.map_err(|e| LlmError::Network(e.to_string()))?;
            let line = line.strip_suffix('\r').unwrap_or(&line);
            if line.is_empty() {
                if !event_data.is_empty() {
                    let payload = event_data.join("\n");
                    event_data.clear();
                    if consume_stream_event(&payload, &mut completion, &mut progress, on_progress)?
                    {
                        break;
                    }
                }
                continue;
            }
            if let Some(data) = line.strip_prefix("data:") {
                saw_sse = true;
                event_data.push(data.strip_prefix(' ').unwrap_or(data).to_owned());
            } else if !saw_sse
                && !line.starts_with(':')
                && !line.starts_with("event:")
                && !line.starts_with("id:")
                && !line.starts_with("retry:")
            {
                plain_response.push_str(line);
                plain_response.push('\n');
            }
        }

        if !saw_sse {
            let parsed = openai::parse_response(&plain_response)
                .map_err(|e| LlmError::Network(format!("invalid response body: {e}")))?;
            return Ok(completion_from_response(parsed));
        }
        if !event_data.is_empty() {
            let payload = event_data.join("\n");
            consume_stream_event(&payload, &mut completion, &mut progress, on_progress)?;
        }
        Ok(completion)
    }
}

/// Parse one SSE `data:` event. Returns `true` when the stream's terminal
/// `[DONE]` marker was received.
fn consume_stream_event(
    payload: &str,
    completion: &mut StreamedCompletion,
    progress: &mut StreamProgress,
    on_progress: &dyn Fn(&StreamProgress),
) -> Result<bool, LlmError> {
    if payload == "[DONE]" {
        return Ok(true);
    }
    let chunk: openai::StreamChunk = serde_json::from_str(payload)
        .map_err(|e| LlmError::Network(format!("invalid stream chunk: {e}")))?;
    if chunk.model.is_some() {
        completion.model = chunk.model;
    }
    if let Some(usage) = chunk.usage {
        completion.usage = Some(usage);
    }
    for choice in chunk.choices {
        if let Some(reason) = choice.finish_reason {
            completion.finish_reason = Some(reason);
        }
        if let Some(delta) = choice.delta.content {
            progress.content_chars += delta.chars().count();
            completion.content.push_str(&delta);
        }
        if let Some(thinking) = choice.delta.reasoning_content {
            progress.reasoning_chars += thinking.chars().count();
        }
    }
    on_progress(progress);
    Ok(false)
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
    /// Tool invocations requested by the model; empty when the reply is
    /// plain content (including providers that ignore `tools`).
    pub tool_calls: Vec<openai::ToolCall>,
}

pub struct LlmClient {
    transport: std::sync::Arc<dyn Transport>,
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
        Self {
            transport: transport.into(),
            config,
            url,
        }
    }

    pub fn config(&self) -> &LlmConfig {
        &self.config
    }

    /// A clone of this client offering the given tools to the model:
    /// requests gain `tools` + `tool_choice: "auto"` and run
    /// non-streaming (streamed tool-call deltas are not parsed).
    /// `json_mode` is disabled because many providers reject
    /// `response_format` combined with `tools`; the system prompt
    /// itself demands the JSON reply shape.
    pub fn with_tools(&self, tools: Vec<openai::ToolDef>) -> Self {
        let mut config = self.config.clone();
        config.tools = Some(tools);
        config.stream = false;
        config.json_mode = false;
        Self {
            transport: std::sync::Arc::clone(&self.transport),
            config,
            url: self.url.clone(),
        }
    }

    /// When no model is configured, the request omits the `model` field
    /// and the provider is expected to pick a default. Single-model local
    /// servers do that, but routing gateways (e.g. EnMaaS) cannot route a
    /// model-less request and typically answer `500`. Annotate those
    /// errors with an actionable hint instead of surfacing a bare 5xx.
    fn annotate_model_hint(&self, err: LlmError) -> LlmError {
        if self.config.model.is_none()
            && let LlmError::Http(code, body) = &err
            && *code >= 500
        {
            let hint = "\nhint: this request specified no model; multi-model gateways \
                (e.g. EnMaaS) cannot route it. Set provider.default_model in \
                reviewer.toml (or a per-role [roles] model, REVIEWER_MODEL, or \
                --model)";
            return LlmError::Http(*code, format!("{body}{hint}"));
        }
        err
    }

    /// Run one chat completion, retrying retryable failures. When a
    /// retryable failure occurs, `retry_hook` (if given) is invoked with
    /// the 1-based attempt that failed and the error, before the
    /// backoff sleep, so callers can surface retry progress. While
    /// streaming deltas arrive, `progress_hook` (if given) is invoked
    /// with the cumulative characters received so far.
    pub fn complete(
        &self,
        messages: &[ChatMessage],
        retry_hook: Option<&dyn Fn(u32, &LlmError)>,
        progress_hook: Option<&dyn Fn(&StreamProgress)>,
    ) -> Result<LlmOutput, LlmError> {
        let body = openai::build_request_body(&self.config, messages);
        let started = std::time::Instant::now();
        let mut attempt: u32 = 0;
        let noop: &dyn Fn(&StreamProgress) = &|_| {};
        let progress = progress_hook.unwrap_or(noop);
        loop {
            attempt += 1;
            let result = if self.config.stream {
                self.transport.send_streaming(&self.url, &body, progress)
            } else {
                self.transport.send(&self.url, &body).and_then(|text| {
                    openai::parse_response(&text)
                        .map(completion_from_response)
                        .map_err(|e| LlmError::Network(format!("invalid response body: {e}")))
                })
            };
            match result {
                Ok(response) => {
                    // A capped round produces truncated text; fail fast
                    // with an actionable error instead of feeding it to
                    // the repair loop.
                    if response.finish_reason.as_deref() == Some("length") {
                        return Err(LlmError::Truncated);
                    }
                    return Ok(LlmOutput {
                        content: response.content,
                        model: response
                            .model
                            .or_else(|| self.config.model.clone())
                            .unwrap_or_else(|| "(provider default)".to_owned()),
                        attempts: attempt,
                        latency: started.elapsed(),
                        usage: response.usage,
                        finish_reason: response.finish_reason,
                        tool_calls: response.tool_calls,
                    });
                }
                Err(err) if err.is_retryable() && attempt <= self.config.max_retries => {
                    let err = self.annotate_model_hint(err);
                    if let Some(hook) = retry_hook {
                        hook(attempt, &err);
                    }
                    let backoff = self
                        .config
                        .retry_base_delay
                        .saturating_mul(2u32.saturating_pow(attempt - 1));
                    std::thread::sleep(backoff);
                }
                Err(err) => return Err(self.annotate_model_hint(err)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;

    #[test]
    fn retryable_classification() {
        assert!(LlmError::Network("x".into()).is_retryable());
        assert!(LlmError::Timeout.is_retryable());
        assert!(LlmError::Http(429, String::new()).is_retryable());
        assert!(LlmError::Http(503, String::new()).is_retryable());
        assert!(!LlmError::Http(400, String::new()).is_retryable());
        assert!(!LlmError::Http(401, String::new()).is_retryable());
        assert!(!LlmError::Truncated.is_retryable());
    }

    /// Transport that always fails with the given error.
    struct FailingTransport(LlmError);

    impl Transport for FailingTransport {
        fn send(&self, _url: &str, _body: &str) -> Result<String, LlmError> {
            Err(self.0.clone())
        }
    }

    fn one_shot_server(
        content_type: &str,
        response_body: &str,
    ) -> (String, mpsc::Receiver<Vec<u8>>, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let content_type = content_type.to_owned();
        let response_body = response_body.to_owned();
        let (request_tx, request_rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            loop {
                let mut buffer = [0u8; 2048];
                let count = stream.read(&mut buffer).unwrap();
                if count == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..count]);
                if let Some(headers_end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n")
                {
                    let headers = String::from_utf8_lossy(&request[..headers_end]);
                    let content_length = headers
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    if request.len() >= headers_end + 4 + content_length {
                        break;
                    }
                }
            }
            request_tx.send(request).unwrap();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
                response_body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
        });
        (format!("http://{address}/v1"), request_rx, server)
    }

    #[test]
    fn http_client_sends_json_and_auth_and_parses_sse() {
        let response = concat!(
            "data: {\"model\":\"served-model\",\"choices\":[{\"delta\":{\"reasoning_content\":\"thinking\"},\"finish_reason\":null}]}\n\n",
            "data: {\"model\":\"served-model\",\"choices\":[{\"delta\":{\"content\":\"answer\"},\"finish_reason\":null}]}\n\n",
            "data: {\"model\":\"served-model\",\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":1,\"total_tokens\":4}}\n\n",
            "data: [DONE]\n\n"
        );
        let (base_url, request_rx, server) = one_shot_server("text/event-stream", response);
        let mut config = LlmConfig::new(base_url, "gateway/model");
        config.max_retries = 0;
        let client = LlmClient::new(config, Some("test-key".to_owned())).unwrap();
        let output = client
            .complete(&[ChatMessage::user("review")], None, None)
            .unwrap();
        let request = String::from_utf8(request_rx.recv().unwrap()).unwrap();
        server.join().unwrap();

        assert_eq!(output.content, "answer");
        assert_eq!(output.model, "served-model");
        assert_eq!(output.finish_reason.as_deref(), Some("stop"));
        assert_eq!(output.usage.unwrap().total_tokens, Some(4));

        let request_lower = request.to_ascii_lowercase();
        assert!(request_lower.starts_with("post /v1/chat/completions http/1.1"));
        assert!(request_lower.contains("content-type: application/json"));
        assert!(request_lower.contains("accept: text/event-stream"));
        assert!(request_lower.contains("authorization: bearer test-key"));
        let body = request.split_once("\r\n\r\n").unwrap().1;
        let body: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(body["model"], "gateway/model");
        assert_eq!(body["stream"], true);
    }

    fn no_model_config() -> LlmConfig {
        LlmConfig {
            model: None,
            ..LlmConfig::new("http://x", "ignored")
        }
    }

    #[test]
    fn server_error_without_model_includes_hint() {
        let config = no_model_config();
        let client = LlmClient::with_transport(
            config,
            Box::new(FailingTransport(LlmError::Http(500, "boom".into()))),
        );
        let err = client
            .complete(&[ChatMessage::user("u")], None, None)
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("HTTP 500"));
        assert!(msg.contains("specified no model"));
        assert!(msg.contains("EnMaaS"));
    }

    #[test]
    fn server_error_with_model_has_no_hint() {
        let client = LlmClient::with_transport(
            LlmConfig::new("http://x", "m"),
            Box::new(FailingTransport(LlmError::Http(500, "boom".into()))),
        );
        let err = client
            .complete(&[ChatMessage::user("u")], None, None)
            .unwrap_err();
        assert!(err.to_string().contains("boom"));
        assert!(!err.to_string().contains("specified no model"));
    }

    #[test]
    fn client_error_without_model_has_no_hint() {
        let client = LlmClient::with_transport(
            no_model_config(),
            Box::new(FailingTransport(LlmError::Http(400, "bad request".into()))),
        );
        let err = client
            .complete(&[ChatMessage::user("u")], None, None)
            .unwrap_err();
        assert!(err.to_string().contains("bad request"));
        assert!(!err.to_string().contains("specified no model"));
    }

    #[test]
    fn retry_hook_sees_hinted_error() {
        let client = LlmClient::with_transport(
            no_model_config(),
            Box::new(FailingTransport(LlmError::Http(500, "boom".into()))),
        );
        let seen = std::sync::Mutex::new(Vec::new());
        let hook = |attempt: u32, err: &LlmError| {
            seen.lock().unwrap().push((attempt, err.to_string()));
        };
        let _ = client.complete(&[ChatMessage::user("u")], Some(&hook), None);
        let seen = seen.into_inner().unwrap();
        assert!(
            seen.iter()
                .all(|(_, msg)| msg.contains("specified no model"))
        );
    }

    #[test]
    fn length_finish_reason_fails_fast_with_actionable_error() {
        // A reply capped by the provider carries finish_reason=length;
        // the client must fail before returning truncated content.
        let transport = crate::tests_support::scripted_transport(vec![Ok(
            r#"{"model":"m","choices":[{"index":0,"message":{"content":"{\"agent\":\"correctness\",\"findings\":[]}"},"finish_reason":"length"}],"usage":null}"#.to_owned(),
        )]);
        let client =
            LlmClient::with_transport(LlmConfig::new("http://x", "m"), Box::new(transport));
        let err = client
            .complete(&[ChatMessage::user("u")], None, None)
            .unwrap_err();
        assert!(matches!(err, LlmError::Truncated));
        let msg = err.to_string();
        assert!(msg.contains("output token limit reached"));
        assert!(msg.contains("limits.max_output_tokens"));
    }
}
