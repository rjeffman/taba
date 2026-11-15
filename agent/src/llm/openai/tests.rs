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
