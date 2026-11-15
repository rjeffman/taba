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
