//! End-to-end pipeline tests against scripted per-agent transports.

mod common;

use std::collections::BTreeMap;

use common::{ScriptedTransport, Step};
use reviewer::llm::{LlmClient, LlmConfig, LlmError};
use reviewer::{
    Config, ReviewEvent, ReviewMode, ReviewRequest, ReviewVerdict, run_review_with_clients,
};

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
        repository: std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/repo"),
        config: Config::default(),
        agents: None,
        mode: reviewer::ReviewMode::Local,
        extra_prompt: String::new(),
        pr: None,
        previous: None,
    }
}

fn request_with_config(config: Config) -> ReviewRequest {
    ReviewRequest {
        config,
        ..request()
    }
}

/// Build a client map: one scripted transport per named agent, plus a
/// synthesizer and a deduplicator (scripted as "no duplicates").
/// Returns the map and per-agent request logs.
fn clients_for(
    agent_steps: &[(&str, Vec<Step>)],
    synth_steps: Vec<Step>,
) -> (
    BTreeMap<String, LlmClient>,
    BTreeMap<String, common::RequestLog>,
) {
    clients_for_with_dedup(agent_steps, synth_steps, vec![dedup_passthrough()])
}

/// Same as [`clients_for`], with an explicit scripted deduplicator
/// transport. The default reply is "no duplicates", which works for
/// every fixture: the finalizer treats unreferenced current ids as
/// implicit singleton groups.
fn clients_for_with_dedup(
    agent_steps: &[(&str, Vec<Step>)],
    synth_steps: Vec<Step>,
    dedup_steps: Vec<Step>,
) -> (
    BTreeMap<String, LlmClient>,
    BTreeMap<String, common::RequestLog>,
) {
    let mut clients = BTreeMap::new();
    let mut logs = BTreeMap::new();
    for (id, steps) in agent_steps {
        let (transport, log) = ScriptedTransport::new(steps.clone());
        clients.insert(
            (*id).to_owned(),
            LlmClient::with_transport(llm_config(), Box::new(transport)),
        );
        logs.insert((*id).to_owned(), log);
    }
    let (transport, log) = ScriptedTransport::new(synth_steps);
    clients.insert(
        "synthesizer".to_owned(),
        LlmClient::with_transport(llm_config(), Box::new(transport)),
    );
    logs.insert("synthesizer".to_owned(), log);
    let (transport, log) = ScriptedTransport::new(dedup_steps);
    clients.insert(
        "deduplicator".to_owned(),
        LlmClient::with_transport(llm_config(), Box::new(transport)),
    );
    logs.insert("deduplicator".to_owned(), log);
    (clients, logs)
}

/// Default deduplicator reply: no duplicates.
fn dedup_passthrough() -> Step {
    Step::Ok(chat_body(r#"{"groups":[]}"#))
}

fn run(agent_steps: &[(&str, Vec<Step>)], synth_steps: Vec<Step>) -> reviewer::ReviewOutcome {
    let (clients, _logs) = clients_for(agent_steps, synth_steps);
    run_review_with_clients(&request(), clients, None).expect("review runs")
}

fn try_run(
    agent_steps: &[(&str, Vec<Step>)],
    synth_steps: Vec<Step>,
) -> anyhow::Result<reviewer::ReviewOutcome> {
    let (clients, _logs) = clients_for(agent_steps, synth_steps);
    run_review_with_clients(&request(), clients, None)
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

fn delay_ok(ms: u64, content: &str) -> Step {
    Step::DelayOk(ms, chat_body(content))
}

fn finding_json(agent: &str, evidence: &str, line: u32, category: &str) -> String {
    format!(
        r#"{{"agent":"{agent}","findings":[{{"title":"Subtraction replaces addition","severity":"high","confidence":"high","file":"src/example.c","line":{line},"category":"{category}","rationale":"The changed operator contradicts the function's addition contract, so the result is wrong whenever it is called.","problem":"The changed line computes a difference where a sum is required.","impact":"All callers computing sums return wrong results.","evidence":"{evidence}","recommendation":"Restore the addition operator."}}]}}"#
    )
}

fn empty_json() -> String {
    r#"{"agent":"correctness","findings":[]}"#.to_owned()
}

/// Synthesizer reply: a summary plus the given findings JSON array.
fn synth_body(findings: &str, summary: &str) -> String {
    format!(r#"{{"summary":"{summary}","findings":{findings}}}"#)
}

fn synth_final_finding() -> String {
    r#"[{"title":"Subtraction replaces addition","severity":"high","confidence":"high","file":"src/example.c","line":2,"category":"caused-by-patch","rationale":"The changed operator contradicts the function's addition contract, so the result is wrong whenever it is called.","problem":"The changed line computes a difference where a sum is required.","impact":"All callers computing sums return wrong results.","evidence":"return left - right;","recommendation":"Restore the addition operator."}]"#
    .to_owned()
}

fn synth_ok() -> Step {
    ok(&synth_body(
        &synth_final_finding(),
        "The patch changes addition to subtraction; one confirmed defect.",
    ))
}

fn synth_empty() -> Step {
    ok(&synth_body("[]", "The patch is sound."))
}

#[test]
fn happy_path_produces_confirmed_finding() {
    // One confirmed finding plus one high-confidence question, so the
    // deduplicator has two current items to match and the LLM runs.
    let mixed_reply = r#"{"agent":"correctness","findings":[{"title":"Subtraction replaces addition","severity":"high","confidence":"high","file":"src/example.c","line":2,"category":"caused-by-patch","rationale":"The changed operator contradicts the function's addition contract.","problem":"The changed line computes a difference where a sum is required.","impact":"All callers computing sums return wrong results.","evidence":"return left - right;","recommendation":"Restore the addition operator."},{"title":"Why subtraction here?","severity":"low","confidence":"high","file":"src/example.c","line":2,"category":"question","rationale":"The change may be intentional.","problem":"Was subtraction intended?","impact":"If unintended, the function is wrong.","evidence":"return left - right;","recommendation":"Confirm the operator."}]}"#;
    let (clients, logs) = clients_for(&[("correctness", vec![ok(mixed_reply)])], vec![synth_ok()]);
    let (tx, rx) = std::sync::mpsc::channel();
    let outcome = run_review_with_clients(&request(), clients, Some(&tx)).expect("review runs");

    let report = &outcome.report;
    assert_eq!(
        outcome.manifest.context.as_ref().unwrap().toolchains,
        vec!["rust".to_owned()]
    );
    assert_eq!(outcome.manifest.context.as_ref().unwrap().expanded_files, 1);
    assert!(report.has_confirmed_findings());
    assert_eq!(report.findings.len(), 1);
    let finding = &report.findings[0];
    assert_eq!(finding.file, "src/example.c");
    assert_eq!(finding.line, 2);
    assert_eq!(finding.sources, vec!["correctness".to_owned()]);
    assert_eq!(
        report.summary,
        "The patch changes addition to subtraction; one confirmed defect."
    );
    let markdown = report.render_markdown();
    assert!(markdown.contains("### [high] Subtraction replaces addition"));
    assert!(markdown.contains("- Sources: correctness"));

    let correctness = outcome
        .manifest
        .agents
        .iter()
        .find(|s| s.id == "correctness")
        .unwrap();
    assert_eq!(correctness.findings_accepted, 1);
    assert!(!correctness.repaired);
    let synthesizer = outcome
        .manifest
        .agents
        .iter()
        .find(|s| s.id == "synthesizer")
        .unwrap();
    assert_eq!(synthesizer.findings_accepted, 1);

    // The synthesizer saw the validated finding, JSON mode requested.
    let synth_log = logs.get("synthesizer").unwrap();
    assert_eq!(synth_log.request_count(), 1);
    let recorded = synth_log.request(0);
    let content = recorded["messages"][1]["content"].as_str().unwrap();
    assert!(content.contains("Subtraction replaces addition"));
    assert_eq!(recorded["response_format"]["type"], "json_object");

    // The specialist saw repo facts and expanded context alongside the diff.
    let correctness_log = logs.get("correctness").unwrap();
    let specialist_request = correctness_log.request(0);
    let specialist_content = specialist_request["messages"][1]["content"]
        .as_str()
        .unwrap();
    assert!(specialist_content.contains("--- BEGIN DIFF ---"));
    assert!(specialist_content.contains("toolchains: rust"));
    assert!(specialist_content.contains("REPOSITORY CONTEXT"));
    assert!(specialist_content.contains("multiply"));

    // Event stream: started, agent lifecycle, synthesis, finished.
    drop(tx);
    let events: Vec<ReviewEvent> = rx.iter().collect();
    assert!(matches!(events[0], ReviewEvent::Started { files: 1, .. }));
    assert!(matches!(events[1], ReviewEvent::ContextStarted));
    assert!(matches!(events[2], ReviewEvent::ContextFinished { .. }));
    assert!(matches!(&events[3], ReviewEvent::AgentStarted { agent } if agent == "correctness"));
    // Live per-round usage arrives while the agent is still running.
    assert!(
        matches!(&events[4], ReviewEvent::AgentUsage { agent, prompt_tokens: Some(10), completion_tokens: Some(5) } if agent == "correctness")
    );
    assert!(matches!(
        &events[5],
        ReviewEvent::AgentFinished { findings: 1, .. }
    ));
    assert!(matches!(events[6], ReviewEvent::SynthesisStarted));
    assert!(matches!(&events[7], ReviewEvent::AgentUsage { agent, .. } if agent == "synthesizer"));
    assert!(matches!(
        &events[8],
        ReviewEvent::SynthesisFinished { findings: 1, .. }
    ));
    assert!(matches!(events[9], ReviewEvent::DeduplicationStarted));
    assert!(
        matches!(&events[10], ReviewEvent::AgentUsage { agent, .. } if agent == "deduplicator")
    );
    assert!(matches!(
        &events[11],
        ReviewEvent::DeduplicationFinished { findings: 1, .. }
    ));
    assert!(matches!(&events[12], ReviewEvent::Finished { .. }));
}

#[test]
fn extra_prompt_reaches_every_specialist_but_not_the_synthesizer() {
    // Two specialists run; both must receive the user's instructions
    // after the diff, while the synthesizer must not see them.
    let (clients, logs) = clients_for(
        &[
            (
                "correctness",
                vec![ok(&finding_json(
                    "correctness",
                    "return left - right;",
                    2,
                    "caused-by-patch",
                ))],
            ),
            ("security", vec![ok(&empty_json())]),
        ],
        vec![synth_ok()],
    );
    let mut review_request = request();
    review_request.extra_prompt = "  focus on error handling\nignore formatting  ".to_owned();
    let outcome = run_review_with_clients(&review_request, clients, None).expect("review runs");
    assert_eq!(outcome.report.findings.len(), 1);

    let expected = "--- USER REVIEW INSTRUCTIONS ---\nfocus on error handling\nignore formatting\n--- END USER REVIEW INSTRUCTIONS ---";
    for agent in ["correctness", "security"] {
        let recorded = logs.get(agent).unwrap().request(0);
        let content = recorded["messages"][1]["content"].as_str().unwrap();
        assert!(
            content.contains(&format!("--- END DIFF ---\n\n{expected}")),
            "{agent} must receive the trimmed prompt after the diff:\n{content}"
        );
    }
    let synth_recorded = logs.get("synthesizer").unwrap().request(0);
    let synth_content = synth_recorded["messages"][1]["content"].as_str().unwrap();
    assert!(!synth_content.contains("USER REVIEW INSTRUCTIONS"));

    // A whitespace-only prompt changes nothing: no marker section.
    let (clients, logs) = clients_for(
        &[("correctness", vec![ok(&empty_json())])],
        vec![synth_empty()],
    );
    let mut review_request = request();
    review_request.extra_prompt = "   \n\t ".to_owned();
    run_review_with_clients(&review_request, clients, None).expect("review runs");
    let recorded = logs.get("correctness").unwrap().request(0);
    let content = recorded["messages"][1]["content"].as_str().unwrap();
    assert!(!content.contains("USER REVIEW INSTRUCTIONS"));
}

#[test]
fn duplicate_findings_from_two_agents_merge_with_both_sources() {
    let outcome = run(
        &[
            (
                "correctness",
                vec![ok(&finding_json(
                    "correctness",
                    "return left - right;",
                    2,
                    "caused-by-patch",
                ))],
            ),
            (
                "security",
                vec![ok(
                    r#"{"agent":"security","findings":[{"title":"Subtraction replaces addition","severity":"high","confidence":"medium","file":"src/example.c","line":3,"category":"caused-by-patch","rationale":"The changed operator contradicts the function's addition contract.","problem":"The changed line computes a difference where a sum is required.","impact":"All callers computing sums return wrong results.","evidence":"int add(int left, int right) {","recommendation":"Restore the addition operator."}]}"#,
                )],
            ),
        ],
        vec![synth_ok()],
    );

    assert_eq!(outcome.report.findings.len(), 1);
    let finding = &outcome.report.findings[0];
    assert!(finding.sources.contains(&"correctness".to_owned()));
    assert!(finding.sources.contains(&"security".to_owned()));
    let markdown = outcome.report.render_markdown();
    assert!(markdown.contains("- Sources: correctness, security"));
}

#[test]
fn fabricated_evidence_is_demoted_to_question() {
    let outcome = run(
        &[(
            "correctness",
            vec![ok(&finding_json(
                "correctness",
                "totally invented code",
                2,
                "caused-by-patch",
            ))],
        )],
        vec![synth_empty()],
    );

    assert!(!outcome.report.has_confirmed_findings());
    assert!(outcome.report.findings.is_empty());
    assert_eq!(outcome.report.questions.len(), 1);
    let question = &outcome.report.questions[0];
    assert_eq!(question.confidence, reviewer::Confidence::High);
    assert!(question.problem.contains("demoted"));
    assert!(question.problem.contains("evidence not found"));
}

#[test]
fn question_category_lands_in_questions_not_findings() {
    let outcome = run(
        &[(
            "correctness",
            vec![ok(&finding_json(
                "correctness",
                "return left - right;",
                2,
                "question",
            ))],
        )],
        vec![synth_empty()],
    );

    assert!(outcome.report.findings.is_empty());
    assert_eq!(outcome.report.questions.len(), 1);
    // A question never appears under Findings.
    assert!(outcome.report.render_markdown().contains("No findings."));
}

#[test]
fn clean_patch_reports_no_findings() {
    let outcome = run(
        &[("correctness", vec![ok(&empty_json())])],
        vec![synth_empty()],
    );
    assert!(!outcome.report.has_confirmed_findings());
    assert!(outcome.report.render_markdown().contains("No findings."));
}

#[test]
fn missing_recommendation_is_accepted_without_repair() {
    // Guided decoding with a fixed schema cannot emit the
    // recommendation field; its absence must not fail the review or
    // even trigger a repair round (the rationale/reproducer
    // precedent, commit 499e42f).
    let body = r#"{"agent":"correctness","findings":[{"title":"Subtraction replaces addition","severity":"high","confidence":"high","file":"src/example.c","line":2,"category":"caused-by-patch","rationale":"The changed operator contradicts the function's addition contract.","problem":"The changed line computes a difference where a sum is required.","impact":"All callers computing sums return wrong results.","evidence":"return left - right;"}]}"#;
    let (clients, logs) = clients_for(
        &[("correctness", vec![ok(body)])],
        vec![ok(&synth_body(
            r#"[{"title":"Subtraction replaces addition","severity":"high","confidence":"high","file":"src/example.c","line":2,"category":"caused-by-patch","rationale":"The changed operator contradicts the function's addition contract.","problem":"The changed line computes a difference where a sum is required.","impact":"All callers computing sums return wrong results.","evidence":"return left - right;"}]"#,
            "The patch changes addition to subtraction; one confirmed defect.",
        ))],
    );
    let outcome = run_review_with_clients(&request(), clients, None).expect("review runs");

    // One finding accepted, no repair round, no recommendation.
    assert!(outcome.report.has_confirmed_findings());
    let stats = outcome
        .manifest
        .agents
        .iter()
        .find(|s| s.id == "correctness")
        .unwrap();
    assert!(!stats.repaired);
    assert_eq!(logs.get("correctness").unwrap().request_count(), 1);
    let finding = &outcome.report.findings[0];
    assert_eq!(finding.recommendation, None);
    // The Markdown report omits the section instead of rendering empty.
    assert!(!outcome.report.render_markdown().contains("Recommendation:"));
}

#[test]
fn invalid_reply_triggers_repair_round_trip() {
    let (clients, logs) = clients_for(
        &[(
            "correctness",
            vec![
                ok("I cannot answer in JSON."),
                ok(&finding_json(
                    "correctness",
                    "return left - right;",
                    2,
                    "caused-by-patch",
                )),
            ],
        )],
        vec![synth_ok()],
    );
    let outcome = run_review_with_clients(&request(), clients, None).expect("review runs");

    assert!(outcome.report.has_confirmed_findings());
    let stats = outcome
        .manifest
        .agents
        .iter()
        .find(|s| s.id == "correctness")
        .unwrap();
    assert!(stats.repaired);
    assert_eq!(stats.attempts, 2);

    let correctness_log = logs.get("correctness").unwrap();
    assert_eq!(correctness_log.request_count(), 2);
    let repair_request = correctness_log.request(1);
    let repair_content = repair_request["messages"][1]["content"].as_str().unwrap();
    assert!(repair_content.contains("invalid and was rejected"));
}

#[test]
fn persistent_invalid_output_fails_the_review() {
    let err = try_run(
        &[("correctness", vec![ok("still not json"), ok("nope")])],
        vec![synth_ok()],
    )
    .expect_err("must fail");
    assert!(
        err.to_string().contains("invalid output after repair"),
        "got: {err}"
    );
}

#[test]
fn specialist_failure_fails_the_review() {
    let err = try_run(
        &[("security", vec![Step::Status(500), Step::Status(500)])],
        vec![synth_empty()],
    )
    .expect_err("must fail");
    assert!(
        err.to_string().contains("agent security failed"),
        "got: {err}"
    );
}

#[test]
fn unselected_agents_do_not_run() {
    let outcome = run(
        &[(
            "correctness",
            vec![ok(&finding_json(
                "correctness",
                "return left - right;",
                2,
                "caused-by-patch",
            ))],
        )],
        vec![synth_ok()],
    );
    // Only correctness ran; the report records the others as not performed.
    assert!(
        outcome
            .manifest
            .agents
            .iter()
            .any(|s| s.id == "correctness")
    );
    assert!(!outcome.manifest.agents.iter().any(|s| s.id == "security"));
    assert!(
        outcome
            .report
            .checks_not_performed
            .iter()
            .any(|c| c.contains("Agent `security` did not run"))
    );
}

#[test]
fn retries_on_429_then_succeeds() {
    let outcome = run(
        &[(
            "correctness",
            vec![
                Step::Status(429),
                ok(&finding_json(
                    "correctness",
                    "return left - right;",
                    2,
                    "caused-by-patch",
                )),
            ],
        )],
        vec![synth_ok()],
    );

    assert!(outcome.report.has_confirmed_findings());
    let stats = outcome
        .manifest
        .agents
        .iter()
        .find(|s| s.id == "correctness")
        .unwrap();
    assert_eq!(stats.attempts, 2);
}

#[test]
fn non_retryable_status_fails_fast() {
    let err = try_run(
        &[("correctness", vec![Step::Status(401)])],
        vec![synth_ok()],
    )
    .expect_err("must fail");
    assert!(err.to_string().contains("HTTP 401"), "got: {err}");
}

#[test]
fn timeout_is_surfaced_after_retries() {
    let err = try_run(
        &[(
            "correctness",
            vec![Step::Fail(LlmError::Timeout), Step::Fail(LlmError::Timeout)],
        )],
        vec![synth_ok()],
    )
    .expect_err("must time out");
    assert!(err.to_string().contains("timed out"), "got: {err}");
}

#[test]
fn agents_run_with_bounded_concurrency() {
    let slow = || vec![delay_ok(120, &empty_json())];
    let agents: Vec<(&str, Vec<Step>)> = ["correctness", "security", "tests"]
        .iter()
        .map(|id| (*id, slow()))
        .collect();

    // Concurrency 3: three 120ms agents finish together.
    let started = std::time::Instant::now();
    let outcome = run(&agents, vec![synth_empty()]);
    let concurrent = started.elapsed();
    assert!(!outcome.report.has_confirmed_findings());
    assert!(
        concurrent.as_millis() < 340,
        "expected parallel execution, took {concurrent:?}"
    );

    // Real time spans concurrent agents, not their sum: three 120ms
    // agents on one model total well under the 360ms a sum would give.
    let row = outcome
        .report
        .usage
        .iter()
        .find(|u| u.model == "test-model")
        .expect("usage row");
    assert!(
        row.total_ms < 340,
        "real time must not sum concurrent agents, got {}ms",
        row.total_ms
    );

    // Concurrency 1: the same agents run serially.
    let mut request = request();
    request.config.limits.max_concurrency = 1;
    let (clients, _logs) = clients_for(&agents, vec![synth_empty()]);
    let started = std::time::Instant::now();
    run_review_with_clients(&request, clients, None).expect("review runs");
    let serial = started.elapsed();
    assert!(
        serial.as_millis() >= 350,
        "expected serial execution, took {serial:?}"
    );
}

#[test]
fn synthesizer_output_is_validated() {
    // Invented finding at a location no specialist reported: rejected.
    let invented = r#"[{"title":"Ghost","severity":"high","confidence":"high","file":"src/other.c","line":5,"category":"caused-by-patch","rationale":"reasoning","problem":"p","impact":"i","evidence":"x","recommendation":"r"}]"#;
    let err = try_run(
        &[(
            "correctness",
            vec![ok(&finding_json(
                "correctness",
                "return left - right;",
                2,
                "caused-by-patch",
            ))],
        )],
        vec![ok(&synth_body(invented, "s"))],
    )
    .expect_err("must fail");
    assert!(err.to_string().contains("invented finding"), "got: {err}");

    // Severity raised above the specialist report: rejected.
    let raised = r#"[{"title":"Subtraction replaces addition","severity":"critical","confidence":"high","file":"src/example.c","line":2,"category":"caused-by-patch","rationale":"reasoning","problem":"p","impact":"i","evidence":"return left - right;","recommendation":"r"}]"#;
    let err = try_run(
        &[(
            "correctness",
            vec![ok(&finding_json(
                "correctness",
                "return left - right;",
                2,
                "caused-by-patch",
            ))],
        )],
        vec![ok(&synth_body(raised, "s"))],
    )
    .expect_err("must fail");
    assert!(err.to_string().contains("severity raised"), "got: {err}");

    // A question smuggled into findings: rejected, then repaired.
    let question_finding = r#"[{"title":"Subtraction replaces addition","severity":"high","confidence":"high","file":"src/example.c","line":2,"category":"question","rationale":"reasoning","problem":"p","impact":"i","evidence":"return left - right;","recommendation":"r"}]"#;
    let outcome = run(
        &[(
            "correctness",
            vec![ok(&finding_json(
                "correctness",
                "return left - right;",
                2,
                "caused-by-patch",
            ))],
        )],
        vec![ok(&synth_body(question_finding, "s")), synth_ok()],
    );
    assert!(outcome.report.has_confirmed_findings());
    let synthesizer = outcome
        .manifest
        .agents
        .iter()
        .find(|s| s.id == "synthesizer")
        .unwrap();
    assert!(synthesizer.repaired);
}

#[test]
fn synthesizer_altered_evidence_is_demoted() {
    let altered = r#"[{"title":"Subtraction replaces addition","severity":"high","confidence":"high","file":"src/example.c","line":2,"category":"caused-by-patch","rationale":"reasoning","problem":"p","impact":"i","evidence":"made up evidence by synthesizer","recommendation":"r"}]"#;
    let outcome = run(
        &[(
            "correctness",
            vec![ok(&finding_json(
                "correctness",
                "return left - right;",
                2,
                "caused-by-patch",
            ))],
        )],
        vec![ok(&synth_body(altered, "s"))],
    );

    assert!(outcome.report.findings.is_empty());
    assert_eq!(outcome.report.questions.len(), 1);
    assert!(outcome.report.questions[0].problem.contains("re-verified"));
}

#[test]
fn per_agent_model_override_is_recorded() {
    let (clients, _logs) = clients_for(
        &[(
            "correctness",
            vec![ok(&finding_json(
                "correctness",
                "return left - right;",
                2,
                "caused-by-patch",
            ))],
        )],
        vec![synth_ok()],
    );
    let request = request();
    // Model override is applied when run_review builds clients; here we
    // verify the manifest reflects each agent's actual client model.
    let outcome = run_review_with_clients(&request, clients, None).expect("review runs");
    let correctness = outcome
        .manifest
        .agents
        .iter()
        .find(|s| s.id == "correctness")
        .unwrap();
    assert_eq!(correctness.model, "test-model");
    let synthesizer = outcome
        .manifest
        .agents
        .iter()
        .find(|s| s.id == "synthesizer")
        .unwrap();
    assert_eq!(synthesizer.model, "test-model");
    assert_eq!(outcome.report.metadata.model, "test-model");
}

#[test]
fn selection_via_request_filters_agents() {
    let (mut clients, _logs) = clients_for(
        &[
            (
                "correctness",
                vec![ok(&finding_json(
                    "correctness",
                    "return left - right;",
                    2,
                    "caused-by-patch",
                ))],
            ),
            ("security", vec![]), // would fail with "script exhausted" if it ran
        ],
        vec![synth_ok()],
    );
    clients.remove("security");
    let mut request = request();
    request.agents = Some(vec!["correctness".to_owned()]);
    let outcome = run_review_with_clients(&request, clients, None).expect("review runs");
    assert!(outcome.report.has_confirmed_findings());
}

#[test]
fn evidence_from_expanded_context_validates() {
    // "return left * right;" exists only in the repository file (line 7),
    // not in the diff: it validates via the expanded context.
    let finding = finding_json("correctness", "return left * right;", 2, "caused-by-patch");
    let synth = synth_body(
        r#"[{"title":"Subtraction replaces addition","severity":"high","confidence":"high","file":"src/example.c","line":2,"category":"caused-by-patch","rationale":"reasoning","problem":"p","impact":"i","evidence":"return left * right;","recommendation":"r"}]"#,
        "s",
    );
    let outcome = run(&[("correctness", vec![ok(&finding)])], vec![ok(&synth)]);
    assert!(
        outcome.report.has_confirmed_findings(),
        "context evidence must validate"
    );
    assert_eq!(outcome.report.findings[0].line, 2);
}

#[test]
fn context_evidence_demoted_without_expansion() {
    let finding = finding_json("correctness", "return left * right;", 2, "caused-by-patch");
    let synth = synth_body("[]", "s");
    let (clients, _logs) = clients_for(&[("correctness", vec![ok(&finding)])], vec![ok(&synth)]);
    let mut request = request();
    request.config.limits.context_expansion_lines = 0;
    let outcome = run_review_with_clients(&request, clients, None).expect("review runs");
    assert!(outcome.report.findings.is_empty());
    assert_eq!(outcome.report.questions.len(), 1);
    assert!(
        outcome.report.questions[0]
            .problem
            .contains("evidence not found")
    );
}

#[test]
fn over_budget_diff_degrades_gracefully() {
    let (clients, _logs) = clients_for(
        &[(
            "correctness",
            vec![ok(&finding_json(
                "correctness",
                "return left - right;",
                2,
                "caused-by-patch",
            ))],
        )],
        vec![synth_ok()],
    );
    let mut request = request();
    request.config.limits.max_diff_tokens = Some(5); // far below the diff itself
    let outcome = run_review_with_clients(&request, clients, None).expect("review runs");

    // The review still completes with diff-backed findings...
    assert!(outcome.report.has_confirmed_findings());
    // ...and the skipped expansion is recorded honestly.
    assert!(
        outcome
            .report
            .checks_not_performed
            .iter()
            .any(|c| c.contains("exceeds the token budget"))
    );
    assert_eq!(outcome.manifest.context.as_ref().unwrap().expanded_files, 0);
    assert!(outcome.manifest.context.as_ref().unwrap().truncated_files >= 1);
}

#[test]
fn repeated_runs_produce_identical_findings() {
    let signature = |outcome: &reviewer::ReviewOutcome| {
        outcome
            .report
            .findings
            .iter()
            .map(|f| {
                (
                    f.title.clone(),
                    f.file.clone(),
                    f.line,
                    f.severity,
                    f.sources.clone(),
                )
            })
            .collect::<Vec<_>>()
    };
    let first = run(
        &[(
            "correctness",
            vec![ok(&finding_json(
                "correctness",
                "return left - right;",
                2,
                "caused-by-patch",
            ))],
        )],
        vec![synth_ok()],
    );
    let baseline = signature(&first);
    for _ in 0..2 {
        let repeat = run(
            &[(
                "correctness",
                vec![ok(&finding_json(
                    "correctness",
                    "return left - right;",
                    2,
                    "caused-by-patch",
                ))],
            )],
            vec![synth_ok()],
        );
        assert_eq!(signature(&repeat), baseline);
    }
}

#[test]
fn usage_statistics_aggregate_per_model_with_cost() {
    let (clients, _logs) = clients_for(
        &[(
            "correctness",
            vec![ok(&finding_json(
                "correctness",
                "return left - right;",
                2,
                "caused-by-patch",
            ))],
        )],
        vec![synth_ok()],
    );
    let mut request = request();
    request.config.pricing.insert(
        "test-model".to_owned(),
        reviewer::PricingConfig {
            input: Some(1.0),
            output: Some(2.0),
        },
    );
    let outcome = run_review_with_clients(&request, clients, None).expect("review runs");

    // One row per model: correctness + synthesizer both ran test-model.
    let usage = &outcome.report.usage;
    assert_eq!(usage.len(), 1);
    let row = &usage[0];
    assert_eq!(row.model, "test-model");
    assert!(row.agents.contains(&"correctness".to_owned()));
    assert!(row.agents.contains(&"synthesizer".to_owned()));
    assert_eq!(row.rounds, 2); // one specialist round + one synthesizer round
    // Each scripted round reports 10 prompt / 5 completion tokens.
    assert_eq!(row.prompt_tokens, 20);
    assert_eq!(row.completion_tokens, 10);
    // Scripted transports complete instantly, so total_ms may be 0;
    // tokens_per_second is only computed when time was measured.
    if row.total_ms > 0 {
        let tps = row.tokens_per_second.expect("speed computed");
        assert!(tps > 0.0);
    }
    // 20 prompt tok at $1/M + 10 completion tok at $2/M = $0.00004.
    let cost = row.cost_usd.expect("cost computed");
    assert!((cost - 0.00004).abs() < 1e-9, "cost was {cost}");

    let md = outcome.report.render_markdown();
    assert!(md.contains("## Usage Statistics"));
    assert!(md.contains("### test-model"));
    assert!(md.contains("- Input tokens: 20"));
    assert!(md.contains("- Output tokens: 10"));
    if row.total_ms > 0 {
        assert!(md.contains("- Mean speed:"));
    }
    assert!(md.contains("- Cost: $0.0000"));
    assert!(md.contains("Total cost: $0.0000"));
}

#[test]
fn usage_statistics_omit_cost_without_pricing() {
    let outcome = run(
        &[(
            "correctness",
            vec![ok(&finding_json(
                "correctness",
                "return left - right;",
                2,
                "caused-by-patch",
            ))],
        )],
        vec![synth_ok()],
    );
    let row = &outcome.report.usage[0];
    assert_eq!(row.model, "test-model");
    assert!(row.cost_usd.is_none());
    assert_eq!(row.total_ms > 0, row.tokens_per_second.is_some());
    let md = outcome.report.render_markdown();
    assert!(md.contains("## Usage Statistics"));
    assert!(!md.contains("Total cost"));
}

#[test]
fn output_cap_is_sent_on_the_wire() {
    // The resolved LlmConfig cap (global limits and per-agent override
    // are unit-tested in lib.rs) serializes as max_completion_tokens;
    // clients without a cap omit the field.
    let (mut clients, mut logs) =
        clients_for(&[("security", vec![ok(&empty_json())])], vec![synth_ok()]);
    let mut capped = llm_config();
    capped.max_output_tokens = Some(999);
    let (transport, log) = ScriptedTransport::new(vec![ok(&finding_json(
        "correctness",
        "return left - right;",
        2,
        "caused-by-patch",
    ))]);
    clients.insert(
        "correctness".to_owned(),
        LlmClient::with_transport(capped, Box::new(transport)),
    );
    logs.insert("correctness".to_owned(), log);

    let outcome = run_review_with_clients(&request(), clients, None).expect("review runs");
    assert_eq!(outcome.report.findings.len(), 1);

    let correctness = logs.get("correctness").unwrap().request(0);
    assert_eq!(correctness["max_completion_tokens"], 999);
    let security = logs.get("security").unwrap().request(0);
    assert!(security.get("max_completion_tokens").is_none());
    let synthesizer = logs.get("synthesizer").unwrap().request(0);
    assert!(synthesizer.get("max_completion_tokens").is_none());
}

#[test]
fn length_finish_reason_fails_with_actionable_error() {
    // A provider-capped reply (finish_reason=length) must fail the
    // review with the knob named in the error, without a repair round.
    let truncated = Step::Ok(
        serde_json::json!({
            "model": "test-model",
            "choices": [{
                "index": 0,
                "message": {"content": "{\"agent\":\"correctness\",\"findings\":[]"},
                "finish_reason": "length"
            }],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
        })
        .to_string(),
    );
    let (clients, logs) = clients_for(&[("correctness", vec![truncated])], vec![synth_ok()]);
    let err = run_review_with_clients(&request(), clients, None).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("agent correctness failed"), "{msg}");
    assert!(msg.contains("output token limit reached"), "{msg}");
    assert!(msg.contains("limits.max_output_tokens"), "{msg}");
    // No repair round: exactly one request to the capped agent.
    assert_eq!(logs.get("correctness").unwrap().request_count(), 1);
    // The synthesizer never ran.
    assert_eq!(logs.get("synthesizer").unwrap().request_count(), 0);
}

#[test]
fn zero_output_cap_omits_wire_field() {
    // limits.max_output_tokens = 0 disables the cap: the request omits
    // max_completion_tokens entirely.
    let mut config = Config::default();
    config.limits.max_output_tokens = Some(0);
    let mut request = request();
    request.config = config;

    let (clients, logs) = clients_for(
        &[("correctness", vec![ok(&empty_json())])],
        vec![synth_empty()],
    );
    run_review_with_clients(&request, clients, None).expect("review runs");
    let correctness = logs.get("correctness").unwrap().request(0);
    assert!(correctness.get("max_completion_tokens").is_none());
    assert!(correctness.get("max_tokens").is_none());
}

#[test]
fn rationale_and_reproducer_flow_to_the_report() {
    // A specialist reply carrying rationale + reproducer must reach the
    // final report (and the Markdown/JSON renderings) unchanged; a
    // reply missing rationale is rejected by schema validation.
    let scripted = finding_json("security", "return left - right;", 2, "caused-by-patch").replace(
        "\"recommendation\":\"Restore the addition operator.\"",
        "\"recommendation\":\"Restore the addition operator.\",\"reproducer\":\"add(1, 1) == 0\"",
    );
    let (clients, _logs) = clients_for(
        &[("security", vec![ok(&scripted)])],
        vec![ok(&synth_body(
            r#"[{"title":"Subtraction replaces addition","severity":"high","confidence":"high","file":"src/example.c","line":2,"category":"caused-by-patch","rationale":"The changed operator contradicts the function's addition contract, so the result is wrong whenever it is called.","reproducer":"add(1, 1) == 0","problem":"The changed line computes a difference where a sum is required.","impact":"All callers computing sums return wrong results.","evidence":"return left - right;","recommendation":"Restore the addition operator."}]"#,
            "The patch changes addition to subtraction; one confirmed defect.",
        ))],
    );
    let outcome = run_review_with_clients(&request(), clients, None).expect("review runs");
    let finding = &outcome.report.findings[0];
    assert!(finding.rationale.contains("addition contract"));
    assert_eq!(finding.reproducer.as_deref(), Some("add(1, 1) == 0"));

    let markdown = outcome.report.render_markdown();
    assert!(markdown.contains("- Rationale: "));
    assert!(markdown.contains("add(1, 1) == 0"));
    let json = outcome.report.render_json();
    assert!(json.contains("\"reproducer\": \"add(1, 1) == 0\""));

    // Missing rationale: tolerated (providers with a fixed guided-
    // decoding schema cannot emit the field); the finding still lands
    // with an empty rationale and no reproducer, without a repair round.
    let missing = r#"{"agent":"security","findings":[{"title":"T","severity":"high","confidence":"high","file":"src/example.c","line":2,"category":"caused-by-patch","problem":"p","impact":"i","evidence":"return left - right;","recommendation":"r"}]}"#;
    let (clients, logs) = clients_for(&[("security", vec![ok(missing)])], vec![synth_empty()]);
    let outcome = run_review_with_clients(&request(), clients, None).expect("review runs");
    assert_eq!(outcome.report.findings.len(), 0);
    // No repair round: exactly one request to the agent.
    assert_eq!(logs.get("security").unwrap().request_count(), 1);
}

#[test]
fn verdict_reflects_findings_and_questions() {
    // Findings => REQUEST CHANGES; the badge line leads the report.
    let outcome = run(
        &[(
            "correctness",
            vec![ok(&finding_json(
                "correctness",
                "return left - right;",
                2,
                "caused-by-patch",
            ))],
        )],
        vec![synth_ok()],
    );
    assert_eq!(outcome.report.verdict, ReviewVerdict::RequestChanges);
    let md = outcome.report.render_markdown();
    assert!(md.starts_with("# Code Review\n\n**Result: REQUEST CHANGES**"));
    let json = outcome.report.render_json();
    assert!(json.contains("\"verdict\": \"request-changes\""));

    // A high-confidence question survives the gate => CLARIFYING
    // QUESTIONS; its confidence is rendered.
    let outcome = run(
        &[(
            "correctness",
            vec![ok(
                r#"{"agent":"correctness","findings":[{"title":"Why?","severity":"low","confidence":"high","file":"src/example.c","line":2,"category":"question","rationale":"reasoning","problem":"p","impact":"i","evidence":"return left - right;","recommendation":"r"}]}"#,
            )],
        )],
        vec![synth_empty()],
    );
    assert_eq!(outcome.report.questions.len(), 1);
    assert_eq!(outcome.report.verdict, ReviewVerdict::ClarifyingQuestions);
    let markdown = outcome.report.render_markdown();
    assert!(markdown.starts_with("# Code Review\n\n**Result: CLARIFYING QUESTIONS**"));
    assert!(markdown.contains("- Why?"));
    assert!(markdown.contains("  - Confidence: high"));

    // A medium-confidence question is dropped by the default
    // `min_question_confidence = "high"` gate: nothing remains to ask.
    let outcome = run(
        &[(
            "correctness",
            vec![ok(
                r#"{"agent":"correctness","findings":[{"title":"Why?","severity":"low","confidence":"medium","file":"src/example.c","line":2,"category":"question","rationale":"reasoning","problem":"p","impact":"i","evidence":"return left - right;","recommendation":"r"}]}"#,
            )],
        )],
        vec![synth_empty()],
    );
    assert!(outcome.report.questions.is_empty());
    assert_eq!(outcome.report.verdict, ReviewVerdict::ApproveMerge);

    // Clean patch => APPROVE MERGE.
    let outcome = run(
        &[("correctness", vec![ok(&empty_json())])],
        vec![synth_empty()],
    );
    assert_eq!(outcome.report.verdict, ReviewVerdict::ApproveMerge);
    assert!(
        outcome
            .report
            .render_markdown()
            .starts_with("# Code Review\n\n**Result: APPROVE MERGE**")
    );
}

#[test]
fn min_question_confidence_threshold_is_configurable() {
    let medium_question = || {
        ok(
            r#"{"agent":"correctness","findings":[{"title":"Why?","severity":"low","confidence":"medium","file":"src/example.c","line":2,"category":"question","rationale":"reasoning","problem":"p","impact":"i","evidence":"return left - right;","recommendation":"r"}]}"#,
        )
    };

    // Lowering the threshold admits the medium-confidence question.
    let mut config = Config::default();
    config.limits.min_question_confidence = reviewer::Confidence::Medium;
    let (clients, _logs) = clients_for(
        &[("correctness", vec![medium_question()])],
        vec![synth_empty()],
    );
    let outcome =
        run_review_with_clients(&request_with_config(config), clients, None).expect("review runs");
    assert_eq!(outcome.report.questions.len(), 1);
    assert_eq!(
        outcome.report.questions[0].confidence,
        reviewer::Confidence::Medium
    );
    assert_eq!(outcome.report.verdict, ReviewVerdict::ClarifyingQuestions);

    // `low` disables the gate: every question passes.
    let mut config = Config::default();
    config.limits.min_question_confidence = reviewer::Confidence::Low;
    let (clients, _logs) = clients_for(
        &[("correctness", vec![medium_question()])],
        vec![synth_empty()],
    );
    let outcome =
        run_review_with_clients(&request_with_config(config), clients, None).expect("review runs");
    assert_eq!(outcome.report.questions.len(), 1);
}

// ---------------------------------------------------------------------------
// Agent skills: prompt replacement and script execution via tool calls.
// ---------------------------------------------------------------------------

/// Write a skill folder under `root/skills/<name>` with `SKILL.md`
/// (frontmatter name/description, body `instructions`) and optional
/// executable scripts.
fn write_skill(
    root: &std::path::Path,
    name: &str,
    instructions: &str,
    scripts: &[(&str, &str)],
) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let dir = root.join("skills").join(name);
    std::fs::create_dir_all(dir.join("scripts")).unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: \"Skill for testing.\"\n---\n\n{instructions}"),
    )
    .unwrap();
    for (file, contents) in scripts {
        let path = dir.join("scripts").join(file);
        std::fs::write(&path, contents).unwrap();
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).unwrap();
    }
    dir
}

/// A chat-completions body whose message requests one tool call.
fn tool_call_body(call_id: &str, tool_name: &str, arguments: &str) -> String {
    serde_json::json!({
        "model": "test-model",
        "choices": [{
            "index": 0,
            "message": {
                "content": null,
                "tool_calls": [{
                    "id": call_id,
                    "type": "function",
                    "function": {"name": tool_name, "arguments": arguments}
                }]
            },
            "finish_reason": "tool_calls"
        }],
        "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
    })
    .to_string()
}

#[test]
fn skill_scripts_execute_via_tool_calls() {
    let root = tempfile::tempdir().unwrap();
    write_skill(
        root.path(),
        "echo-skill",
        "You are a correctness reviewer. Use the run_echo-skill_echo tool \
         with the diff file list when you need it.",
        &[("echo.sh", "#!/bin/sh\ncat\n")],
    );

    let (mut clients, mut logs) = clients_for(&[], vec![synth_empty()]);
    let (transport, log) = ScriptedTransport::new(vec![
        Step::Ok(tool_call_body(
            "c1",
            "run_echo-skill_echo",
            r#"{"args":"hello"}"#,
        )),
        ok(&empty_json()),
    ]);
    clients.insert(
        "correctness".to_owned(),
        LlmClient::with_transport(llm_config(), Box::new(transport)),
    );
    logs.insert("correctness".to_owned(), log);

    let mut request = request();
    request
        .config
        .skills
        .directories
        .push(root.path().join("skills"));
    request
        .config
        .agents
        .entry("correctness".to_owned())
        .or_default()
        .skill = Some("echo-skill".to_owned());

    let (tx, rx) = std::sync::mpsc::channel();
    let outcome = run_review_with_clients(&request, clients, Some(&tx)).expect("review runs");
    assert!(!outcome.report.has_confirmed_findings());

    // The tool-call event is emitted with the script's arguments.
    drop(tx);
    let events: Vec<ReviewEvent> = rx.iter().collect();
    assert!(events.iter().any(|event| matches!(
        event,
        ReviewEvent::AgentToolCall { agent, tool, args }
            if agent == "correctness" && tool == "run_echo-skill_echo" && args == "hello"
    )));

    let correctness = logs.get("correctness").unwrap();
    assert_eq!(correctness.request_count(), 2);
    // First request offers the script as a tool; tooled rounds run
    // without response_format and without streaming.
    let first = correctness.request(0);
    assert_eq!(first["tool_choice"], "auto");
    assert_eq!(first["tools"][0]["function"]["name"], "run_echo-skill_echo");
    assert!(first.get("response_format").is_none());
    assert!(first.get("stream").is_none() || first["stream"] == false);
    // Second request carries the assistant tool call and the script's
    // stdout in a role:"tool" message.
    let second = correctness.request(1);
    let messages = second["messages"].as_array().unwrap();
    let assistant = &messages[2];
    assert_eq!(assistant["role"], "assistant");
    assert_eq!(
        assistant["tool_calls"][0]["function"]["name"],
        "run_echo-skill_echo"
    );
    let tool = &messages[3];
    assert_eq!(tool["role"], "tool");
    assert_eq!(tool["tool_call_id"], "c1");
    assert_eq!(tool["content"], "hello");

    // The executed script is counted in the manifest.
    let stats = outcome
        .manifest
        .agents
        .iter()
        .find(|s| s.id == "correctness")
        .unwrap();
    assert_eq!(stats.tool_calls, 1);
}

#[test]
fn skill_replaces_system_prompt() {
    let root = tempfile::tempdir().unwrap();
    let instructions = "DISTINCT SKILL INSTRUCTIONS: review with my rules.";
    write_skill(root.path(), "custom-correctness", instructions, &[]);

    let (mut clients, mut logs) = clients_for(&[], vec![synth_empty()]);
    let (transport, log) = ScriptedTransport::new(vec![ok(&empty_json())]);
    clients.insert(
        "correctness".to_owned(),
        LlmClient::with_transport(llm_config(), Box::new(transport)),
    );
    logs.insert("correctness".to_owned(), log);

    let mut request = request();
    request
        .config
        .skills
        .directories
        .push(root.path().join("skills"));
    request
        .config
        .agents
        .entry("correctness".to_owned())
        .or_default()
        .skill = Some("custom-correctness".to_owned());

    let outcome = run_review_with_clients(&request, clients, None).expect("review runs");
    assert!(!outcome.report.has_confirmed_findings());

    let first = logs.get("correctness").unwrap().request(0);
    let system = first["messages"][0]["content"].as_str().unwrap();
    assert_eq!(system, instructions);
    // A skill without scripts keeps the default request shape.
    assert!(first.get("tools").is_none());
    assert_eq!(first["response_format"]["type"], "json_object");
}

#[test]
fn unknown_skill_fails_loudly() {
    let (clients, _logs) = clients_for(&[("correctness", vec![])], vec![synth_empty()]);
    let mut request = request();
    request
        .config
        .agents
        .entry("correctness".to_owned())
        .or_default()
        .skill = Some("nope".to_owned());
    let err = run_review_with_clients(&request, clients, None).unwrap_err();
    assert!(
        err.to_string().contains("skill 'nope' not found"),
        "got: {err}"
    );
}

#[test]
fn failing_script_result_reaches_the_model() {
    let root = tempfile::tempdir().unwrap();
    write_skill(
        root.path(),
        "boom-skill",
        "You are a correctness reviewer.",
        &[("fail.sh", "#!/bin/sh\necho boom >&2\nexit 3\n")],
    );

    let (mut clients, mut logs) = clients_for(&[], vec![synth_empty()]);
    let (transport, log) = ScriptedTransport::new(vec![
        Step::Ok(tool_call_body(
            "c1",
            "run_boom-skill_fail",
            r#"{"args":"x"}"#,
        )),
        ok(&empty_json()),
    ]);
    clients.insert(
        "correctness".to_owned(),
        LlmClient::with_transport(llm_config(), Box::new(transport)),
    );
    logs.insert("correctness".to_owned(), log);

    let mut request = request();
    request
        .config
        .skills
        .directories
        .push(root.path().join("skills"));
    request
        .config
        .agents
        .entry("correctness".to_owned())
        .or_default()
        .skill = Some("boom-skill".to_owned());

    let outcome = run_review_with_clients(&request, clients, None).expect("review runs");
    assert!(!outcome.report.has_confirmed_findings());

    let second = logs.get("correctness").unwrap().request(1);
    let tool_message = &second["messages"].as_array().unwrap()[3];
    assert_eq!(tool_message["role"], "tool");
    let content = tool_message["content"].as_str().unwrap();
    assert!(content.contains("[stderr]"), "got: {content}");
    assert!(content.contains("boom"), "got: {content}");
    assert!(content.contains("[exit status: 3]"), "got: {content}");

    let stats = outcome
        .manifest
        .agents
        .iter()
        .find(|s| s.id == "correctness")
        .unwrap();
    assert_eq!(stats.tool_calls, 1);
}

/// A non-executable preflight script: written directly, so it is not
/// offered as a model tool, only run by the pipeline.
fn write_preflight_skill(root: &std::path::Path) -> std::path::PathBuf {
    let dir = root.join("skills").join("gated");
    std::fs::create_dir_all(dir.join("scripts")).unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        "---\nname: gated\ndescription: \"Skill for testing.\"\n---\n\nYou are a correctness reviewer. Treat [preflight: ...] blocks as ground truth.\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("scripts").join("gate"),
        "#!/bin/sh\necho \"gate-result:$(cat)\"\n",
    )
    .unwrap();
    dir
}

#[test]
fn preflight_runs_before_the_llm_round_and_injects_context() {
    let root = tempfile::tempdir().unwrap();
    write_preflight_skill(root.path());

    let (mut clients, mut logs) = clients_for(&[], vec![synth_empty()]);
    let (transport, log) = ScriptedTransport::new(vec![ok(&empty_json())]);
    clients.insert(
        "correctness".to_owned(),
        LlmClient::with_transport(llm_config(), Box::new(transport)),
    );
    logs.insert("correctness".to_owned(), log);

    let mut request = request();
    request
        .config
        .skills
        .directories
        .push(root.path().join("skills"));
    let agent = request
        .config
        .agents
        .entry("correctness".to_owned())
        .or_default();
    agent.skill = Some("gated".to_owned());
    agent.preflight.local = vec!["gate phase1".to_owned()];
    request.config.limits.preflight_timeout_secs = 60;

    let (tx, rx) = std::sync::mpsc::channel();
    let outcome = run_review_with_clients(&request, clients, Some(&tx)).expect("review runs");
    assert!(!outcome.report.has_confirmed_findings());

    // The preflight events carry the label and the outcome.
    drop(tx);
    let events: Vec<ReviewEvent> = rx.iter().collect();
    assert!(events.iter().any(|event| matches!(
        event,
        ReviewEvent::PreflightStarted { agent, script }
            if agent == "correctness" && script == "gate phase1"
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        ReviewEvent::PreflightFinished { agent, script, ok, .. }
            if agent == "correctness" && script == "gate phase1" && *ok
    )));

    // The script ran before the single LLM round and its output is
    // injected at the top of the agent's user message; the script was
    // not executable, so no tools were offered.
    let correctness = logs.get("correctness").unwrap();
    assert_eq!(correctness.request_count(), 1);
    let first = correctness.request(0);
    assert!(first.get("tools").is_none());
    let messages = first["messages"].as_array().unwrap();
    let user = messages
        .iter()
        .find(|message| message["role"] == "user")
        .unwrap();
    let content = user["content"].as_str().unwrap();
    assert!(
        content.contains("[preflight: gate phase1]"),
        "got: {content}"
    );
    assert!(content.contains("gate-result:phase1"), "got: {content}");
    assert!(content.contains("ground truth"), "got: {content}");
    assert!(
        content.contains("--- BEGIN DIFF ---"),
        "the diff must follow the preflight blocks"
    );

    // The manifest records the preflight run and its distilled result.
    let stats = outcome
        .manifest
        .agents
        .iter()
        .find(|stats| stats.id == "correctness")
        .unwrap();
    assert_eq!(stats.preflight.len(), 1);
    assert_eq!(stats.preflight[0].script, "gate phase1");
    assert!(stats.preflight[0].ok);
    assert_eq!(stats.preflight[0].result, "gate-result:phase1");
}

#[test]
fn preflight_failure_is_injected_not_fatal() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("skills").join("gated");
    std::fs::create_dir_all(dir.join("scripts")).unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        "---\nname: gated\ndescription: \"Skill for testing.\"\n---\n\nbody\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("scripts").join("gate"),
        "#!/bin/sh\necho boom >&2\nexit 3\n",
    )
    .unwrap();

    let (mut clients, mut logs) = clients_for(&[], vec![synth_empty()]);
    let (transport, log) = ScriptedTransport::new(vec![ok(&empty_json())]);
    clients.insert(
        "correctness".to_owned(),
        LlmClient::with_transport(llm_config(), Box::new(transport)),
    );
    logs.insert("correctness".to_owned(), log);

    let mut request = request();
    request
        .config
        .skills
        .directories
        .push(root.path().join("skills"));
    let agent = request
        .config
        .agents
        .entry("correctness".to_owned())
        .or_default();
    agent.skill = Some("gated".to_owned());
    agent.preflight.local = vec!["gate".to_owned()];

    let outcome = run_review_with_clients(&request, clients, None).expect("review runs");
    let stats = outcome
        .manifest
        .agents
        .iter()
        .find(|stats| stats.id == "correctness")
        .unwrap();
    assert_eq!(stats.preflight.len(), 1);
    assert!(!stats.preflight[0].ok);
    assert!(
        stats.preflight[0].result.contains("boom"),
        "{}",
        stats.preflight[0].result
    );

    // The failure text reached the model as context.
    let first = logs.get("correctness").unwrap().request(0);
    let messages = first["messages"].as_array().unwrap();
    let user = messages
        .iter()
        .find(|message| message["role"] == "user")
        .unwrap();
    let content = user["content"].as_str().unwrap();
    assert!(content.contains("[exit status: 3]"), "got: {content}");
    assert!(content.contains("boom"), "got: {content}");
}

#[test]
fn preflight_selects_scripts_by_review_mode() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("skills").join("gated");
    std::fs::create_dir_all(dir.join("scripts")).unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        "---\nname: gated\ndescription: \"Skill for testing.\"\n---\n\nbody\n",
    )
    .unwrap();
    // Both gates report the environment they ran with; args ride stdin.
    let gate_body = "#!/bin/sh\necho \"mode:$TABA_REVIEW_MODE base:$TABA_DIFF_BASE head:${TABA_DIFF_HEAD:-unset} file:$(head -1 \"$TABA_DIFF_FILE\")\"\n";
    std::fs::write(dir.join("scripts").join("gate-local"), gate_body).unwrap();
    std::fs::write(dir.join("scripts").join("gate-pr"), gate_body).unwrap();

    let pr_mode = ReviewMode::PullRequest {
        base: "basesha".to_owned(),
        head: "headsha".to_owned(),
    };

    // Local mode runs the local list only.
    let mut local_request = request();
    local_request.mode = ReviewMode::Local;
    local_request
        .config
        .skills
        .directories
        .push(root.path().join("skills"));
    let agent = local_request
        .config
        .agents
        .entry("correctness".to_owned())
        .or_default();
    agent.skill = Some("gated".to_owned());
    agent.preflight.local = vec!["gate-local".to_owned()];
    agent.preflight.pr = vec!["gate-pr".to_owned()];

    let (mut clients, mut logs) = clients_for(&[], vec![synth_empty()]);
    let (transport, log) = ScriptedTransport::new(vec![ok(&empty_json())]);
    clients.insert(
        "correctness".to_owned(),
        LlmClient::with_transport(llm_config(), Box::new(transport)),
    );
    logs.insert("correctness".to_owned(), log);

    let outcome = run_review_with_clients(&local_request, clients, None).expect("review runs");
    let stats = outcome
        .manifest
        .agents
        .iter()
        .find(|stats| stats.id == "correctness")
        .unwrap();
    assert_eq!(stats.preflight.len(), 1);
    assert_eq!(stats.preflight[0].script, "gate-local");
    assert!(stats.preflight[0].ok, "{}", stats.preflight[0].result);
    let first = logs.get("correctness").unwrap().request(0);
    let content = first["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "user")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(
        content.contains("mode:local base:HEAD head:unset file:diff --git a/src/example.c"),
        "got: {content}"
    );

    // PR mode runs the pr list only, with the PR's endpoints in the
    // environment.
    let mut pr_request = request();
    pr_request.mode = pr_mode.clone();
    pr_request
        .config
        .skills
        .directories
        .push(root.path().join("skills"));
    let agent = pr_request
        .config
        .agents
        .entry("correctness".to_owned())
        .or_default();
    agent.skill = Some("gated".to_owned());
    agent.preflight.local = vec!["gate-local".to_owned()];
    agent.preflight.pr = vec!["gate-pr".to_owned()];

    let (mut clients, mut logs) = clients_for(&[], vec![synth_empty()]);
    let (transport, log) = ScriptedTransport::new(vec![ok(&empty_json())]);
    clients.insert(
        "correctness".to_owned(),
        LlmClient::with_transport(llm_config(), Box::new(transport)),
    );
    logs.insert("correctness".to_owned(), log);

    let outcome = run_review_with_clients(&pr_request, clients, None).expect("review runs");
    let stats = outcome
        .manifest
        .agents
        .iter()
        .find(|stats| stats.id == "correctness")
        .unwrap();
    assert_eq!(stats.preflight.len(), 1);
    assert_eq!(stats.preflight[0].script, "gate-pr");
    let first = logs.get("correctness").unwrap().request(0);
    let content = first["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "user")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(
        content.contains(
            "mode:pull-request base:basesha head:headsha file:diff --git a/src/example.c",
        ),
        "got: {content}"
    );

    // Shared entries run in PR mode too.
    let mut shared_request = request();
    shared_request.mode = pr_mode.clone();
    shared_request
        .config
        .skills
        .directories
        .push(root.path().join("skills"));
    let agent = shared_request
        .config
        .agents
        .entry("correctness".to_owned())
        .or_default();
    agent.skill = Some("gated".to_owned());
    agent.preflight.shared = vec!["gate-local".to_owned()];

    let (mut clients, _logs) = clients_for(&[], vec![synth_empty()]);
    let (transport, _log) = ScriptedTransport::new(vec![ok(&empty_json())]);
    clients.insert(
        "correctness".to_owned(),
        LlmClient::with_transport(llm_config(), Box::new(transport)),
    );
    let outcome = run_review_with_clients(&shared_request, clients, None).expect("review runs");
    let stats = outcome
        .manifest
        .agents
        .iter()
        .find(|stats| stats.id == "correctness")
        .unwrap();
    assert_eq!(stats.preflight.len(), 1);
    assert_eq!(stats.preflight[0].script, "gate-local");

    // No preflight configuration: nothing runs in either mode.
    let mut bare_request = request();
    bare_request.mode = pr_mode;
    bare_request
        .config
        .skills
        .directories
        .push(root.path().join("skills"));
    let agent = bare_request
        .config
        .agents
        .entry("correctness".to_owned())
        .or_default();
    agent.skill = Some("gated".to_owned());

    let (mut clients, _logs) = clients_for(&[], vec![synth_empty()]);
    let (transport, _log) = ScriptedTransport::new(vec![ok(&empty_json())]);
    clients.insert(
        "correctness".to_owned(),
        LlmClient::with_transport(llm_config(), Box::new(transport)),
    );
    let outcome = run_review_with_clients(&bare_request, clients, None).expect("review runs");
    let stats = outcome
        .manifest
        .agents
        .iter()
        .find(|stats| stats.id == "correctness")
        .unwrap();
    assert!(stats.preflight.is_empty());
}

#[test]
fn preflight_without_a_skill_fails_loudly() {
    let mut request = request();
    request
        .config
        .agents
        .entry("correctness".to_owned())
        .or_default()
        .preflight
        .local = vec!["gate".to_owned()];

    let (clients, _logs) = clients_for(
        &[("correctness", vec![ok(&empty_json())])],
        vec![synth_empty()],
    );
    let err = run_review_with_clients(&request, clients, None).unwrap_err();
    assert!(
        err.to_string().contains("preflight requires a bound skill"),
        "{err}"
    );
}

#[test]
fn preflight_with_unknown_script_fails_loudly() {
    let root = tempfile::tempdir().unwrap();
    write_preflight_skill(root.path());

    let mut request = request();
    request
        .config
        .skills
        .directories
        .push(root.path().join("skills"));
    let agent = request
        .config
        .agents
        .entry("correctness".to_owned())
        .or_default();
    agent.skill = Some("gated".to_owned());
    agent.preflight.local = vec!["no-such-script".to_owned()];

    let (clients, _logs) = clients_for(
        &[("correctness", vec![ok(&empty_json())])],
        vec![synth_empty()],
    );
    let err = run_review_with_clients(&request, clients, None).unwrap_err();
    assert!(err.to_string().contains("not found"), "{err}");
}

#[test]
fn config_max_findings_caps_specialist_output() {
    // Two schema-valid findings citing different files (a single file
    // would let pre_merge hide the cap); the second file is added to
    // the diff so both cite files that exist.
    let body = r#"{"agent":"correctness","findings":[{"title":"Subtraction replaces addition","severity":"high","confidence":"high","file":"src/example.c","line":2,"category":"caused-by-patch","rationale":"r","problem":"p","impact":"i","evidence":"return left - right;","recommendation":"Restore the addition operator."},{"title":"Doubled helper result","severity":"medium","confidence":"high","file":"src/helper.c","line":2,"category":"caused-by-patch","rationale":"r","problem":"p","impact":"i","evidence":"return x + x;","recommendation":"Restore the single addition."}]}"#;
    let second_file = "diff --git a/src/helper.c b/src/helper.c\nindex 1111111..2222222 100644\n--- a/src/helper.c\n+++ b/src/helper.c\n@@ -1,3 +1,3 @@\n int twice(int x) {\n-    return x;\n+    return x + x;\n }\n";
    let mut request = request();
    request.diff_text = format!(
        "{}\n{}",
        request.diff_text.trim_end_matches('\n'),
        second_file
    );
    request
        .config
        .agents
        .entry("correctness".to_owned())
        .or_default()
        .max_findings = Some(1);

    let (clients, _logs) = clients_for(&[("correctness", vec![ok(body)])], vec![synth_empty()]);
    let outcome = run_review_with_clients(&request, clients, None).expect("review runs");

    let stats = outcome
        .manifest
        .agents
        .iter()
        .find(|stats| stats.id == "correctness")
        .unwrap();
    assert_eq!(stats.findings_accepted, 1);
}

#[test]
fn stats_funnel_counts_end_to_end() {
    // One reply, three considerations: one with evidence present in the
    // diff (confirmed), one citing absent evidence (demoted), one raw
    // question (low confidence -> dropped by the default high gate).
    let body = r#"{"agent":"correctness","findings":[{"title":"Subtraction replaces addition","severity":"high","confidence":"high","file":"src/example.c","line":2,"category":"caused-by-patch","rationale":"r","problem":"p","impact":"i","evidence":"return left - right;","recommendation":"Restore the addition operator."},{"title":"Invented evidence finding","severity":"medium","confidence":"high","file":"src/example.c","line":2,"category":"caused-by-patch","rationale":"r","problem":"p","impact":"i","evidence":"this string does not appear in the diff at all","recommendation":"n/a"},{"title":"Did you mean subtraction?","severity":"low","confidence":"low","file":"src/example.c","line":2,"category":"question","rationale":"r","problem":"p","impact":"i","evidence":"e","recommendation":"n/a"}]}"#;
    let (clients, _logs) = clients_for(&[("correctness", vec![ok(body)])], vec![synth_ok()]);
    let (tx, rx) = std::sync::mpsc::channel();
    let outcome = run_review_with_clients(&request(), clients, Some(&tx)).expect("review runs");

    let stats = &outcome.stats;
    assert_eq!(stats.considerations_emitted, 3);
    assert_eq!(stats.considerations_accepted, 1);
    assert_eq!(stats.considerations_refuted, 1);
    assert_eq!(stats.considerations_capped, 0);
    assert_eq!(stats.questions_raw, 1);
    assert_eq!(stats.questions_dropped_gate, 1);
    assert_eq!(stats.pre_merge_input, 1);
    assert_eq!(stats.pre_merge_output, 1);
    assert_eq!(stats.synthesis_input, 1);
    assert_eq!(stats.synthesis_accepted, 1);
    assert_eq!(stats.synthesis_refuted, 0);
    assert_eq!(stats.dedup_input, 1);
    assert_eq!(stats.dedup_output, 1);
    assert_eq!(stats.dedup_removed(), 0);
    assert_eq!(stats.findings_final, 1);
    assert_eq!(stats.questions_final, 1);

    let row = stats
        .agents
        .iter()
        .find(|agent| agent.id == "correctness")
        .expect("correctness row present");
    assert_eq!(row.findings_raw, 3);
    assert_eq!(row.findings_refuted, 1);
    assert_eq!(row.questions_raw, 1);
    assert_eq!(
        stats.total_tools(),
        stats.agents.iter().map(|a| a.tool_calls).sum::<u32>()
    );

    drop(tx);
    let events: Vec<ReviewEvent> = rx.iter().collect();
    let terminal = events.last().expect("terminal event present");
    assert!(
        matches!(terminal, ReviewEvent::Finished { stats, .. } if stats.findings_final == 1),
        "terminal event must carry the stats: {terminal:?}"
    );
}

#[test]
fn stats_funnel_capped() {
    // Same two confirmed findings as the cap test: the per-agent
    // `max_findings` drops the second, recorded as `capped`.
    let body = r#"{"agent":"correctness","findings":[{"title":"Subtraction replaces addition","severity":"high","confidence":"high","file":"src/example.c","line":2,"category":"caused-by-patch","rationale":"r","problem":"p","impact":"i","evidence":"return left - right;","recommendation":"Restore the addition operator."},{"title":"Doubled helper result","severity":"medium","confidence":"high","file":"src/helper.c","line":2,"category":"caused-by-patch","rationale":"r","problem":"p","impact":"i","evidence":"return x + x;","recommendation":"Restore the single addition."}]}"#;
    let second_file = "diff --git a/src/helper.c b/src/helper.c\nindex 1111111..2222222 100644\n--- a/src/helper.c\n+++ b/src/helper.c\n@@ -1,3 +1,3 @@\n int twice(int x) {\n-    return x;\n+    return x + x;\n }\n";
    let mut review = request();
    review.diff_text = format!(
        "{}\n{}",
        review.diff_text.trim_end_matches('\n'),
        second_file
    );
    review
        .config
        .agents
        .entry("correctness".to_owned())
        .or_default()
        .max_findings = Some(1);

    let (clients, _logs) = clients_for(&[("correctness", vec![ok(body)])], vec![synth_empty()]);
    let outcome = run_review_with_clients(&review, clients, None).expect("review runs");

    assert_eq!(outcome.stats.considerations_emitted, 2);
    assert_eq!(outcome.stats.considerations_capped, 1);
    assert_eq!(outcome.stats.considerations_accepted, 1);
    let row = outcome
        .stats
        .agents
        .iter()
        .find(|agent| agent.id == "correctness")
        .expect("correctness row present");
    assert_eq!(row.findings_capped, 1);
    assert_eq!(row.findings_raw, 2);
}

// ---------------------------------------------------------------------------
// PR claims and PR data in the review context.
// ---------------------------------------------------------------------------

/// A snapshot with title, description, and two commits.
fn pr_snapshot() -> reviewer::PrSnapshot {
    reviewer::PrSnapshot {
        number: 42,
        title: "Fix the token refresh race".to_owned(),
        description: "Two sessions could interleave and drop the refresh \
                      token; this serializes the refresh."
            .to_owned(),
        author: "author".to_owned(),
        created_at: "2026-10-27".to_owned(),
        url: "https://github.com/owner/repo/pull/42".to_owned(),
        base_sha: "basesha".to_owned(),
        head_sha: "headsha".to_owned(),
        base_branch: Some("main".to_owned()),
        labels: vec!["bug".to_owned()],
        commits: vec![
            reviewer::PrCommit {
                sha: "0123456789abcdef".to_owned(),
                message: "Serialize token refresh".to_owned(),
            },
            reviewer::PrCommit {
                sha: "fedcba9876543210".to_owned(),
                message: "Add a regression test".to_owned(),
            },
        ],
        files: Vec::new(),
        review_threads: Vec::new(),
    }
}

#[test]
fn claims_reach_specialists_and_synthesizer() {
    let (clients, logs) = clients_for(
        &[
            (
                "correctness",
                vec![ok(&finding_json(
                    "correctness",
                    "return left - right;",
                    2,
                    "caused-by-patch",
                ))],
            ),
            ("security", vec![ok(&empty_json())]),
        ],
        vec![synth_ok()],
    );
    let mut review_request = request();
    review_request.pr = Some(pr_snapshot());
    let outcome = run_review_with_clients(&review_request, clients, None).expect("review runs");
    assert_eq!(outcome.report.findings.len(), 1);

    for agent in ["correctness", "security"] {
        let recorded = logs.get(agent).unwrap().request(0);
        let content = recorded["messages"][1]["content"].as_str().unwrap();
        let claims = content
            .find("--- BEGIN CHANGE CLAIMS ---")
            .unwrap_or_else(|| panic!("{agent} must receive the claims section", agent = agent));
        let claims_end = content.find("--- END CHANGE CLAIMS ---").unwrap();
        let diff = content.find("--- BEGIN DIFF ---").unwrap();
        let repo_facts = content.find("REPOSITORY CONTEXT").unwrap();
        // Order: repo header -> repo facts -> change claims -> diff.
        assert!(
            repo_facts < claims && claims_end < diff,
            "{agent} claims must sit between repo facts and the diff:\n{content}"
        );
        assert!(
            content.contains("PR title: Fix the token refresh race"),
            "{agent} must see the PR title:\n{content}"
        );
        assert!(
            content.contains("- 0123456789ab: Serialize token refresh"),
            "{agent} must see the commit messages:\n{content}"
        );
    }

    // The synthesizer receives the same claims section.
    let synth_recorded = logs.get("synthesizer").unwrap().request(0);
    let synth_content = synth_recorded["messages"][1]["content"].as_str().unwrap();
    assert!(
        synth_content.contains("--- BEGIN CHANGE CLAIMS ---"),
        "the synthesizer must see the claims:\n{synth_content}"
    );
    assert!(
        synth_content.contains("Never turn a claim into a finding"),
        "the synthesizer framing must be present:\n{synth_content}"
    );

    // Without a snapshot, no message anywhere carries the section.
    let (clients, logs) = clients_for(
        &[("correctness", vec![ok(&empty_json())])],
        vec![synth_empty()],
    );
    let review_request = request();
    assert!(review_request.pr.is_none());
    run_review_with_clients(&review_request, clients, None).expect("review runs");
    for (agent_id, log) in &logs {
        if agent_id == "deduplicator" && log.request_count() == 0 {
            // Skipped: no current items and an empty cache.
            continue;
        }
        let recorded = log.request(0);
        let content = recorded["messages"][1]["content"].as_str().unwrap();
        assert!(!content.contains("CHANGE CLAIMS"));
    }
}

#[test]
fn skill_bound_agent_receives_claims_section() {
    let root = tempfile::tempdir().unwrap();
    let instructions = "CUSTOM SKILL RULES: review with my rules.";
    write_skill(root.path(), "custom-correctness", instructions, &[]);

    let (mut clients, mut logs) = clients_for(&[], vec![synth_empty()]);
    let (transport, log) = ScriptedTransport::new(vec![ok(&empty_json())]);
    clients.insert(
        "correctness".to_owned(),
        LlmClient::with_transport(llm_config(), Box::new(transport)),
    );
    logs.insert("correctness".to_owned(), log);

    let mut review_request = request();
    review_request.pr = Some(pr_snapshot());
    review_request
        .config
        .skills
        .directories
        .push(root.path().join("skills"));
    review_request
        .config
        .agents
        .entry("correctness".to_owned())
        .or_default()
        .skill = Some("custom-correctness".to_owned());

    let outcome = run_review_with_clients(&review_request, clients, None).expect("review runs");
    assert!(!outcome.report.has_confirmed_findings());

    // The system prompt is the skill's; the user message still carries
    // the engine-built claims section — prompt replacement does not
    // bypass it.
    let first = logs.get("correctness").unwrap().request(0);
    let system = first["messages"][0]["content"].as_str().unwrap();
    assert_eq!(system, instructions);
    let content = first["messages"][1]["content"].as_str().unwrap();
    assert!(
        content.contains("--- BEGIN CHANGE CLAIMS ---"),
        "the skill-bound agent must still receive the claims:\n{content}"
    );
    assert!(content.contains("PR title: Fix the token refresh race"));
}

#[test]
fn pr_json_available_to_skill_scripts() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("skills").join("gated");
    std::fs::create_dir_all(dir.join("scripts")).unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        "---\nname: gated\ndescription: \"Skill for testing.\"\n---\n\nbody\n",
    )
    .unwrap();
    // The gate reads the PR number out of the snapshot JSON.
    std::fs::write(
        dir.join("scripts").join("gate"),
        "#!/bin/sh\necho \"pr:$(grep -o '\"number\": 42' \"$TABA_PR_JSON\" | head -1)\"\n",
    )
    .unwrap();

    let gated_request = |pr: Option<reviewer::PrSnapshot>| {
        let mut request = request();
        request.mode = ReviewMode::PullRequest {
            base: "basesha".to_owned(),
            head: "headsha".to_owned(),
        };
        request.pr = pr;
        request
            .config
            .skills
            .directories
            .push(root.path().join("skills"));
        let agent = request
            .config
            .agents
            .entry("correctness".to_owned())
            .or_default();
        agent.skill = Some("gated".to_owned());
        agent.preflight.pr = vec!["gate".to_owned()];
        request
    };

    // PR review: the snapshot JSON is on disk and readable.
    let (mut clients, mut logs) = clients_for(&[], vec![synth_empty()]);
    let (transport, log) = ScriptedTransport::new(vec![ok(&empty_json())]);
    clients.insert(
        "correctness".to_owned(),
        LlmClient::with_transport(llm_config(), Box::new(transport)),
    );
    logs.insert("correctness".to_owned(), log);
    let outcome = run_review_with_clients(&gated_request(Some(pr_snapshot())), clients, None)
        .expect("review runs");
    let stats = outcome
        .manifest
        .agents
        .iter()
        .find(|stats| stats.id == "correctness")
        .unwrap();
    assert_eq!(stats.preflight.len(), 1);
    assert!(stats.preflight[0].ok, "{}", stats.preflight[0].result);
    assert_eq!(stats.preflight[0].result, "pr:\"number\": 42");
    let first = logs.get("correctness").unwrap().request(0);
    let content = first["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "user")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(
        content.contains("[preflight: gate]\npr:\"number\": 42"),
        "the gate output must be injected:\n{content}"
    );

    // No snapshot (local review): the variable is unset.
    std::fs::write(
        dir.join("scripts").join("gate"),
        "#!/bin/sh\necho \"pr:${TABA_PR_JSON:-unset}\"\n",
    )
    .unwrap();
    let (mut clients, _logs) = clients_for(&[], vec![synth_empty()]);
    let (transport, _log) = ScriptedTransport::new(vec![ok(&empty_json())]);
    clients.insert(
        "correctness".to_owned(),
        LlmClient::with_transport(llm_config(), Box::new(transport)),
    );
    let mut local_request = gated_request(None);
    local_request.mode = ReviewMode::Local;
    local_request
        .config
        .agents
        .get_mut("correctness")
        .unwrap()
        .preflight
        .local = vec!["gate".to_owned()];
    let outcome = run_review_with_clients(&local_request, clients, None).expect("review runs");
    let stats = outcome
        .manifest
        .agents
        .iter()
        .find(|stats| stats.id == "correctness")
        .unwrap();
    assert_eq!(stats.preflight.len(), 1);
    assert_eq!(stats.preflight[0].result, "pr:unset");
}

#[test]
fn planner_notes_reach_every_specialist_prompt() {
    // The planner runs before the fan-out and its notes are injected
    // into every specialist's user message as untrusted data.
    let (mut clients, mut logs) = clients_for(&[], vec![synth_empty()]);
    let (transport, log) = ScriptedTransport::new(vec![ok(
        r#"{"agent":"planner","notes":"src/example.c is included by src/caller.c (line 3)."}"#,
    )]);
    clients.insert(
        "planner".to_owned(),
        LlmClient::with_transport(llm_config(), Box::new(transport)),
    );
    logs.insert("planner".to_owned(), log);
    let (transport, log) = ScriptedTransport::new(vec![ok(&empty_json())]);
    clients.insert(
        "correctness".to_owned(),
        LlmClient::with_transport(llm_config(), Box::new(transport)),
    );
    logs.insert("correctness".to_owned(), log);

    let outcome = run_review_with_clients(&request(), clients, None).expect("review runs");
    assert_eq!(outcome.report.verdict, ReviewVerdict::ApproveMerge);

    // The specialist's user message carries the notes between
    // engine-built markers.
    let content = logs.get("correctness").unwrap().request(0)["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "user")
        .unwrap()["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        content.contains("--- RESEARCH NOTES (produced by a preparation agent"),
        "notes section must open with the framing line:\n{content}"
    );
    assert!(
        content.contains("src/example.c is included by src/caller.c (line 3)."),
        "the distilled notes must be verbatim:\n{content}"
    );
    assert!(content.contains("--- END RESEARCH NOTES ---"));

    // The manifest records the planner as a run agent.
    assert!(
        outcome
            .manifest
            .agents
            .iter()
            .any(|stats| stats.id == "planner"),
        "planner stats must be recorded"
    );
}

#[test]
fn planner_consulted_files_become_quotable_context() {
    // The planner's `files` picks are engine-read into the expansion
    // channel: specialists see the verbatim contents and can cite
    // them as evidence for findings about unchanged files.
    let (mut clients, mut logs) = clients_for(&[], vec![synth_empty()]);
    let (transport, log) = ScriptedTransport::new(vec![ok(
        r#"{"agent":"planner","notes":"the manifest pins the crate name",
        "files":["Cargo.toml","src/example.c"]}"#,
    )]);
    clients.insert(
        "planner".to_owned(),
        LlmClient::with_transport(llm_config(), Box::new(transport)),
    );
    logs.insert("planner".to_owned(), log);
    let finding = concat!(
        r#"{"agent":"correctness","findings":[{"#,
        r#""title":"Manifest advertises the wrong name","#,
        r#""severity":"medium","confidence":"high","file":"Cargo.toml","line":3,"#,
        r#""category":"caused-by-patch","rationale":"the manifest no longer matches","#,
        r#""problem":"p","impact":"i","evidence":"name = \"example-fixture-repo\"","#,
        r#""recommendation":"r"}]}"#
    );
    let (transport, log) = ScriptedTransport::new(vec![ok(finding)]);
    clients.insert(
        "correctness".to_owned(),
        LlmClient::with_transport(llm_config(), Box::new(transport)),
    );
    logs.insert("correctness".to_owned(), log);
    let final_finding = concat!(
        r#"[{"title":"Manifest advertises the wrong name","#,
        r#""severity":"medium","confidence":"high","file":"Cargo.toml","line":3,"#,
        r#""category":"caused-by-patch","rationale":"the manifest no longer matches","#,
        r#""problem":"p","impact":"i","evidence":"name = \"example-fixture-repo\"","#,
        r#""recommendation":"r","sources":["correctness"]}]"#
    );
    let (transport, log) = ScriptedTransport::new(vec![ok(&synth_body(
        final_finding,
        "One confirmed finding about the consulted manifest.",
    ))]);
    clients.insert(
        "synthesizer".to_owned(),
        LlmClient::with_transport(llm_config(), Box::new(transport)),
    );
    logs.insert("synthesizer".to_owned(), log);

    let outcome = run_review_with_clients(&request(), clients, None).expect("review runs");

    // The specialist's user message carries the consulted file's
    // verbatim contents inside the repository context section.
    let content = logs.get("correctness").unwrap().request(0)["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "user")
        .unwrap()["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        content.contains("name = \"example-fixture-repo\""),
        "the consulted manifest must be verbatim in the prompt:\n{content}"
    );

    // The consulted-file evidence validates at both stages, so the
    // finding survives synthesis and confirms — even though
    // Cargo.toml is not in the diff.
    assert!(
        outcome
            .report
            .findings
            .iter()
            .any(|f| f.file == "Cargo.toml"),
        "the indirectly-cited finding must confirm; findings: {:#?}\nquestions: {:#?}",
        outcome.report.findings,
        outcome.report.questions
    );
}

#[test]
fn planner_failure_degrades_to_a_recorded_gap() {
    // A planner that cannot produce notes must not fail the review;
    // the gap is recorded under *Checks Not Performed*.
    let (mut clients, _logs) = clients_for(&[], vec![synth_empty()]);
    let (transport, _log) = ScriptedTransport::new(vec![ok("not json at all")]);
    clients.insert(
        "planner".to_owned(),
        LlmClient::with_transport(llm_config(), Box::new(transport)),
    );
    let (transport, _log) = ScriptedTransport::new(vec![ok(&empty_json())]);
    clients.insert(
        "correctness".to_owned(),
        LlmClient::with_transport(llm_config(), Box::new(transport)),
    );

    let outcome = run_review_with_clients(&request(), clients, None).expect("review runs");
    assert!(
        outcome
            .report
            .checks_not_performed
            .iter()
            .any(|check| check.contains("planner agent) failed")),
        "the failure must be recorded: {:?}",
        outcome.report.checks_not_performed
    );
    // And no notes section is injected.
}

#[test]
fn planner_disabled_by_config_skips_the_step() {
    // `[agents.planner] enabled = false` restores the old pipeline:
    // no planner call even when a client is present.
    let mut config = Config::default();
    config
        .agents
        .entry("planner".to_owned())
        .or_default()
        .enabled = Some(false);
    let (mut clients, mut logs) = clients_for(&[], vec![synth_empty()]);
    let (transport, log) = ScriptedTransport::new(vec![Step::Fail(LlmError::Network(
        "must not be called".into(),
    ))]);
    clients.insert(
        "planner".to_owned(),
        LlmClient::with_transport(llm_config(), Box::new(transport)),
    );
    logs.insert("planner".to_owned(), log);
    let (transport, _log) = ScriptedTransport::new(vec![ok(&empty_json())]);
    clients.insert(
        "correctness".to_owned(),
        LlmClient::with_transport(llm_config(), Box::new(transport)),
    );

    let outcome = run_review_with_clients(
        &reviewer::ReviewRequest {
            config,
            ..request()
        },
        clients,
        None,
    )
    .expect("review runs");
    assert_eq!(logs.get("planner").unwrap().request_count(), 0);
    assert!(
        outcome
            .report
            .checks_not_performed
            .iter()
            .any(|check| check.contains("did not run")),
        "the skip must be recorded: {:?}",
        outcome.report.checks_not_performed
    );
}

#[test]
fn planner_absence_is_recorded_but_review_is_unchanged() {
    // No planner client at all: exactly the pre-planner behavior —
    // no preparation note in the report, no RESEARCH NOTES framing.
    let (clients, logs) = clients_for(
        &[("correctness", vec![ok(&empty_json())])],
        vec![synth_empty()],
    );
    let outcome = run_review_with_clients(&request(), clients, None).expect("review runs");
    assert!(
        !outcome
            .report
            .checks_not_performed
            .iter()
            .any(|check| check.contains("planner") || check.contains("preparation")),
        "no planner entry without a planner client or config: {:?}",
        outcome.report.checks_not_performed
    );
    let content = logs.get("correctness").unwrap().request(0)["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "user")
        .unwrap()["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(!content.contains("RESEARCH NOTES"));
}

#[test]
fn planner_reads_files_through_the_tool() {
    // The planner may call read_files; a real file read populates the
    // next tool message, and the planner's final notes flow as above.
    let (mut clients, _logs) = clients_for(&[], vec![synth_empty()]);
    let read_call = serde_json::json!({
        "model": "test-model",
        "choices": [{"index": 0, "finish_reason": "tool_calls", "message": {
            "content": null,
            "tool_calls": [{
                "id": "call-1",
                "type": "function",
                "function": {
                    "name": "read_files",
                    "arguments": "{\"paths\": \"src/example.c\"}"
                }
            }]
        }}]
    })
    .to_string();
    let (transport, log) = ScriptedTransport::new(vec![
        Step::Ok(read_call.clone()),
        ok(r#"{"agent":"planner","notes":"read it"}"#),
    ]);
    clients.insert(
        "planner".to_owned(),
        LlmClient::with_transport(llm_config(), Box::new(transport)),
    );
    let (transport, _log) = ScriptedTransport::new(vec![ok(&empty_json())]);
    clients.insert(
        "correctness".to_owned(),
        LlmClient::with_transport(llm_config(), Box::new(transport)),
    );

    let outcome = run_review_with_clients(&request(), clients, None).expect("review runs");
    assert!(
        outcome
            .manifest
            .agents
            .iter()
            .any(|stats| stats.id == "planner"),
        "planner must complete with notes"
    );
    // The second planner request carries the tool result message.
    let second = log.request(1)["messages"].as_array().unwrap().clone();
    assert!(
        second.iter().any(|message| message["role"] == "tool"
            && message["content"].as_str().unwrap().contains("int add(")),
        "the read file content must flow back: {second:?}"
    );
}

// ───────────────────────────────────────────────────────────────────────
// Model-aware context budgeting.
// ───────────────────────────────────────────────────────────────────────

#[test]
fn window_sizes_the_expansion_budget() {
    // A per-agent window sizes the shared expansion budget: the
    // tightest participating window wins (here correctness, 96K);
    // the provider window (256K) would otherwise dominate.
    let mut config = Config {
        provider_context_window: Some(256 * 1024),
        ..Config::default()
    };
    config
        .agents
        .entry("correctness".to_owned())
        .or_default()
        .context_window = Some(96 * 1024);
    config
        .agents
        .entry("planner".to_owned())
        .or_default()
        .enabled = Some(false);

    let request = request_with_config(config);
    // max_diff_tokens unset: auto. Tightest participating window
    // (correctness: 96K); provider window (256K) would be looser.
    // reserve = window/10; output cap default 16_384.
    let expected_budget = 96 * 1024 - 16_384 - (96 * 1024) / 10;

    let (clients, _logs) = clients_for(
        &[("correctness", vec![ok(&empty_json())])],
        vec![synth_empty()],
    );
    let outcome = run_review_with_clients(&request, clients, None).expect("review runs");

    let budget = outcome.manifest.context.as_ref().unwrap().budget_tokens;
    assert_eq!(budget, Some(expected_budget));
    // The window lets the single changed file expand (as it always
    // did); the budget on the manifest pins the model-aware path —
    // without it the engine would have spent unknown share of a
    // windowless default.
    assert_eq!(outcome.manifest.context.as_ref().unwrap().expanded_files, 1);
}

#[test]
fn max_diff_tokens_caps_the_window_budget() {
    let mut config = Config {
        provider_context_window: Some(256 * 1024),
        ..Config::default()
    };
    config.limits.max_diff_tokens = Some(10); // below the diff's approx tokens, like the legacy cap test
    config
        .agents
        .entry("planner".to_owned())
        .or_default()
        .enabled = Some(false);

    let request = request_with_config(config);
    let (clients, _logs) = clients_for(
        &[(
            "correctness",
            vec![ok(&finding_json(
                "correctness",
                "return left - right;",
                3,
                "caused-by-patch",
            ))],
        )],
        vec![synth_ok()],
    );
    let outcome = run_review_with_clients(&request, clients, None).expect("review runs");

    assert_eq!(
        outcome.manifest.context.as_ref().unwrap().budget_tokens,
        Some(10)
    );
    // 100 tokens is below the diff itself: expansion is skipped and
    // the skip is recorded, exactly like the legacy cap test.
    assert!(
        outcome
            .report
            .checks_not_performed
            .iter()
            .any(|c| c.contains("exceeds the token budget"))
    );
    assert_eq!(outcome.manifest.context.as_ref().unwrap().expanded_files, 0);
}

#[test]
fn no_window_keeps_the_legacy_budget() {
    // No window anywhere: the manifest records no model-aware budget,
    // and the review is exactly the pre-change pipeline.
    let mut config = Config::default();
    config
        .agents
        .entry("planner".to_owned())
        .or_default()
        .enabled = Some(false);
    let request = request_with_config(config);
    let (clients, _logs) = clients_for(
        &[(
            "correctness",
            vec![ok(&finding_json(
                "correctness",
                "return left - right;",
                3,
                "caused-by-patch",
            ))],
        )],
        vec![synth_ok()],
    );
    let outcome = run_review_with_clients(&request, clients, None).expect("review runs");

    assert_eq!(
        outcome.manifest.context.as_ref().unwrap().budget_tokens,
        None
    );
    // The legacy expansion still happens for the one changed file.
    assert_eq!(outcome.manifest.context.as_ref().unwrap().expanded_files, 1);
}

#[allow(dead_code)]
fn last_user_prompt(log: &common::RequestLog) -> String {
    let request = log.request(log.request_count() - 1);
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "user")
        .unwrap()["content"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[test]
fn uncapped_output_cap_falls_back_to_legacy_budget() {
    // An explicit 0 output cap means unlimited: the window's output
    // share is unbounded, so the model-aware derivation is refused
    // and the legacy path (60K, no max_diff_tokens) records None.
    let mut config = Config {
        provider_context_window: Some(256 * 1024),
        ..Config::default()
    };
    config
        .agents
        .entry("correctness".to_owned())
        .or_default()
        .max_output_tokens = Some(0);

    let request = request_with_config(config);
    let (clients, _logs) = clients_for(
        &[("correctness", vec![ok(&empty_json())])],
        vec![synth_empty()],
    );
    let outcome = run_review_with_clients(&request, clients, None).expect("review runs");

    assert_eq!(
        outcome.manifest.context.as_ref().unwrap().budget_tokens,
        None
    );
    assert_eq!(outcome.manifest.context.as_ref().unwrap().expanded_files, 1);
}

#[test]
fn global_uncapped_output_cap_falls_back_to_legacy_budget() {
    // Same, at the [limits] level: it applies to every agent.
    let mut config = Config {
        provider_context_window: Some(256 * 1024),
        ..Config::default()
    };
    config.limits.max_output_tokens = Some(0);

    let request = request_with_config(config);
    let (clients, _logs) = clients_for(
        &[("correctness", vec![ok(&empty_json())])],
        vec![synth_empty()],
    );
    let outcome = run_review_with_clients(&request, clients, None).expect("review runs");

    assert_eq!(
        outcome.manifest.context.as_ref().unwrap().budget_tokens,
        None
    );
    assert_eq!(outcome.manifest.context.as_ref().unwrap().expanded_files, 1);
}

/// Build a git repository in `dir` with one commit containing `files`
/// and the given final working-tree state. Returns the repo path.
fn git_repo_with(dir: &std::path::Path, files: &[(&str, &str)]) -> std::path::PathBuf {
    let repo = git2::Repository::init(dir).expect("init");
    let sig = git2::Signature::now("t", "t@example.com").expect("signature");
    let mut index = repo.index().expect("index");
    for (name, contents) in files {
        let full = dir.join(name);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).expect("mkdirs");
        }
        std::fs::write(&full, contents).expect("write");
        index
            .add_path(std::path::Path::new(name))
            .expect("add_path");
    }
    let tree_oid = index.write_tree().expect("write_tree");
    repo.commit(
        Some("HEAD"),
        &sig,
        &sig,
        "base commit",
        &repo.find_tree(tree_oid).expect("tree"),
        &[],
    )
    .expect("commit");
    dir.to_path_buf()
}

#[test]
fn specialist_read_files_tool_serves_base_revision_and_confirms_finding() {
    let root = tempfile::tempdir().unwrap();
    // Base commit: the caller file exists with base content.
    let repo_path = git_repo_with(
        root.path(),
        &[(
            "src/caller.c",
            "int caller(int x) {\n    return add(x, 1) + add(x, 2);\n}\n",
        )],
    );
    // Modify the working tree AFTER the base commit: the tool must
    // serve the base content, not this.
    std::fs::write(
        repo_path.join("src/caller.c"),
        "int caller(int x) {\n    return CHANGED_AFTER_BASE;\n}\n",
    )
    .unwrap();

    let mut request = request();
    request.repository = repo_path.clone();
    // Restrict to correctness so the scripted transports line up.
    request.agents = Some(vec!["correctness".to_owned()]);

    // Specialist: round 1 requests the caller via read_files; round 2
    // returns a finding whose evidence quotes the served base content
    // (a line that does NOT appear in the diff). The synthesizer
    // echoes the same finding (evidence re-verified against the base
    // tree) so it must survive synthesis.
    let synth_evidence = r#"[{"title":"Caller relies on addition","severity":"high","confidence":"high","file":"src/example.c","line":2,"category":"exposed-by-patch","rationale":"The caller sums two add() calls; with subtraction this returns x+1-(x+2).","problem":"The patch changes add() to subtraction, breaking every caller computing sums.","impact":"Caller results are wrong.","evidence":"return add(x, 1) + add(x, 2);","recommendation":"Restore the addition operator."}]"#;
    let synth_step = ok(&synth_body(
        synth_evidence,
        "One confirmed defect; caller relies on addition.",
    ));
    let (mut clients, _logs) = clients_for(&[], vec![synth_step]);
    let evidence = "return add(x, 1) + add(x, 2);";
    let finding = format!(
        r#"{{"agent":"correctness","findings":[{{"title":"Caller relies on addition","severity":"high","confidence":"high","file":"src/example.c","line":2,"category":"exposed-by-patch","rationale":"The caller sums two add() calls; with subtraction this returns x+1-(x+2).","problem":"The patch changes add() to subtraction, breaking every caller computing sums.","impact":"Caller results are wrong.","evidence":"{evidence}","recommendation":"Restore the addition operator."}}]}}"#
    );
    let (transport, log) = ScriptedTransport::new(vec![
        Step::Ok(tool_call_body(
            "c1",
            "read_files",
            r#"{"paths":"src/caller.c"}"#,
        )),
        ok(&finding),
    ]);
    clients.insert(
        "correctness".to_owned(),
        LlmClient::with_transport(llm_config(), Box::new(transport)),
    );

    let outcome = run_review_with_clients(&request, clients, None).expect("review runs");

    // Round 2's messages carry the role:"tool" result with the BASE
    // content, never the working-tree modification.
    let second = log.request(1);
    let messages = second["messages"].as_array().unwrap();
    let tool_message = messages
        .iter()
        .find(|message| message["role"] == "tool")
        .expect("tool result message");
    let content = tool_message["content"].as_str().unwrap();
    assert!(
        content.contains("return add(x, 1) + add(x, 2);"),
        "got: {content}"
    );
    assert!(!content.contains("CHANGED_AFTER_BASE"), "got: {content}");

    // The finding is confirmed (not demoted): evidence from the base
    // tree must count for the specialist-side check.
    assert_eq!(
        outcome.report.findings.len(),
        1,
        "finding must survive synthesis: {:?}",
        outcome.report
    );
    assert_eq!(
        outcome.report.findings[0].title,
        "Caller relies on addition"
    );
    assert!(outcome.report.questions.is_empty());

    // tool_calls counted for the correctness agent.
    let stats = outcome
        .manifest
        .agents
        .iter()
        .find(|s| s.id == "correctness")
        .expect("correctness stats");
    assert!(stats.tool_calls >= 1, "tool call counted: {stats:?}");
}

#[test]
fn base_unavailable_keeps_legacy_request_shape_and_records_note() {
    // A repository path outside any git repo: the base tree cannot
    // resolve, so no `read_files` tool is offered and the request
    // keeps the legacy streaming/json_object shape.
    let outside = tempfile::tempdir().unwrap();
    let mut request = request();
    request.repository = outside.path().to_path_buf();
    request.agents = Some(vec!["correctness".to_owned()]);

    let (mut clients, _logs) = clients_for(&[], vec![synth_empty()]);
    let (transport, log) = ScriptedTransport::new(vec![ok(&empty_json())]);
    clients.insert(
        "correctness".to_owned(),
        LlmClient::with_transport(llm_config(), Box::new(transport)),
    );

    let outcome = run_review_with_clients(&request, clients, None).expect("review runs");

    let first = log.request(0);
    assert!(first.get("tools").is_none(), "no tools offered: {first}");
    assert_eq!(
        first["response_format"]["type"], "json_object",
        "legacy shape kept: {first}"
    );
    assert!(
        outcome
            .report
            .checks_not_performed
            .iter()
            .any(|check| check.contains("Base repository tree unavailable")),
        "base-unavailable note recorded: {:?}",
        outcome.report.checks_not_performed
    );
}

#[test]
fn specialist_tool_budget_exhaustion_degrades_to_a_final_answer() {
    let root = tempfile::tempdir().unwrap();
    let repo_path = git_repo_with(
        root.path(),
        &[(
            "src/caller.c",
            "int caller(int x) {\n    return add(x, 1) + add(x, 2);\n}\n",
        )],
    );

    let mut request = request();
    request.repository = repo_path.clone();
    request.agents = Some(vec!["correctness".to_owned()]);

    // A budget-refusal must produce: tool-calls that do not fit get a
    // marker instead of executing, one forced final completion answers,
    // and the review still completes.
    let finding = finding_json("correctness", "return left - right;", 2, "caused-by-patch");
    let mut steps: Vec<Step> = Vec::new();
    for index in 0..24 {
        steps.push(Step::Ok(tool_call_body(
            &format!("c{index}"),
            "read_files",
            r#"{"paths":"src/caller.c"}"#,
        )));
    }
    // 25th request: the model still asks for a tool call, but the budget
    // is exhausted, so it is refused; the forced final completion answers.
    steps.push(Step::Ok(tool_call_body(
        "c25",
        "read_files",
        r#"{"paths":"src/caller.c"}"#,
    )));
    steps.push(ok(&finding));

    let (mut clients, _logs) = clients_for(&[], vec![synth_ok()]);
    let (transport, log) = ScriptedTransport::new(steps);
    clients.insert(
        "correctness".to_owned(),
        LlmClient::with_transport(llm_config(), Box::new(transport)),
    );

    let outcome = run_review_with_clients(&request, clients, None).expect("review runs");

    // The review completed: findings were merged and the synthesizer ran.
    assert_eq!(outcome.report.findings.len(), 1);
    let stats = outcome
        .manifest
        .agents
        .iter()
        .find(|s| s.id == "correctness")
        .unwrap();
    assert_eq!(stats.tool_calls, 24, "only the budgeted calls executed");
    assert!(stats.tool_calls_exhausted, "exhaustion recorded: {stats:?}");
    assert!(
        outcome
            .report
            .checks_not_performed
            .iter()
            .any(|check| check.contains("exhausted its tool-call budget")),
        "exhaustion note recorded: {:?}",
        outcome.report.checks_not_performed
    );

    // The forced final request carried a no-tools shape: the tools array
    // is absent and a nudge message asks for the answer.
    let final_request = log.request(25);
    assert!(
        final_request.get("tools").is_none(),
        "forced round must not offer tools: {final_request}"
    );
    let messages = final_request["messages"].as_array().unwrap();
    let nudge = messages
        .iter()
        .rfind(|m| m["role"] == "user")
        .and_then(|m| m["content"].as_str())
        .unwrap_or_default()
        .to_owned();
    assert!(
        nudge.contains("tool budget for this run is exhausted"),
        "nudge present: {nudge}"
    );
}

#[test]
fn specialist_repeated_read_files_calls_are_answered_inline() {
    let root = tempfile::tempdir().unwrap();
    let repo_path = git_repo_with(
        root.path(),
        &[(
            "src/caller.c",
            "int caller(int x) {\n    return add(x, 1) + add(x, 2);\n}\n",
        )],
    );

    let mut request = request();
    request.repository = repo_path.clone();
    request.agents = Some(vec!["correctness".to_owned()]);

    // The model asks for the same file twice; the second ask must be
    // answered inline without another base-tree read or evidence copy.
    let finding = finding_json("correctness", "return left - right;", 2, "caused-by-patch");
    let (mut clients, _logs) = clients_for(&[], vec![synth_ok()]);
    let (transport, log) = ScriptedTransport::new(vec![
        Step::Ok(tool_call_body(
            "c1",
            "read_files",
            r#"{"paths":"src/caller.c"}"#,
        )),
        Step::Ok(tool_call_body(
            "c2",
            "read_files",
            r#"{"paths":"src/caller.c"}"#,
        )),
        ok(&finding),
    ]);
    clients.insert(
        "correctness".to_owned(),
        LlmClient::with_transport(llm_config(), Box::new(transport)),
    );

    let outcome = run_review_with_clients(&request, clients, None).expect("review runs");
    assert_eq!(outcome.report.findings.len(), 1);

    // The second tool message is the inline pointer, not file content.
    let third = log.request(2);
    let messages = third["messages"].as_array().unwrap();
    let tool_messages: Vec<_> = messages.iter().filter(|m| m["role"] == "tool").collect();
    assert_eq!(tool_messages.len(), 2);
    let repeat = tool_messages[1]["content"].as_str().unwrap();
    assert!(
        repeat.contains("already served earlier in this review"),
        "repeat answered inline: {repeat}"
    );
}

/// Two specialists report the same defect with different titles at
/// different lines whose Jaccard similarity is below the pre-merge
/// threshold, so `pre_merge` does not catch them. The synthesizer
/// faithfully passes both findings through; the deduplicator merges
/// them.
#[test]
fn deduplicator_merges_duplicate_findings_across_agents() {
    // Distinct titles with little word overlap (Jaccard < 0.5) but the
    // same defect, reported ±2 lines apart.
    let correctness_reply = r#"{"agent":"correctness","findings":[{"title":"Off by one in loop bound","severity":"medium","confidence":"high","file":"src/example.c","line":2,"category":"caused-by-patch","rationale":"The loop bound is wrong.","problem":"The loop bound is off by one.","impact":"The loop reads one element too few.","evidence":"int add(int left, int right) {","recommendation":"Fix the bound."}]}"#;
    let security_reply = r#"{"agent":"security","findings":[{"title":"Subtraction replaces addition","severity":"high","confidence":"medium","file":"src/example.c","line":3,"category":"caused-by-patch","rationale":"The operator contradicts the contract.","problem":"The changed line computes a difference where a sum is required.","impact":"All callers computing sums return wrong results.","evidence":"return left - right;","recommendation":"Restore the addition operator."}]}"#;
    let synth_two_findings = synth_body(
        r#"[{"title":"Off by one in loop bound","severity":"medium","confidence":"high","file":"src/example.c","line":2,"category":"caused-by-patch","rationale":"The loop bound is wrong.","problem":"The loop bound is off by one.","impact":"The loop reads one element too few.","evidence":"int add(int left, int right) {","recommendation":"Fix the bound."},{"title":"Subtraction replaces addition","severity":"high","confidence":"medium","file":"src/example.c","line":3,"category":"caused-by-patch","rationale":"The operator contradicts the contract.","problem":"The changed line computes a difference where a sum is required.","impact":"All callers computing sums return wrong results.","evidence":"return left - right;","recommendation":"Restore the addition operator."}]"#,
        "Two reports of one defect.",
    );
    let (clients, logs) = clients_for_with_dedup(
        &[
            ("correctness", vec![ok(correctness_reply)]),
            ("security", vec![ok(security_reply)]),
        ],
        vec![ok(&synth_two_findings)],
        vec![ok(r#"{"groups":[{"items":["cf1","cf2"]}]}"#)],
    );
    let outcome = run_review_with_clients(&request(), clients, None).expect("review runs");

    assert_eq!(outcome.report.findings.len(), 1);
    let merged = &outcome.report.findings[0];
    assert_eq!(merged.severity, reviewer::Severity::High, "max severity");
    assert_eq!(
        merged.confidence,
        reviewer::Confidence::High,
        "max confidence"
    );
    assert!(merged.sources.contains(&"correctness".to_owned()));
    assert!(merged.sources.contains(&"security".to_owned()));
    assert!(merged.patch.is_some(), "patch attached");

    // The deduplicator saw both synthesized findings and no previous items.
    let dedup_log = logs.get("deduplicator").unwrap();
    assert_eq!(dedup_log.request_count(), 1);
    let content = dedup_log.request(0)["messages"][1]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(content.contains("Off by one in loop bound"));
    assert!(content.contains("Subtraction replaces addition"));
    assert!(content.contains("\"previous_findings\": []"));
}

/// A confirmed re-run: the cached report carries the defect under its
/// cached title; the current run rewords it. The merged finding keeps
/// the cached wording and the current location/evidence.
#[test]
fn deduplicator_carries_over_matching_cached_finding_with_current_location() {
    // Cached report: same defect at line 1 with cached wording.
    let cached_finding = reviewer::Finding {
        title: "Old defect".to_owned(),
        severity: reviewer::Severity::Medium,
        confidence: reviewer::Confidence::Low,
        file: "src/example.c".to_owned(),
        line: 1,
        category: reviewer::FindingCategory::ExposedByPatch,
        rationale: "cached rationale".to_owned(),
        reproducer: Some("cached reproducer".to_owned()),
        problem: "cached problem".to_owned(),
        impact: "cached impact".to_owned(),
        evidence: "committed version".to_owned(),
        recommendation: Some("cached recommendation".to_owned()),
        sources: vec!["correctness".to_owned()],
        patch: None,
        comment_verdict: None,
        comment_url: None,
    };
    let mut cached = reviewer::Report::empty_with_scope(1, 1, 2, std::path::Path::new("."));
    cached.findings = vec![cached_finding];
    cached.verdict = reviewer::ReviewVerdict::RequestChanges;

    let synth = synth_body(
        r#"[{"title":"Reworded defect title","severity":"high","confidence":"high","file":"src/example.c","line":2,"category":"caused-by-patch","rationale":"current rationale","problem":"current problem","impact":"current impact","evidence":"return left - right;","recommendation":"current recommendation"}]"#,
        "Re-run found the same defect.",
    );
    let (clients, logs) = clients_for_with_dedup(
        &[(
            "correctness",
            vec![ok(&finding_json(
                "correctness",
                "return left - right;",
                2,
                "caused-by-patch",
            ))],
        )],
        vec![ok(&synth)],
        vec![ok(r#"{"groups":[{"items":["cf1","pf1"]}]}"#)],
    );
    let mut req = request();
    req.previous = Some(cached);
    let outcome = run_review_with_clients(&req, clients, None).expect("review runs");

    assert_eq!(outcome.report.findings.len(), 1);
    let merged = &outcome.report.findings[0];
    assert_eq!(merged.title, "Old defect", "cached wording wins");
    assert_eq!(merged.problem, "cached problem");
    assert_eq!(merged.impact, "cached impact");
    assert_eq!(merged.rationale, "cached rationale");
    assert_eq!(
        merged.recommendation.as_deref(),
        Some("cached recommendation")
    );
    assert_eq!(merged.reproducer.as_deref(), Some("cached reproducer"));
    assert_eq!(merged.file, "src/example.c");
    assert_eq!(merged.line, 2, "current location wins");
    assert_eq!(
        merged.evidence, "return left - right;",
        "current evidence wins"
    );
    assert_eq!(merged.severity, reviewer::Severity::High, "max severity");
    assert_eq!(
        merged.confidence,
        reviewer::Confidence::High,
        "max confidence"
    );
    assert!(merged.sources.contains(&"correctness".to_owned()));
    assert!(!merged.sources.contains(&"security".to_owned()));
    assert_eq!(
        merged.category,
        reviewer::FindingCategory::CausedByPatch,
        "current category wins"
    );
    assert!(merged.patch.is_some(), "patch re-attached to current line");
    assert_eq!(
        outcome.report.verdict,
        reviewer::ReviewVerdict::RequestChanges
    );

    // The deduplicator saw the cached finding as a previous item.
    let dedup_log = logs.get("deduplicator").unwrap();
    let content = dedup_log.request(0)["messages"][1]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(content.contains("\"pf1\""));
    assert!(content.contains("Old defect"));
}

/// A cached-only finding (the defect was fixed) never appears in the
/// merged report.
#[test]
fn deduplicator_drops_previous_only_findings() {
    let cached_finding = reviewer::Finding {
        title: "Old defect".to_owned(),
        severity: reviewer::Severity::High,
        confidence: reviewer::Confidence::High,
        file: "src/example.c".to_owned(),
        line: 2,
        category: reviewer::FindingCategory::CausedByPatch,
        rationale: "why".to_owned(),
        reproducer: None,
        problem: "cached problem".to_owned(),
        impact: "cached impact".to_owned(),
        evidence: "return left - right;".to_owned(),
        recommendation: None,
        sources: vec!["correctness".to_owned()],
        patch: None,
        comment_verdict: None,
        comment_url: None,
    };
    let mut cached = reviewer::Report::empty_with_scope(1, 1, 2, std::path::Path::new("."));
    cached.findings = vec![cached_finding];

    let (clients, _logs) = clients_for_with_dedup(
        &[("correctness", vec![ok(&empty_json())])],
        vec![synth_empty()],
        // No groups: the cached finding is unreferenced and dropped.
        vec![dedup_passthrough()],
    );
    let mut req = request();
    req.previous = Some(cached);
    let outcome = run_review_with_clients(&req, clients, None).expect("review runs");
    assert!(outcome.report.findings.is_empty());
    assert_eq!(
        outcome.report.verdict,
        reviewer::ReviewVerdict::ApproveMerge
    );
}

/// Same inputs as the carry-over test; the merged report contains the
/// cached title, so the comparison modal's (file, title) key matches.
#[test]
fn deduplicator_rewording_does_not_create_added_and_removed_entries() {
    let cached_finding = reviewer::Finding {
        title: "Old defect".to_owned(),
        severity: reviewer::Severity::High,
        confidence: reviewer::Confidence::High,
        file: "src/example.c".to_owned(),
        line: 1,
        category: reviewer::FindingCategory::CausedByPatch,
        rationale: "cached rationale".to_owned(),
        reproducer: None,
        problem: "cached problem".to_owned(),
        impact: "cached impact".to_owned(),
        evidence: "committed version".to_owned(),
        recommendation: None,
        sources: vec!["correctness".to_owned()],
        patch: None,
        comment_verdict: None,
        comment_url: None,
    };
    let mut cached = reviewer::Report::empty_with_scope(1, 1, 2, std::path::Path::new("."));
    cached.findings = vec![cached_finding];

    let synth = synth_body(
        r#"[{"title":"Reworded defect title","severity":"high","confidence":"high","file":"src/example.c","line":2,"category":"caused-by-patch","rationale":"current rationale","problem":"current problem","impact":"current impact","evidence":"return left - right;","recommendation":"current recommendation"}]"#,
        "Re-run found the same defect.",
    );
    let (clients, _logs) = clients_for_with_dedup(
        &[(
            "correctness",
            vec![ok(&finding_json(
                "correctness",
                "return left - right;",
                2,
                "caused-by-patch",
            ))],
        )],
        vec![ok(&synth)],
        vec![ok(r#"{"groups":[{"items":["cf1","pf1"]}]}"#)],
    );
    let mut req = request();
    req.previous = Some(cached);
    let outcome = run_review_with_clients(&req, clients, None).expect("review runs");
    assert_eq!(outcome.report.findings.len(), 1);
    // The merged entry keeps the cached title: the comparison modal
    // keys on (file, title) and reports "no differences".
    assert_eq!(outcome.report.findings[0].title, "Old defect");
    assert_eq!(outcome.report.findings[0].file, "src/example.c");
}

/// The deduplicator failing after its repair round never fails the
/// review: the synthesizer output ships unchanged and the gap is
/// recorded under *Checks Not Performed*.
#[test]
fn deduplicator_failure_falls_back_to_synthesizer_output() {
    // Two current findings (distinct titles so pre_merge does not
    // collapse them) with the deduplicator failing after its repair
    // round: the synthesizer output ships unchanged.
    let synth_two_findings = synth_body(
        r#"[{"title":"Off by one in loop bound","severity":"medium","confidence":"high","file":"src/example.c","line":2,"category":"caused-by-patch","rationale":"The loop bound is wrong.","problem":"The loop bound is off by one.","impact":"The loop reads one element too few.","evidence":"int add(int left, int right) {","recommendation":"Fix the bound."},{"title":"Subtraction replaces addition","severity":"high","confidence":"medium","file":"src/example.c","line":3,"category":"caused-by-patch","rationale":"The operator contradicts the contract.","problem":"The changed line computes a difference where a sum is required.","impact":"All callers computing sums return wrong results.","evidence":"return left - right;","recommendation":"Restore the addition operator."}]"#,
        "Two defects.",
    );
    let (clients, _logs) = clients_for_with_dedup(
        &[
            (
                "correctness",
                vec![ok(
                    r#"{"agent":"correctness","findings":[{"title":"Off by one in loop bound","severity":"medium","confidence":"high","file":"src/example.c","line":2,"category":"caused-by-patch","rationale":"The loop bound is wrong.","problem":"The loop bound is off by one.","impact":"The loop reads one element too few.","evidence":"int add(int left, int right) {","recommendation":"Fix the bound."}]}"#,
                )],
            ),
            (
                "security",
                vec![ok(
                    r#"{"agent":"security","findings":[{"title":"Subtraction replaces addition","severity":"high","confidence":"medium","file":"src/example.c","line":3,"category":"caused-by-patch","rationale":"The operator contradicts the contract.","problem":"The changed line computes a difference where a sum is required.","impact":"All callers computing sums return wrong results.","evidence":"return left - right;","recommendation":"Restore the addition operator."}]}"#,
                )],
            ),
        ],
        vec![ok(&synth_two_findings)],
        // max_retries = 1: one retry, then failure.
        vec![Step::Status(500), Step::Status(500)],
    );
    let outcome = run_review_with_clients(&request(), clients, None).expect("review runs");

    assert_eq!(
        outcome.report.findings.len(),
        2,
        "fallback ships synthesizer output"
    );
    assert!(
        outcome
            .report
            .checks_not_performed
            .iter()
            .any(|check| { check.contains("Deduplication pass did not complete") })
    );
    assert!(
        outcome
            .manifest
            .agents
            .iter()
            .all(|agent| agent.id != "deduplicator"),
        "no manifest entry for the failed deduplicator"
    );
}

/// An invalid first dedup reply triggers the repair round; the
/// repaired output is used.
#[test]
fn deduplicator_invalid_reply_triggers_repair_round_trip() {
    let synth_two_findings = synth_body(
        r#"[{"title":"Off by one in loop bound","severity":"medium","confidence":"high","file":"src/example.c","line":2,"category":"caused-by-patch","rationale":"The loop bound is wrong.","problem":"The loop bound is off by one.","impact":"The loop reads one element too few.","evidence":"int add(int left, int right) {","recommendation":"Fix the bound."},{"title":"Off by one in loop bound","severity":"medium","confidence":"high","file":"src/example.c","line":3,"category":"caused-by-patch","rationale":"The operator contradicts the contract.","problem":"The changed line computes a difference where a sum is required.","impact":"All callers computing sums return wrong results.","evidence":"return left - right;","recommendation":"Restore the addition operator."}]"#,
        "Two reports of one defect.",
    );
    let (clients, logs) = clients_for_with_dedup(
        &[
            (
                "correctness",
                vec![ok(
                    r#"{"agent":"correctness","findings":[{"title":"Subtraction replaces addition","severity":"high","confidence":"high","file":"src/example.c","line":2,"category":"caused-by-patch","rationale":"The changed operator contradicts the function's addition contract.","problem":"The changed line computes a difference where a sum is required.","impact":"All callers computing sums return wrong results.","evidence":"return left - right;","recommendation":"Restore the addition operator."}]}"#,
                )],
            ),
            (
                "security",
                vec![ok(
                    r#"{"agent":"security","findings":[{"title":"Off by one in loop bound","severity":"medium","confidence":"high","file":"src/example.c","line":3,"category":"caused-by-patch","rationale":"The changed operator contradicts the function's addition contract.","problem":"The changed line computes a difference where a sum is required.","impact":"All callers computing sums return wrong results.","evidence":"int add(int left, int right) {","recommendation":"Restore the addition operator."}]}"#,
                )],
            ),
        ],
        vec![ok(&synth_two_findings)],
        vec![
            Step::Ok(chat_body("not json at all")),
            Step::Ok(chat_body(r#"{"groups":[{"items":["cf1","cf2"]}]}"#)),
        ],
    );
    let outcome = run_review_with_clients(&request(), clients, None).expect("review runs");
    assert_eq!(outcome.report.findings.len(), 1);
    let dedup = outcome
        .manifest
        .agents
        .iter()
        .find(|agent| agent.id == "deduplicator")
        .expect("deduplicator stats recorded");
    assert!(dedup.repaired, "repair round was used");
    assert_eq!(dedup.rounds, 2);
    assert_eq!(logs.get("deduplicator").unwrap().request_count(), 2);
}

/// A reply referencing an unknown id is rejected; after the repair is
/// also invalid, the review falls back to the synthesizer output.
#[test]
fn deduplicator_invents_group_referencing_unknown_id_is_rejected() {
    let synth_two_findings = synth_body(
        r#"[{"title":"Subtraction replaces addition","severity":"high","confidence":"high","file":"src/example.c","line":2,"category":"caused-by-patch","rationale":"The operator contradicts the contract.","problem":"The changed line computes a difference where a sum is required.","impact":"All callers computing sums return wrong results.","evidence":"return left - right;","recommendation":"Restore the addition operator."},{"title":"Second defect","severity":"low","confidence":"low","file":"src/example.c","line":3,"category":"caused-by-patch","rationale":"Another problem.","problem":"Another problem entirely.","impact":"Another impact.","evidence":"int add(int left, int right) {","recommendation":"Fix it."}]"#,
        "Two defects.",
    );
    let (clients, _logs) = clients_for_with_dedup(
        &[
            (
                "correctness",
                vec![ok(
                    r#"{"agent":"correctness","findings":[{"title":"Subtraction replaces addition","severity":"high","confidence":"high","file":"src/example.c","line":2,"category":"caused-by-patch","rationale":"The changed operator contradicts the function's addition contract.","problem":"The changed line computes a difference where a sum is required.","impact":"All callers computing sums return wrong results.","evidence":"return left - right;","recommendation":"Restore the addition operator."}]}"#,
                )],
            ),
            (
                "security",
                vec![ok(
                    r#"{"agent":"security","findings":[{"title":"Off by one in loop bound","severity":"medium","confidence":"high","file":"src/example.c","line":2,"category":"caused-by-patch","rationale":"The loop bound is wrong.","problem":"The loop bound is off by one.","impact":"The loop reads one element too few.","evidence":"int add(int left, int right) {","recommendation":"Fix the bound."}]}"#,
                )],
            ),
        ],
        vec![ok(&synth_two_findings)],
        vec![
            ok(r#"{"groups":[{"items":["cf1","cf99"]}]}"#),
            ok("totally not json"),
        ],
    );
    let outcome = run_review_with_clients(&request(), clients, None).expect("review runs");
    assert_eq!(
        outcome.report.findings.len(),
        2,
        "fallback ships synthesizer output"
    );
    assert!(
        outcome
            .report
            .checks_not_performed
            .iter()
            .any(|check| { check.contains("Deduplication pass did not complete") })
    );
}

/// Two clearly different defects at the same line stay separate.
#[test]
fn deduplicator_same_line_different_defects_stay_separate() {
    // Two specialists (distinct evidence) so the synthesizer may
    // return two findings; both are line 2, different defects.
    let synth_two_findings = synth_body(
        r#"[{"title":"Subtraction replaces addition","severity":"high","confidence":"high","file":"src/example.c","line":2,"category":"caused-by-patch","rationale":"The operator is wrong.","problem":"The changed line computes a difference where a sum is required.","impact":"All callers computing sums return wrong results.","evidence":"return left - right;","recommendation":"Restore the addition operator."},{"title":"Integer overflow in multiply","severity":"medium","confidence":"medium","file":"src/example.c","line":2,"category":"caused-by-patch","rationale":"The multiplication can overflow.","problem":"The multiplication overflows for large inputs.","impact":"Large inputs wrap around silently.","evidence":"int add(int left, int right) {","recommendation":"Use checked arithmetic."}]"#,
        "Two defects at the same line.",
    );
    let (clients, _logs) = clients_for_with_dedup(
        &[
            (
                "correctness",
                vec![ok(
                    r#"{"agent":"correctness","findings":[{"title":"Subtraction replaces addition","severity":"high","confidence":"high","file":"src/example.c","line":2,"category":"caused-by-patch","rationale":"The changed operator contradicts the contract.","problem":"The changed line computes a difference where a sum is required.","impact":"All callers computing sums return wrong results.","evidence":"return left - right;","recommendation":"Restore the addition operator."}]}"#,
                )],
            ),
            (
                "security",
                vec![ok(
                    r#"{"agent":"security","findings":[{"title":"Integer overflow in multiply","severity":"medium","confidence":"medium","file":"src/example.c","line":2,"category":"caused-by-patch","rationale":"The multiplication can overflow.","problem":"The multiplication overflows for large inputs.","impact":"Large inputs wrap around silently.","evidence":"int add(int left, int right) {","recommendation":"Use checked arithmetic."}]}"#,
                )],
            ),
        ],
        vec![ok(&synth_two_findings)],
        vec![dedup_passthrough()],
    );
    let outcome = run_review_with_clients(&request(), clients, None).expect("review runs");
    assert_eq!(outcome.report.findings.len(), 2);
}

/// Questions are deduplicated with the same rules: a current question
/// matching a reworded cached question keeps the cached wording.
#[test]
fn deduplicator_runs_and_merges_questions() {
    // The specialist reports a high-confidence question (category
    // "question"), which the pipeline demotes to a question.
    let specialist_reply = r#"{"agent":"correctness","findings":[{"title":"Why subtraction here?","severity":"low","confidence":"high","file":"src/example.c","line":2,"category":"question","rationale":"The change may be intentional.","problem":"Was subtraction intended?","impact":"If unintended, the function is wrong.","evidence":"return left - right;","recommendation":"Confirm the operator."}]}"#;
    let cached_question = reviewer::Question {
        title: "Cached question title".to_owned(),
        file: Some("src/example.c".to_owned()),
        line: Some(1),
        confidence: reviewer::Confidence::Medium,
        rationale: Some("cached rationale".to_owned()),
        problem: "cached problem".to_owned(),
        comment_verdict: None,
        comment_url: None,
    };
    let mut cached = reviewer::Report::empty_with_scope(1, 1, 2, std::path::Path::new("."));
    cached.questions = vec![cached_question];

    let (clients, _logs) = clients_for_with_dedup(
        &[("correctness", vec![ok(specialist_reply)])],
        vec![synth_empty()],
        vec![ok(r#"{"groups":[{"items":["cq1","pq1"]}]}"#)],
    );
    let mut req = request();
    req.previous = Some(cached);
    let outcome = run_review_with_clients(&req, clients, None).expect("review runs");

    assert_eq!(outcome.report.questions.len(), 1);
    let merged = &outcome.report.questions[0];
    assert_eq!(merged.title, "Cached question title");
    assert_eq!(merged.problem, "cached problem");
    assert_eq!(merged.rationale.as_deref(), Some("cached rationale"));
    assert_eq!(merged.line, Some(2), "current location wins");
    assert_eq!(
        merged.confidence,
        reviewer::Confidence::High,
        "max confidence"
    );
}

/// A cached-only question is dropped from the merged report.
#[test]
fn deduplicator_drops_previous_only_question() {
    let cached_question = reviewer::Question {
        title: "Cached question".to_owned(),
        file: Some("src/example.c".to_owned()),
        line: Some(2),
        confidence: reviewer::Confidence::High,
        rationale: None,
        problem: "cached problem".to_owned(),
        comment_verdict: None,
        comment_url: None,
    };
    let mut cached = reviewer::Report::empty_with_scope(1, 1, 2, std::path::Path::new("."));
    cached.questions = vec![cached_question];

    let (clients, _logs) = clients_for_with_dedup(
        &[("correctness", vec![ok(&empty_json())])],
        vec![synth_empty()],
        vec![dedup_passthrough()],
    );
    let mut req = request();
    req.previous = Some(cached);
    let outcome = run_review_with_clients(&req, clients, None).expect("review runs");
    assert!(outcome.report.questions.is_empty());
    assert_eq!(
        outcome.report.verdict,
        reviewer::ReviewVerdict::ApproveMerge
    );
}

/// A single current finding and no cached report: the deduplicator
/// makes no LLM call at all.
#[test]
fn deduplicator_skips_llm_call_when_nothing_to_do() {
    let (clients, logs) = clients_for_with_dedup(
        &[(
            "correctness",
            vec![ok(&finding_json(
                "correctness",
                "return left - right;",
                2,
                "caused-by-patch",
            ))],
        )],
        vec![synth_ok()],
        // Zero scripted steps: any request would fail the test.
        vec![],
    );
    let outcome = run_review_with_clients(&request(), clients, None).expect("review runs");
    assert_eq!(outcome.report.findings.len(), 1);
    assert_eq!(logs.get("deduplicator").unwrap().request_count(), 0);
}

// ---------------------------------------------------------------------------
// comment-evaluation: verdicts over the PR's existing review comments.
// ---------------------------------------------------------------------------

/// [`pr_snapshot`] plus two review comments on `src/example.c`.
fn pr_snapshot_with_comments() -> reviewer::PrSnapshot {
    reviewer::PrSnapshot {
        review_threads: vec![
            reviewer::PrReviewComment {
                id: 101,
                path: "src/example.c".to_owned(),
                line: Some(1),
                side: "right".to_owned(),
                body: "This computes a difference, not a sum.".to_owned(),
                author: "reviewer".to_owned(),
                created_at: "2026-10-27".to_owned(),
                in_reply_to: None,
                url: "https://github.com/owner/repo/pull/42#discussion_r101".to_owned(),
            },
            reviewer::PrReviewComment {
                id: 102,
                path: "src/example.c".to_owned(),
                line: Some(2),
                side: "right".to_owned(),
                body: "Rename this.".to_owned(),
                author: "author".to_owned(),
                created_at: "2026-10-27".to_owned(),
                in_reply_to: None,
                url: "https://github.com/owner/repo/pull/42#discussion_r102".to_owned(),
            },
        ],
        ..pr_snapshot()
    }
}

/// One comment-evaluation item, per the prompt's reply schema.
fn comment_item(
    id: u64,
    verdict: &str,
    category: &str,
    confidence: &str,
    rationale: &str,
    line: u32,
) -> String {
    format!(
        r#"{{"title":"Comment {id}","severity":"high","confidence":"{confidence}","file":"src/example.c","line":{line},"category":"{category}","verdict":"{verdict}","comment_id":{id},"rationale":"{rationale}","reproducer":null,"problem":"The reviewer flagged line {line}.","impact":"Callers receive the wrong value.","evidence":"return left - right;","recommendation":"Restore the addition operator."}}"#
    )
}

fn comment_reply(items: &[String]) -> Step {
    ok(&format!(
        r#"{{"agent":"comment-evaluation","findings":[{}]}}"#,
        items.join(",")
    ))
}

/// A PR-mode request whose snapshot carries the two review comments.
fn request_with_comments() -> ReviewRequest {
    ReviewRequest {
        pr: Some(pr_snapshot_with_comments()),
        mode: ReviewMode::PullRequest {
            base: "basesha".to_owned(),
            head: "headsha".to_owned(),
        },
        ..request()
    }
}

#[test]
fn comment_agent_emits_accept_reject_undecided() {
    let (clients, logs) = clients_for(
        &[
            (
                "comment-evaluation",
                vec![comment_reply(&[
                    comment_item(101, "accept", "caused-by-patch", "high", "", 1),
                    comment_item(
                        102,
                        "reject",
                        "question",
                        "high",
                        "The rename is cosmetic and already applied in this patch.",
                        2,
                    ),
                ])],
            ),
            ("correctness", vec![ok(&empty_json())]),
        ],
        vec![ok(&synth_body(
            r#"[{"title":"Comment 101","severity":"high","confidence":"high","file":"src/example.c","line":1,"category":"caused-by-patch","rationale":"The operator contradicts the addition contract.","problem":"The changed line computes a difference where a sum is required.","impact":"All callers computing sums return wrong results.","evidence":"return left - right;","recommendation":"Restore the addition operator."}]"#,
            "One accepted review comment.",
        ))],
    );
    let outcome =
        run_review_with_clients(&request_with_comments(), clients, None).expect("review runs");
    let report = &outcome.report;

    assert_eq!(report.findings.len(), 1);
    let finding = &report.findings[0];
    assert!(finding.title.starts_with("[comment] "), "{}", finding.title);
    assert_eq!(
        finding.comment_verdict,
        Some(reviewer::CommentVerdict::Accept)
    );
    assert_eq!(
        finding.comment_url.as_deref(),
        Some("https://github.com/owner/repo/pull/42#discussion_r101")
    );
    assert_eq!(finding.sources, vec!["comment-evaluation".to_owned()]);

    assert_eq!(report.questions.len(), 1);
    let question = &report.questions[0];
    assert!(
        question.title.starts_with("[comment] "),
        "{}",
        question.title
    );
    assert_eq!(
        question.comment_verdict,
        Some(reviewer::CommentVerdict::Reject)
    );
    assert_eq!(
        question.comment_url.as_deref(),
        Some("https://github.com/owner/repo/pull/42#discussion_r102")
    );
    assert!(
        question
            .rationale
            .as_deref()
            .is_some_and(|rationale| !rationale.trim().is_empty())
    );
    assert_eq!(report.verdict, ReviewVerdict::RequestChanges);

    // The comments section is scoped to the comment-evaluation agent.
    let comment_log = logs.get("comment-evaluation").unwrap();
    assert_eq!(comment_log.request_count(), 1);
    let content = comment_log.request(0)["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "user")
        .unwrap()["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(content.contains("--- BEGIN REVIEW COMMENTS ---"));
    assert!(content.contains("[comment id=101]"));
    assert!(content.contains("link: https://github.com/owner/repo/pull/42#discussion_r101"));

    let correctness = logs.get("correctness").unwrap().request(0)["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "user")
        .unwrap()["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(!correctness.contains("BEGIN REVIEW COMMENTS"));
}

#[test]
fn undecided_verdict_requires_rationale() {
    let (clients, logs) = clients_for(
        &[
            (
                "comment-evaluation",
                vec![
                    comment_reply(&[
                        comment_item(101, "undecided", "question", "high", "", 1),
                        comment_item(
                            102,
                            "reject",
                            "question",
                            "high",
                            "The name is unchanged and already clear.",
                            2,
                        ),
                    ]),
                    comment_reply(&[
                        comment_item(
                            101,
                            "undecided",
                            "question",
                            "high",
                            "The diff does not show the callers, so the sum cannot be confirmed.",
                            1,
                        ),
                        comment_item(
                            102,
                            "reject",
                            "question",
                            "high",
                            "The name is unchanged and already clear.",
                            2,
                        ),
                    ]),
                ],
            ),
            ("correctness", vec![ok(&empty_json())]),
        ],
        vec![synth_empty()],
    );
    let outcome =
        run_review_with_clients(&request_with_comments(), clients, None).expect("review runs");

    let comment_log = logs.get("comment-evaluation").unwrap();
    assert_eq!(comment_log.request_count(), 2);
    let repair = comment_log.request(1)["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "user")
        .unwrap()["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(repair.contains("rationale is mandatory for verdict undecided"));

    let undecided = outcome
        .report
        .questions
        .iter()
        .find(|question| question.comment_verdict == Some(reviewer::CommentVerdict::Undecided))
        .expect("undecided question present");
    assert!(undecided.title.starts_with("[comment] "));
    assert_eq!(
        undecided.comment_url.as_deref(),
        Some("https://github.com/owner/repo/pull/42#discussion_r101")
    );
}

#[test]
fn unknown_comment_id_is_rejected_without_repair_success() {
    let reply = comment_reply(&[
        comment_item(
            999,
            "reject",
            "question",
            "high",
            "The comment does not apply to this patch.",
            1,
        ),
        comment_item(
            102,
            "reject",
            "question",
            "high",
            "The name is unchanged and already clear.",
            2,
        ),
    ]);
    let (clients, _logs) = clients_for(
        &[("comment-evaluation", vec![reply.clone(), reply])],
        vec![synth_empty()],
    );
    let error = run_review_with_clients(&request_with_comments(), clients, None)
        .expect_err("unknown comment id fails the agent");
    assert!(
        format!("{error:#}").contains("unknown comment_id 999"),
        "got: {error:#}"
    );

    // Coverage: omitting a rendered comment fails the same way.
    let partial = comment_reply(&[comment_item(
        101,
        "accept",
        "caused-by-patch",
        "high",
        "",
        1,
    )]);
    let (clients, _logs) = clients_for(
        &[("comment-evaluation", vec![partial.clone(), partial])],
        vec![synth_empty()],
    );
    let error = run_review_with_clients(&request_with_comments(), clients, None)
        .expect_err("missing verdict fails the agent");
    assert!(
        format!("{error:#}").contains("no verdict for comment id 102"),
        "got: {error:#}"
    );
}

#[test]
fn comment_questions_bypass_question_gate() {
    let mut config = Config::default();
    config.limits.min_question_confidence = reviewer::Confidence::High;
    let request = ReviewRequest {
        config,
        ..request_with_comments()
    };
    let low_question = r#"{"agent":"correctness","findings":[{"title":"Why not sum?","severity":"low","confidence":"low","file":"src/example.c","line":2,"category":"question","rationale":"Uncertain.","problem":"Is the change intentional?","impact":"Unknown.","evidence":"return left - right;","recommendation":"None."}]}"#;
    let (clients, _logs) = clients_for(
        &[
            (
                "comment-evaluation",
                vec![comment_reply(&[
                    comment_item(101, "accept", "caused-by-patch", "high", "", 1),
                    comment_item(
                        102,
                        "reject",
                        "question",
                        "low",
                        "The rename is cosmetic and already applied in this patch.",
                        2,
                    ),
                ])],
            ),
            ("correctness", vec![ok(low_question)]),
        ],
        vec![synth_empty()],
    );
    let outcome = run_review_with_clients(&request, clients, None).expect("review runs");
    let report = &outcome.report;

    let comment_question = report
        .questions
        .iter()
        .find(|question| question.comment_url.is_some())
        .expect("rejected comment survives the gate");
    assert_eq!(
        comment_question.comment_verdict,
        Some(reviewer::CommentVerdict::Reject)
    );
    assert!(
        !report
            .questions
            .iter()
            .any(|question| question.comment_url.is_none()),
        "the low-confidence correctness question is gated out"
    );
    assert_eq!(outcome.stats.questions_dropped_gate, 1);
}

#[test]
fn comment_agent_skipped_without_pr_or_comments() {
    let steps = || {
        vec![
            ("comment-evaluation", vec![comment_reply(&[])]),
            ("correctness", vec![ok(&empty_json())]),
        ]
    };

    // (i) Local review: no PR at all.
    let (clients, logs) = clients_for(&[], vec![synth_empty()]);
    let mut clients = clients;
    let mut logs = logs;
    let (transport, log) = ScriptedTransport::new(vec![comment_reply(&[])]);
    clients.insert(
        "comment-evaluation".to_owned(),
        LlmClient::with_transport(llm_config(), Box::new(transport)),
    );
    logs.insert("comment-evaluation".to_owned(), log);
    let (transport, log) = ScriptedTransport::new(vec![ok(&empty_json())]);
    clients.insert(
        "correctness".to_owned(),
        LlmClient::with_transport(llm_config(), Box::new(transport)),
    );
    logs.insert("correctness".to_owned(), log);
    let outcome = run_review_with_clients(&request(), clients, None).expect("review runs");
    assert_eq!(logs.get("comment-evaluation").unwrap().request_count(), 0);
    assert!(
        !outcome
            .report
            .checks_not_performed
            .iter()
            .any(|check| check.contains("comment-evaluation")),
        "{:?}",
        outcome.report.checks_not_performed
    );

    // (ii) PR review with zero comments.
    let (clients, logs) = clients_for(&steps(), vec![synth_empty()]);
    let mut review_request = request();
    review_request.pr = Some(pr_snapshot());
    review_request.mode = ReviewMode::PullRequest {
        base: "basesha".to_owned(),
        head: "headsha".to_owned(),
    };
    let outcome = run_review_with_clients(&review_request, clients, None).expect("review runs");
    assert_eq!(logs.get("comment-evaluation").unwrap().request_count(), 0);
    assert!(
        !outcome
            .report
            .checks_not_performed
            .iter()
            .any(|check| check.contains("comment-evaluation")),
        "{:?}",
        outcome.report.checks_not_performed
    );
}

#[test]
fn comment_items_survive_re_review_dedup() {
    let mut previous = reviewer::Report::empty_with_scope(1, 1, 2, std::path::Path::new("/repo"));
    previous.questions = vec![reviewer::Question {
        title: "[comment] Comment 102".to_owned(),
        file: Some("src/example.c".to_owned()),
        line: Some(2),
        confidence: reviewer::Confidence::High,
        rationale: Some("Cached rationale.".to_owned()),
        problem: "The reviewer flagged line 2.".to_owned(),
        comment_verdict: Some(reviewer::CommentVerdict::Reject),
        comment_url: Some("https://github.com/owner/repo/pull/42#discussion_r102".to_owned()),
    }];
    let request = ReviewRequest {
        previous: Some(previous),
        ..request_with_comments()
    };
    let (clients, _logs) = clients_for_with_dedup(
        &[
            (
                "comment-evaluation",
                vec![comment_reply(&[
                    comment_item(
                        101,
                        "accept",
                        "exposed-by-patch",
                        "high",
                        "The comment correctly identifies the wrong operator.",
                        1,
                    ),
                    comment_item(
                        102,
                        "reject",
                        "question",
                        "high",
                        "The rename is cosmetic and already applied in this patch.",
                        2,
                    ),
                ])],
            ),
            ("correctness", vec![ok(&empty_json())]),
        ],
        vec![synth_empty()],
        vec![ok(r#"{"groups":[{"items":["cq1","pq1"]}]}"#)],
    );
    let outcome = run_review_with_clients(&request, clients, None).expect("review runs");
    let merged = outcome
        .report
        .questions
        .iter()
        .find(|question| question.title.contains("Comment 102"))
        .expect("merged comment question present");
    assert_eq!(
        merged.comment_verdict,
        Some(reviewer::CommentVerdict::Reject)
    );
    assert_eq!(
        merged.comment_url.as_deref(),
        Some("https://github.com/owner/repo/pull/42#discussion_r102")
    );
}

/// A verdict item with only the fields a terse model emits: no
/// `problem`, `impact`, or `evidence`. Regression: this used to fail
/// the whole review as "missing field `problem`" after both rounds.
fn terse_comment_item(id: u64, verdict: &str, category: &str) -> String {
    format!(
        r#"{{"title":"Comment {id}","severity":"high","confidence":"high","file":"src/example.c","line":1,"category":"{category}","verdict":"{verdict}","comment_id":{id},"rationale":"The comment correctly identifies the wrong operator."}}"#
    )
}

#[test]
fn terse_comment_items_are_completed_from_the_comment() {
    let reply = ok(&format!(
        r#"{{"agent":"comment-evaluation","findings":[{},{}]}}"#,
        terse_comment_item(101, "accept", "caused-by-patch"),
        terse_comment_item(102, "reject", "question"),
    ));
    let (clients, logs) = clients_for(
        &[
            ("comment-evaluation", vec![reply]),
            ("correctness", vec![ok(&empty_json())]),
        ],
        vec![synth_empty()],
    );
    let outcome =
        run_review_with_clients(&request_with_comments(), clients, None).expect("review runs");
    assert_eq!(logs.get("comment-evaluation").unwrap().request_count(), 1);
    assert!(
        outcome.report.findings.is_empty(),
        "a terse accept quotes the comment, which cannot verify its evidence"
    );

    // The accepted comment ships as an unverified question that keeps
    // its verdict and permalink, with the missing text filled in.
    let accepted = outcome
        .report
        .questions
        .iter()
        .find(|question| question.comment_verdict == Some(reviewer::CommentVerdict::Accept))
        .expect("unverified accepted comment present");
    assert!(accepted.title.starts_with("[comment] "));
    assert!(
        accepted
            .problem
            .contains("This computes a difference, not a sum.")
    );
    assert_eq!(
        accepted.comment_url.as_deref(),
        Some("https://github.com/owner/repo/pull/42#discussion_r101")
    );

    let rejected = outcome
        .report
        .questions
        .iter()
        .find(|question| question.comment_verdict == Some(reviewer::CommentVerdict::Reject))
        .expect("rejected comment question present");
    assert!(
        rejected.problem.contains("Rename this."),
        "{}",
        rejected.problem
    );
    assert_eq!(
        rejected.comment_url.as_deref(),
        Some("https://github.com/owner/repo/pull/42#discussion_r102")
    );
}

#[test]
fn reply_missing_required_fields_is_repairable_not_fatal() {
    // A reply whose item omits `problem` must reach validation (and the
    // repair round), not fail deserialization.
    let broken = ok(
        r#"{"agent":"comment-evaluation","findings":[{"title":"t","severity":"high","confidence":"high","file":"src/example.c","line":1,"category":"caused-by-patch","verdict":"accept","comment_id":101,"rationale":"r","impact":"i","evidence":"return left - right;"}]}"#,
    );
    let fixed = comment_reply(&[
        comment_item(101, "accept", "caused-by-patch", "high", "", 1),
        comment_item(
            102,
            "reject",
            "question",
            "high",
            "The rename is cosmetic and already applied in this patch.",
            2,
        ),
    ]);
    let (clients, logs) = clients_for(
        &[
            ("comment-evaluation", vec![broken, fixed]),
            ("correctness", vec![ok(&empty_json())]),
        ],
        vec![synth_empty()],
    );
    let outcome =
        run_review_with_clients(&request_with_comments(), clients, None).expect("review runs");
    assert_eq!(logs.get("comment-evaluation").unwrap().request_count(), 2);
    assert_eq!(outcome.report.questions.len(), 1);

    // A comment item that omits `problem`/`impact` is completed from the
    // comment, so one round suffices — no repair, no failure.
    let terse = ok(&format!(
        r#"{{"agent":"comment-evaluation","findings":[{},{}]}}"#,
        r#"{"title":"Comment 101","severity":"high","confidence":"high","file":"src/example.c","line":1,"category":"caused-by-patch","verdict":"accept","comment_id":101,"rationale":"The operator is wrong.","evidence":"return left - right;"}"#,
        r#"{"title":"Comment 102","severity":"high","confidence":"high","file":"src/example.c","line":2,"category":"question","verdict":"reject","comment_id":102,"rationale":"The rename is already applied."}"#,
    ));
    let (clients, logs) = clients_for(
        &[
            ("comment-evaluation", vec![terse]),
            ("correctness", vec![ok(&empty_json())]),
        ],
        vec![synth_empty()],
    );
    let outcome = run_review_with_clients(&request_with_comments(), clients, None)
        .expect("a terse but complete verdict reply is accepted");
    assert_eq!(logs.get("comment-evaluation").unwrap().request_count(), 1);
    assert!(
        !outcome
            .report
            .checks_not_performed
            .iter()
            .any(|check| check.contains("comment-evaluation")),
        "{:?}",
        outcome.report.checks_not_performed
    );
}

#[test]
fn null_fields_in_comment_reply_do_not_kill_the_review() {
    // The shape from the field report: an `accept` with explicit nulls
    // in the optional text fields. This used to fail deserialization and
    // abort the whole review.
    let reply = ok(
        r#"{"agent":"comment-evaluation","findings":[{"title":"Comment 101","severity":"high","confidence":"high","file":"src/example.c","line":1,"category":"caused-by-patch","verdict":"accept","comment_id":101,"rationale":null,"problem":null,"impact":null,"evidence":null,"recommendation":null,"reproducer":null},{"title":"Comment 102","severity":"high","confidence":"high","file":"src/example.c","line":2,"category":"question","verdict":"reject","comment_id":102,"rationale":"The rename is cosmetic and already applied in this patch.","problem":null,"impact":null,"evidence":null,"recommendation":null,"reproducer":null}]}"#,
    );
    let (clients, logs) = clients_for(
        &[
            ("comment-evaluation", vec![reply]),
            ("correctness", vec![ok(&empty_json())]),
        ],
        vec![synth_empty()],
    );
    let outcome = run_review_with_clients(&request_with_comments(), clients, None)
        .expect("null text fields must not fail the agent");
    assert_eq!(logs.get("comment-evaluation").unwrap().request_count(), 1);

    // Both comments get a verdict item; the accepted one is unverified
    // (its evidence was null and filled from the comment), so it ships
    // as a question keeping its verdict and link.
    let all: Vec<_> = outcome
        .report
        .findings
        .iter()
        .map(|finding| (finding.comment_verdict, finding.comment_url.clone()))
        .chain(
            outcome
                .report
                .questions
                .iter()
                .map(|question| (question.comment_verdict, question.comment_url.clone())),
        )
        .collect();
    assert!(all.contains(&(
        Some(reviewer::CommentVerdict::Accept),
        Some("https://github.com/owner/repo/pull/42#discussion_r101".to_owned())
    )));
    assert!(all.contains(&(
        Some(reviewer::CommentVerdict::Reject),
        Some("https://github.com/owner/repo/pull/42#discussion_r102".to_owned())
    )));
}

#[test]
fn addressed_verdict_ships_as_question_not_reject() {
    // A comment the patch already fixed gets `addressed`, never
    // `reject`: the comment was right and the code now reflects it.
    let (clients, _logs) = clients_for(
        &[
            (
                "comment-evaluation",
                vec![comment_reply(&[
                    comment_item(
                        101,
                        "addressed",
                        "question",
                        "high",
                        "The diff replaces the difference with a sum, so the comment is resolved.",
                        1,
                    ),
                    comment_item(
                        102,
                        "reject",
                        "question",
                        "high",
                        "The rename is cosmetic and already applied in this patch.",
                        2,
                    ),
                ])],
            ),
            ("correctness", vec![ok(&empty_json())]),
        ],
        vec![synth_empty()],
    );
    let outcome =
        run_review_with_clients(&request_with_comments(), clients, None).expect("review runs");
    assert!(outcome.report.findings.is_empty());

    let addressed = outcome
        .report
        .questions
        .iter()
        .find(|question| question.comment_verdict == Some(reviewer::CommentVerdict::Addressed))
        .expect("addressed comment present");
    assert_eq!(
        addressed.comment_url.as_deref(),
        Some("https://github.com/owner/repo/pull/42#discussion_r101")
    );
    assert_eq!(
        addressed.confidence,
        reviewer::Confidence::High,
        "addressed is not a low-confidence rejection"
    );
    assert!(addressed.title.starts_with("[comment] "));

    // The two verdicts are distinct items, not merged by dedup.
    assert!(
        outcome
            .report
            .questions
            .iter()
            .any(|question| { question.comment_verdict == Some(reviewer::CommentVerdict::Reject) })
    );

    let markdown = outcome.report.render_markdown();
    assert!(markdown.contains("  - Verdict: addressed"), "{markdown}");
    assert!(markdown.contains("  - Verdict: reject"), "{markdown}");
}

#[test]
fn addressed_verdict_requires_a_rationale_naming_the_fix() {
    let bare = comment_reply(&[
        comment_item(101, "addressed", "question", "high", "", 1),
        comment_item(
            102,
            "reject",
            "question",
            "high",
            "The rename is cosmetic and already applied in this patch.",
            2,
        ),
    ]);
    let fixed = comment_reply(&[
        comment_item(
            101,
            "addressed",
            "question",
            "high",
            "The diff replaces the difference with a sum, so the comment is resolved.",
            1,
        ),
        comment_item(
            102,
            "reject",
            "question",
            "high",
            "The rename is cosmetic and already applied in this patch.",
            2,
        ),
    ]);
    let (clients, logs) = clients_for(
        &[
            ("comment-evaluation", vec![bare, fixed]),
            ("correctness", vec![ok(&empty_json())]),
        ],
        vec![synth_empty()],
    );
    let outcome =
        run_review_with_clients(&request_with_comments(), clients, None).expect("review runs");
    assert_eq!(logs.get("comment-evaluation").unwrap().request_count(), 2);
    let repair = logs.get("comment-evaluation").unwrap().request(1)["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "user")
        .unwrap()["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        repair.contains("rationale is mandatory for verdict addressed"),
        "{repair}"
    );
    assert!(
        repair.contains("state where in this patch the comment was addressed"),
        "{repair}"
    );
    assert!(
        outcome.report.questions.iter().any(|question| {
            question.comment_verdict == Some(reviewer::CommentVerdict::Addressed)
        })
    );
}
