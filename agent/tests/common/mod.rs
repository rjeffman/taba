//! In-memory scripted transport for tests. The sandbox forbids binding
//! sockets, so the OpenAI-compatible endpoint is faked in-process.

use std::sync::{Arc, Mutex};

use reviewer::llm::{LlmError, Transport};

#[derive(Clone)]
pub enum Step {
    /// A successful HTTP 200 body.
    Ok(String),
    /// A successful body after sleeping (drives concurrency timing tests).
    DelayOk(u64, String),
    /// An HTTP error status with body.
    Status(u16),
    /// A transport-level failure (timeout, network).
    Fail(LlmError),
}

/// Observer handle to the requests a [`ScriptedTransport`] sent.
pub struct RequestLog {
    requests: Arc<Mutex<Vec<serde_json::Value>>>,
}

impl RequestLog {
    pub fn request_count(&self) -> usize {
        self.requests.lock().expect("requests lock").len()
    }

    pub fn request(&self, index: usize) -> serde_json::Value {
        self.requests.lock().expect("requests lock")[index].clone()
    }
}

pub struct ScriptedTransport {
    steps: Mutex<Vec<Step>>,
    requests: Arc<Mutex<Vec<serde_json::Value>>>,
}

impl ScriptedTransport {
    /// Returns the transport and a log handle that stays usable after
    /// the transport is moved into the client.
    pub fn new(steps: Vec<Step>) -> (Self, RequestLog) {
        let mut steps = steps;
        steps.reverse(); // pop() serves in scripted order
        let requests = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                steps: Mutex::new(steps),
                requests: requests.clone(),
            },
            RequestLog { requests },
        )
    }
}

impl Transport for ScriptedTransport {
    fn send(&self, _url: &str, body: &str) -> Result<String, LlmError> {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(body) {
            self.requests.lock().expect("requests lock").push(value);
        }
        let step = self
            .steps
            .lock()
            .expect("steps lock")
            .pop()
            .ok_or_else(|| LlmError::Network("script exhausted".to_owned()))?;
        let (delay_ms, body) = match step {
            Step::Ok(body) => (0, body),
            Step::DelayOk(ms, body) => (ms, body),
            Step::Status(code) => return Err(LlmError::Http(code, String::new())),
            Step::Fail(err) => return Err(err),
        };
        if delay_ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
        }
        Ok(body)
    }
}
