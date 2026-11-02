//! Wire types and transport for the OpenAI-compatible
//! `/chat/completions` endpoint.

use serde::{Deserialize, Serialize};

use super::LlmConfig;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChatMessage {
    pub role: Role,
    pub content: String,
}

impl ChatMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: Role::System,
            content: content.into(),
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: content.into(),
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            content: content.into(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct ResponseFormat {
    #[serde(rename = "type")]
    kind: String,
}

#[derive(Debug, Clone, Serialize)]
struct StreamOptions {
    include_usage: bool,
}

#[derive(Debug, Clone, Serialize)]
struct ChatRequest<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<&'a str>,
    messages: &'a [ChatMessage],
    temperature: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_completion_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_format: Option<ResponseFormat>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_options: Option<StreamOptions>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Choice {
    pub index: u32,
    pub message: ChoiceMessage,
    pub finish_reason: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ChoiceMessage {
    pub content: Option<String>,
}

#[derive(Debug, Clone, Copy, Deserialize, Default)]
pub struct Usage {
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ChatCompletionResponse {
    pub model: String,
    pub choices: Vec<Choice>,
    #[serde(default)]
    pub usage: Option<Usage>,
}

/// One `data:` payload of a streaming chat-completions response.
#[derive(Debug, Clone, Deserialize)]
pub struct StreamChunk {
    pub model: Option<String>,
    #[serde(default)]
    pub choices: Vec<StreamChoice>,
    #[serde(default)]
    pub usage: Option<Usage>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct StreamChoice {
    pub delta: StreamDelta,
    pub finish_reason: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct StreamDelta {
    /// Visible answer text. Reasoning models (e.g. GLM) stream their
    /// thinking separately; it is counted for progress but is not
    /// part of the answer.
    pub content: Option<String>,
    pub reasoning_content: Option<String>,
}

/// Serialize the chat-completions request body.
pub fn build_request_body(config: &LlmConfig, messages: &[ChatMessage]) -> String {
    let body = ChatRequest {
        model: config.model.as_deref(),
        messages,
        temperature: config.temperature,
        max_completion_tokens: config.max_output_tokens,
        reasoning_effort: config.reasoning_effort.as_deref(),
        response_format: config.json_mode.then(|| ResponseFormat {
            kind: "json_object".into(),
        }),
        stream: config.stream.then_some(true),
        stream_options: config.stream.then_some(StreamOptions {
            include_usage: true,
        }),
    };
    serde_json::to_string(&body).expect("request serializes")
}

/// Parse a chat-completions response body.
pub fn parse_response(text: &str) -> Result<ChatCompletionResponse, serde_json::Error> {
    serde_json::from_str(text)
}

/// Normalize `base_url` and append the chat-completions path. Accepts
/// bases with or without a trailing slash and with or without `/v1`.
pub fn chat_url(base_url: &str) -> String {
    let trimmed = base_url.trim_end_matches('/');
    format!("{trimmed}/chat/completions")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_url_appends_path() {
        assert_eq!(
            chat_url("https://api.openai.com/v1"),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            chat_url("http://localhost:18082/v1/"),
            "http://localhost:18082/v1/chat/completions"
        );
        assert_eq!(
            chat_url("http://localhost:8080"),
            "http://localhost:8080/chat/completions"
        );
    }

    #[test]
    fn request_serializes_minimal_fields() {
        let messages = [ChatMessage::system("s"), ChatMessage::user("u")];
        let config = LlmConfig::new("http://x", "m");
        let body = ChatRequest {
            model: config.model.as_deref(),
            messages: &messages,
            temperature: config.temperature,
            max_completion_tokens: None,
            reasoning_effort: None,
            response_format: None,
            stream: None,
            stream_options: None,
        };
        let json = serde_json::to_value(&body).unwrap();
        assert!(json.get("max_completion_tokens").is_none());
        assert!(json.get("response_format").is_none());
        assert_eq!(json["messages"][0]["role"], "system");
    }

    #[test]
    fn parses_openai_shaped_response() {
        let text = r#"{"model":"gpt-test","choices":[{"index":0,"message":{"content":"{}"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}}"#;
        let parsed: ChatCompletionResponse = serde_json::from_str(text).unwrap();
        assert_eq!(parsed.choices[0].message.content.as_deref(), Some("{}"));
        assert_eq!(parsed.usage.unwrap().total_tokens, Some(15));
    }

    #[test]
    fn request_includes_model_and_stream_options() {
        let messages = [ChatMessage::user("review")];
        let config = LlmConfig::new("http://x", "gateway/model");
        let body: serde_json::Value =
            serde_json::from_str(&build_request_body(&config, &messages)).unwrap();

        assert_eq!(body["model"], "gateway/model");
        assert_eq!(body["stream"], true);
        assert_eq!(body["stream_options"]["include_usage"], true);
    }

    #[test]
    fn request_omits_unset_model() {
        let messages = [ChatMessage::user("review")];
        let config = LlmConfig {
            model: None,
            ..LlmConfig::new("http://x", "ignored")
        };
        let body: serde_json::Value =
            serde_json::from_str(&build_request_body(&config, &messages)).unwrap();

        assert!(body.get("model").is_none());
    }

    #[test]
    fn request_serializes_reasoning_effort_when_set() {
        let messages = [ChatMessage::user("review")];
        let config = LlmConfig {
            reasoning_effort: Some("high".into()),
            ..LlmConfig::new("http://x", "m")
        };
        let body: serde_json::Value =
            serde_json::from_str(&build_request_body(&config, &messages)).unwrap();
        assert_eq!(body["reasoning_effort"], "high");

        let config = LlmConfig::new("http://x", "m");
        let body: serde_json::Value =
            serde_json::from_str(&build_request_body(&config, &messages)).unwrap();
        assert!(body.get("reasoning_effort").is_none());
    }
}
