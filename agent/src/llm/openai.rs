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
    Tool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChatMessage {
    pub role: Role,
    pub content: String,
    /// Assistant-side tool invocations; `None` for user/system messages
    /// and assistant messages without tool calls.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    /// Tool name for `role: "tool"` result messages.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Id of the tool call this result answers (`role: "tool"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl ChatMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: Role::System,
            content: content.into(),
            tool_calls: None,
            name: None,
            tool_call_id: None,
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: content.into(),
            tool_calls: None,
            name: None,
            tool_call_id: None,
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            content: content.into(),
            tool_calls: None,
            name: None,
            tool_call_id: None,
        }
    }

    /// Assistant message echoing the model's tool invocations back into
    /// the transcript so the following `tool` result messages can be
    /// paired with them.
    pub fn assistant_with_tool_calls(tool_calls: Vec<ToolCall>) -> Self {
        Self {
            role: Role::Assistant,
            content: String::new(),
            tool_calls: Some(tool_calls),
            name: None,
            tool_call_id: None,
        }
    }

    /// `role: "tool"` result message answering one tool call.
    pub fn tool(
        content: impl Into<String>,
        tool_call_id: impl Into<String>,
        name: Option<String>,
    ) -> Self {
        Self {
            role: Role::Tool,
            content: content.into(),
            tool_calls: None,
            name,
            tool_call_id: Some(tool_call_id.into()),
        }
    }
}

/// A model-requested tool (script) invocation, as sent back and forth
/// on the wire.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: ToolCallType,
    pub function: FunctionCall,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolCallType {
    Function,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionCall {
    pub name: String,
    /// JSON-encoded arguments object.
    pub arguments: String,
}

/// A tool offered to the model in a request.
#[derive(Debug, Clone, Serialize)]
pub struct ToolDef {
    #[serde(rename = "type")]
    pub kind: String,
    pub function: FunctionDef,
}

#[derive(Debug, Clone, Serialize)]
pub struct FunctionDef {
    pub name: String,
    pub description: String,
    /// JSON schema for the arguments object.
    pub parameters: serde_json::Value,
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
    /// Tools (skill scripts) offered to the model.
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<&'a [ToolDef]>,
    /// `"auto"` lets the model decide when to call a tool.
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<&'a str>,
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
    /// Tool invocations requested by the model (server to client).
    #[serde(default)]
    pub tool_calls: Option<Vec<ToolCall>>,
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
        tools: config.tools.as_deref(),
        tool_choice: config.tools.as_ref().map(|_| "auto"),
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
            tools: None,
            tool_choice: None,
        };
        let json = serde_json::to_value(&body).unwrap();
        assert!(json.get("max_completion_tokens").is_none());
        assert!(json.get("response_format").is_none());
        assert!(json.get("tools").is_none());
        assert!(json.get("tool_choice").is_none());
        assert_eq!(json["messages"][0]["role"], "system");
    }

    fn echo_tool_def() -> ToolDef {
        ToolDef {
            kind: "function".to_owned(),
            function: FunctionDef {
                name: "run_skill_echo".to_owned(),
                description: "Echo the arguments.".to_owned(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {"args": {"type": "string"}},
                    "required": ["args"]
                }),
            },
        }
    }

    #[test]
    fn request_serializes_tools_and_tool_choice() {
        let messages = [ChatMessage::user("review")];
        let mut config = LlmConfig::new("http://x", "m");
        config.tools = Some(vec![echo_tool_def()]);
        let body: serde_json::Value =
            serde_json::from_str(&build_request_body(&config, &messages)).unwrap();

        assert_eq!(body["tool_choice"], "auto");
        assert_eq!(body["tools"][0]["type"], "function");
        assert_eq!(body["tools"][0]["function"]["name"], "run_skill_echo");
        assert_eq!(
            body["tools"][0]["function"]["parameters"]["properties"]["args"]["type"],
            "string"
        );

        // Without tools both fields are absent.
        let config = LlmConfig::new("http://x", "m");
        let body: serde_json::Value =
            serde_json::from_str(&build_request_body(&config, &messages)).unwrap();
        assert!(body.get("tools").is_none());
        assert!(body.get("tool_choice").is_none());
    }

    #[test]
    fn parses_tool_calls_from_response() {
        let text = r#"{"model":"m","choices":[{"index":0,"message":{"content":null,"tool_calls":[{"id":"c1","type":"function","function":{"name":"run_skill_echo","arguments":"{\"args\":\"hi\"}"}}]},"finish_reason":"tool_calls"}],"usage":null}"#;
        let parsed: ChatCompletionResponse = serde_json::from_str(text).unwrap();
        let calls = parsed.choices[0].message.tool_calls.as_ref().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "c1");
        assert_eq!(calls[0].function.name, "run_skill_echo");
        assert_eq!(calls[0].function.arguments, r#"{"args":"hi"}"#);
    }

    #[test]
    fn tool_result_message_serializes_with_role_tool() {
        let message = ChatMessage::tool("hello", "c1", Some("run_skill_echo".to_owned()));
        let json = serde_json::to_value(&message).unwrap();
        assert_eq!(json["role"], "tool");
        assert_eq!(json["tool_call_id"], "c1");
        assert_eq!(json["name"], "run_skill_echo");
        assert_eq!(json["content"], "hello");
        assert!(json.get("tool_calls").is_none());

        let message = ChatMessage::assistant_with_tool_calls(vec![ToolCall {
            id: "c1".to_owned(),
            kind: ToolCallType::Function,
            function: FunctionCall {
                name: "run_skill_echo".to_owned(),
                arguments: "{}".to_owned(),
            },
        }]);
        let json = serde_json::to_value(&message).unwrap();
        assert_eq!(json["role"], "assistant");
        assert_eq!(json["tool_calls"][0]["id"], "c1");
        assert_eq!(json["tool_calls"][0]["type"], "function");
        assert_eq!(json["tool_calls"][0]["function"]["name"], "run_skill_echo");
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
