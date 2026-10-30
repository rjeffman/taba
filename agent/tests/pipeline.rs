//! End-to-end pipeline tests against the scripted transport.

mod common;

use common::{ScriptedTransport, Step};
use reviewer::llm::{LlmClient, LlmConfig, LlmError};
use reviewer::{run_review_with_client, Config, ReviewEvent, ReviewRequest};

fn fixture(name: &str) -> String {
    let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(path).expect("fixture readable")
}

fn llm_config() -> LlmConfig {
    let mut config = LlmConfig::new("http://scripted.test/v1", "test-model");
    config.max_retries = 1;
    config.retry_base_delay = std::time::Duration::from_millis(1);
    config
}

fn request() -> ReviewRequest {
    ReviewRequest {
        diff_text: fixture("valid.diff"),
        repository: std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")),
        config: Config::default(),
    }
}

fn run(steps: Vec<Step>) -> reviewer::ReviewOutcome {
    let (transport, _log) = ScriptedTransport::new(steps);
    let client = LlmClient::with_transport(llm_config(), Box::new(transport));
    run_review_with_client(&request(), client, None).expect("review runs")
}

/// Wrap raw assistant content in a chat-completions response envelope.
fn chat_body(content: &str) -> String {
    serde_json::json!({
        "model": "test-model",
        "choices": [{"index": 0, "message": {"content": content}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
    })
    .to_string()
}

fn ok(content: &str) -> Step {
    Step::Ok(chat_body(content))
}

fn finding_json(evidence: &str, line: u32, category: &str) -> String {
    format!(
        r#"{{"agent":"correctness","findings":[{{"title":"Subtraction replaces addition","severity":"high","confidence":"high","file":"src/example.c","line":{line},"category":"{category}","problem":"The changed line computes a difference where a sum is required.","impact":"All callers computing sums return wrong results.","evidence":"{evidence}","recommendation":"Restore the addition operator."}}]}}"#
    )
}

fn empty_json() -> String {
    r#"{"agent":"correctness","findings":[]}"#.to_owned()
}

#[test]
fn happy_path_produces_confirmed_finding() {
    let (transport, log) =
        ScriptedTransport::new(vec![ok(&finding_json("return left - right;", 2, "caused-by-patch"))]);
    let (tx, rx) = std::sync::mpsc::channel();
    let client = LlmClient::with_transport(llm_config(), Box::new(transport));
    let outcome = run_review_with_client(&request(), client, Some(&tx)).expect("review runs");

    let report = &outcome.report;
    assert!(report.has_confirmed_findings());
    assert_eq!(report.findings.len(), 1);
    let finding = &report.findings[0];
    assert_eq!(finding.file, "src/example.c");
    assert_eq!(finding.line, 2);
    assert_eq!(finding.sources, vec!["correctness".to_owned()]);
    let markdown = report.render_markdown();
    assert!(markdown.contains("### [high] Subtraction replaces addition"));
    assert!(markdown.contains("- Evidence: return left - right;"));

    let stats = &outcome.manifest.agents[0];
    assert_eq!(stats.findings_accepted, 1);
    assert!(!stats.repaired);
    assert_eq!(stats.prompt_tokens, Some(10));
    assert_eq!(outcome.manifest.provider.model, "test-model");

    // The request asked for JSON mode and carried the diff as user data.
    assert_eq!(log.request_count(), 1);
    let recorded = log.request(0);
    assert_eq!(recorded["model"], "test-model");
    assert_eq!(recorded["response_format"]["type"], "json_object");
    let content = recorded["messages"][1]["content"].as_str().unwrap();
    assert!(content.contains("--- BEGIN DIFF ---"));

    // Event stream: started, agent started/finished, finished.
    drop(tx);
    let events: Vec<ReviewEvent> = rx.iter().collect();
    assert!(matches!(events[0], ReviewEvent::Started { files: 1, .. }));
    assert!(matches!(&events[1], ReviewEvent::AgentStarted { agent } if agent == "correctness"));
    assert!(matches!(&events[2], ReviewEvent::AgentFinished { findings: 1, .. }));
    assert!(matches!(&events[3], ReviewEvent::Finished { .. }));
}

#[test]
fn fabricated_evidence_is_demoted_to_question() {
    let outcome = run(vec![ok(&finding_json("totally invented code", 2, "caused-by-patch"))]);

    assert!(!outcome.report.has_confirmed_findings());
    assert!(outcome.report.findings.is_empty());
    assert_eq!(outcome.report.questions.len(), 1);
    let question = &outcome.report.questions[0];
    assert_eq!(question.file.as_deref(), Some("src/example.c"));
    assert!(question.problem.contains("demoted"));
    assert!(question.problem.contains("evidence not found"));
    assert_eq!(outcome.manifest.agents[0].findings_demoted, 1);
}

#[test]
fn out_of_range_line_is_demoted() {
    let outcome = run(vec![ok(&finding_json("return left - right;", 42, "caused-by-patch"))]);

    assert!(outcome.report.findings.is_empty());
    assert_eq!(outcome.report.questions.len(), 1);
    assert!(outcome.report.questions[0].problem.contains("outside the diff's hunks"));
}

#[test]
fn question_category_lands_in_questions() {
    let outcome = run(vec![ok(&finding_json("return left - right;", 2, "question"))]);

    assert!(outcome.report.findings.is_empty());
    assert_eq!(outcome.report.questions.len(), 1);
    assert!(outcome.report.questions[0].problem.contains("computes a difference"));
}

#[test]
fn clean_patch_reports_no_findings() {
    let outcome = run(vec![ok(&empty_json())]);
    assert!(!outcome.report.has_confirmed_findings());
    assert!(outcome.report.render_markdown().contains("No findings."));
}

#[test]
fn invalid_reply_triggers_repair_round_trip() {
    let (transport, log) = ScriptedTransport::new(vec![
        ok("I cannot answer in JSON."),
        ok(&finding_json("return left - right;", 2, "caused-by-patch")),
    ]);
    let client = LlmClient::with_transport(llm_config(), Box::new(transport));
    let outcome = run_review_with_client(&request(), client, None).expect("review runs");

    assert!(outcome.report.has_confirmed_findings());
    let stats = &outcome.manifest.agents[0];
    assert!(stats.repaired);
    assert_eq!(stats.attempts, 2);

    // The repair request explains what was rejected.
    assert_eq!(log.request_count(), 2);
    let repair_request = log.request(1);
    let repair_content = repair_request["messages"][1]["content"].as_str().unwrap();
    assert!(repair_content.contains("invalid and was rejected"));
}

#[test]
fn persistent_invalid_output_fails_the_review() {
    let (transport, _log) =
        ScriptedTransport::new(vec![ok("still not json"), ok("nope")]);
    let client = LlmClient::with_transport(llm_config(), Box::new(transport));
    let err = run_review_with_client(&request(), client, None).expect_err("must fail");
    assert!(err.to_string().contains("invalid output after repair"), "got: {err}");
}

#[test]
fn retries_on_429_then_succeeds() {
    let (transport, log) = ScriptedTransport::new(vec![
        Step::Status(429),
        ok(&finding_json("return left - right;", 2, "caused-by-patch")),
    ]);
    let client = LlmClient::with_transport(llm_config(), Box::new(transport));
    let outcome = run_review_with_client(&request(), client, None).expect("review runs");

    assert!(outcome.report.has_confirmed_findings());
    assert_eq!(outcome.manifest.agents[0].attempts, 2);
    assert_eq!(log.request_count(), 2);
}

#[test]
fn non_retryable_status_fails_fast() {
    let (transport, log) = ScriptedTransport::new(vec![Step::Status(401)]);
    let client = LlmClient::with_transport(llm_config(), Box::new(transport));
    let err = run_review_with_client(&request(), client, None).expect_err("must fail");
    assert!(err.to_string().contains("HTTP 401"), "got: {err}");
    assert_eq!(log.request_count(), 1);
}

#[test]
fn timeout_is_surfaced_after_retries() {
    let mut config = llm_config();
    config.max_retries = 0;
    let (transport, _log) = ScriptedTransport::new(vec![Step::Fail(LlmError::Timeout)]);
    let client = LlmClient::with_transport(config, Box::new(transport));
    let err = run_review_with_client(&request(), client, None).expect_err("must time out");
    assert!(err.to_string().contains("timed out"), "got: {err}");
}

#[test]
fn network_error_is_retried() {
    let (transport, log) = ScriptedTransport::new(vec![
        Step::Fail(LlmError::Network("connection reset".to_owned())),
        ok(&empty_json()),
    ]);
    let client = LlmClient::with_transport(llm_config(), Box::new(transport));
    let outcome = run_review_with_client(&request(), client, None).expect("review runs");
    assert!(!outcome.report.has_confirmed_findings());
    assert_eq!(log.request_count(), 2);
}
