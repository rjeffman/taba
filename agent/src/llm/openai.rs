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
mod tests;
