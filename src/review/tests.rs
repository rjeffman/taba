use super::*;
use crate::{App, LaunchOptions, PrFile, provider};
use crossterm::event::KeyCode;
use reviewer::Confidence;
use reviewer::llm::{LlmClient, LlmConfig, LlmError, Transport};

/// Serializes tests that mutate process-global state (the working
/// directory and the cache-home override).
static GLOBAL_STATE: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct TempRepo {
    path: std::path::PathBuf,
}

impl TempRepo {
    fn new() -> Self {
        static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!("cr-tui-review-{}-{id}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &std::path::Path {
        &self.path
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Monotonic per-process counter for unique test-repo commit messages.
static TEST_REPO_NONCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn test_repo_nonce() -> u64 {
    TEST_REPO_NONCE.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
}

fn test_repo() -> (TempRepo, Repository) {
    let temp = TempRepo::new();
    let repo = Repository::init(temp.path()).unwrap();
    let signature = git2::Signature::now("t", "t@t").unwrap();
    let mut index = repo.index().unwrap();
    std::fs::write(temp.path().join("tracked.txt"), "before\n").unwrap();
    index.add_path(std::path::Path::new("tracked.txt")).unwrap();
    index.write().unwrap();
    let tree_id = index.write_tree().unwrap();
    let tree = repo.find_tree(tree_id).unwrap();
    // A distinct commit message makes the commit SHA — the review-cache
    // key — unique: repos created within the same second would
    // otherwise share it, letting one test's cached review leak into
    // another test's app through the process-global cache-home override.
    repo.commit(
        Some("HEAD"),
        &signature,
        &signature,
        &format!("init-{}", test_repo_nonce()),
        &tree,
        &[],
    )
    .unwrap();
    drop(tree);

    std::fs::write(temp.path().join("tracked.txt"), "committed version\n").unwrap();
    let mut index = repo.index().unwrap();
    index.add_path(std::path::Path::new("tracked.txt")).unwrap();
    index.write().unwrap();
    (temp, repo)
}

fn test_pr_file(filename: &str, patch: &str) -> PrFile {
    PrFile {
        filename: filename.to_owned(),
        previous_filename: None,
        status: "modified".to_owned(),
        additions: 1,
        deletions: 1,
        patch: Some(patch.to_owned()),
    }
}

/// Scripted two-step transport: first the specialist reply, then the
/// synthesizer reply.
struct TwoStepTransport {
    step: std::sync::atomic::AtomicUsize,
    specialist: String,
    synthesizer: String,
}

impl Transport for TwoStepTransport {
    fn send(&self, _url: &str, _body: &str) -> Result<String, LlmError> {
        let step = self.step.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let content = if step == 0 {
            &self.specialist
        } else {
            &self.synthesizer
        };
        Ok(serde_json::json!({
            "model": "test-model",
            "choices": [{"index": 0, "message": {"content": content}, "finish_reason": "stop"}]
        })
        .to_string())
    }
}

fn scripted_clients() -> std::collections::BTreeMap<String, LlmClient> {
    let specialist = r#"{"agent":"correctness","findings":[{"title":"Tracked rewrite","severity":"high","confidence":"high","file":"tracked.txt","line":1,"category":"caused-by-patch","rationale":"the committed version differs from the staged one","problem":"p","impact":"i","evidence":"committed version","recommendation":"r"}]}"#;
    let synthesizer = r#"{"summary":"One defect.","findings":[{"title":"Tracked rewrite","severity":"high","confidence":"high","file":"tracked.txt","line":1,"category":"caused-by-patch","rationale":"the committed version differs from the staged one","problem":"p","impact":"i","evidence":"committed version","recommendation":"r"}]}"#;
    let mut clients = std::collections::BTreeMap::new();
    let config = LlmConfig::new("http://scripted.test/v1", "test-model");
    clients.insert(
        "correctness".to_owned(),
        LlmClient::with_transport(
            config.clone(),
            Box::new(TwoStepTransport {
                step: std::sync::atomic::AtomicUsize::new(0),
                specialist: specialist.to_owned(),
                synthesizer: synthesizer.to_owned(),
            }),
        ),
    );
    clients.insert(
        "synthesizer".to_owned(),
        LlmClient::with_transport(
            config.clone(),
            Box::new(TwoStepTransport {
                step: std::sync::atomic::AtomicUsize::new(0),
                specialist: specialist.to_owned(),
                synthesizer: synthesizer.to_owned(),
            }),
        ),
    );
    // Deduplicator: always "no duplicates", so the engine pass is a
    // pass-through over the synthesizer output.
    clients.insert(
        "deduplicator".to_owned(),
        LlmClient::with_transport(
            config,
            Box::new(TwoStepTransport {
                step: std::sync::atomic::AtomicUsize::new(0),
                specialist: r#"{"groups":[]}"#.to_owned(),
                synthesizer: r#"{"groups":[]}"#.to_owned(),
            }),
        ),
    );
    clients
}

fn finding_signature(outcome: &reviewer::ReviewOutcome) -> Vec<(String, u32, String)> {
    outcome
        .report
        .findings
        .iter()
        .map(|f| (f.title.clone(), f.line, f.severity.to_string()))
        .collect()
}

#[test]
fn progress_modal_shows_preparation_phase() {
    let (_temp, repo) = test_repo();
    let mut app = App::new(&repo, None, &LaunchOptions::default()).unwrap();
    let (sender, receiver) = std::sync::mpsc::channel();
    app.review
        .begin("WORKING TREE".to_owned(), Vec::new(), None, receiver);

    // While the planner researches the repository, the modal shows
    // it as a running phase; once it finishes, its outcome shows
    // like the context line.
    sender.send(ReviewEvent::PreparationStarted).unwrap();
    app.poll_review();
    let running = app.review.progress_message();
    assert!(
        running.contains("● preparation     researching repository context"),
        "{running}"
    );

    sender
        .send(ReviewEvent::PreparationFinished { ok: true })
        .unwrap();
    app.poll_review();
    let done = app.review.progress_message();
    assert!(done.contains("✓ preparation     done"), "{done}");

    // A failed preparation is visible too: the review continues.
    let (sender, receiver) = std::sync::mpsc::channel();
    app.review
        .begin("WORKING TREE".to_owned(), Vec::new(), None, receiver);
    sender.send(ReviewEvent::PreparationStarted).unwrap();
    sender
        .send(ReviewEvent::PreparationFinished { ok: false })
        .unwrap();
    app.poll_review();
    let failed = app.review.progress_message();
    assert!(
        failed.contains("✗ preparation     failed; continuing without it"),
        "{failed}"
    );
}

#[test]
fn progress_modal_shows_agent_stats_without_scrolling() {
    let (_temp, repo) = test_repo();
    let mut app = App::new(&repo, None, &LaunchOptions::default()).unwrap();
    let (sender, receiver) = std::sync::mpsc::channel();
    app.review.begin(
        "WORKING TREE".to_owned(),
        vec!["correctness".to_owned(), "security".to_owned()],
        None,
        receiver,
    );
    app.modal = Some(Modal {
        title: format!("{} · WORKING TREE", PROGRESS_MODAL_PREFIX),
        message: app.review.progress_message(),
        scroll: 0,
        close_button: true,
        no_scroll: true,
        labels: Vec::new(),
        buttons: Vec::new(),
        button_selection: 0,
    });
    sender
        .send(ReviewEvent::Started { files: 2, hunks: 3 })
        .unwrap();
    sender
        .send(ReviewEvent::AgentStarted {
            agent: "correctness".to_owned(),
        })
        .unwrap();
    sender
        .send(ReviewEvent::AgentStreaming {
            agent: "correctness".to_owned(),
            content_chars: 120,
            reasoning_chars: 40,
        })
        .unwrap();
    app.poll_review();

    // Streaming progress replaces "waiting for model" while deltas
    // are arriving.
    assert!(
        app.modal
            .as_ref()
            .unwrap()
            .message
            .contains("thinking… 40 tok")
    );
    assert!(
        !app.modal
            .as_ref()
            .unwrap()
            .message
            .contains("waiting for model")
    );

    sender
        .send(ReviewEvent::AgentRetrying {
            agent: "correctness".to_owned(),
            attempt: 1,
            error: "provider returned HTTP 504".to_owned(),
        })
        .unwrap();
    app.poll_review();

    // Retry progress is visible on the running line and in the
    // status line (which is all the user sees after hiding the
    // modal with Esc), then cleared once a round succeeds.
    assert!(
        app.modal
            .as_ref()
            .unwrap()
            .message
            .contains("retrying after attempt 1: provider returned HTTP 504")
    );
    assert!(
        app.modal
            .as_ref()
            .unwrap()
            .message
            .contains("waiting for model")
    );
    assert!(
        app.review
            .status_line()
            .unwrap()
            .contains("retrying: correctness retry 1 (provider returned HTTP 504)")
    );

    sender
        .send(ReviewEvent::AgentUsage {
            agent: "correctness".to_owned(),
            prompt_tokens: Some(500),
            completion_tokens: Some(100),
        })
        .unwrap();
    app.poll_review();

    // Live usage shows on the running line before the agent finishes,
    // and the phase flips from waiting on the model to checking
    // its output.
    let message = app.modal.as_ref().unwrap().message.clone();
    assert!(!message.contains("thinking…"));
    assert!(message.contains("running…"));
    assert!(message.contains("checking output…"));
    assert!(!message.contains("waiting for model"));
    assert!(!message.contains("retrying after attempt"));
    assert!(!app.review.status_line().unwrap().contains("retrying:"));
    assert!(message.contains("500+100 tok"));
    assert!(message.contains("tokens so far: 600 (500 prompt · 100 completion)"));

    sender
        .send(ReviewEvent::AgentFinished {
            agent: "correctness".to_owned(),
            findings: 2,
            questions: 1,
            prompt_tokens: Some(1_000),
            completion_tokens: Some(200),
            latency_ms: Some(12_340),
            attempts: 2,
        })
        .unwrap();
    sender.send(ReviewEvent::ContextStarted).unwrap();
    sender
        .send(ReviewEvent::ContextFinished {
            expanded_files: 4,
            truncated_files: 1,
        })
        .unwrap();
    app.poll_review();

    let modal = app.modal.as_ref().unwrap();
    assert!(modal.no_scroll);
    assert!(modal.message.contains("2 file(s) · 3 changed hunk(s)"));
    assert!(modal.message.contains("correctness"));
    assert!(modal.message.contains("2 finding(s) · 1 question(s)"));
    assert!(modal.message.contains("1000+200 tok"));
    assert!(modal.message.contains("12.34s · 2 tries"));
    assert!(
        modal
            .message
            .contains("tokens so far: 1200 (1000 prompt · 200 completion)")
    );
    assert!(modal.message.contains("4 file(s) expanded · 1 truncated"));
    // Disabled agents are neither queued nor listed; enabled ones are.
    assert!(!modal.message.contains("tests"));
    assert!(!modal.message.contains("api-compat"));
    assert!(!modal.message.contains("performance"));
    assert!(!modal.message.contains("maintainability"));
    assert!(modal.message.contains("security"));

    // Scroll keys and paging are inert while `no_scroll` is set.
    app.handle_key(crate::KeyCode::Down, &repo).unwrap();
    app.handle_key(crate::KeyCode::PageDown, &repo).unwrap();
    assert_eq!(app.modal.as_ref().unwrap().scroll, 0);

    // A failure replaces the progress modal with full diagnostics.
    sender
        .send(ReviewEvent::Failed {
            error: "boom".to_owned(),
        })
        .unwrap();
    app.poll_review();
    assert!(app.failure_modal_open());
    assert!(app.modal.as_ref().unwrap().message.contains("boom"));
}

#[test]
fn ctrl_r_on_worktree_matches_standalone_review() {
    let (temp, repo) = test_repo();

    // The review scope is the whole working tree (staged + unstaged),
    // not the selected entry.
    let diff = worktree_unified_diff(&repo).unwrap();
    // The TUI-built diff parses and describes the staged change.
    let files = reviewer::parse_unified_diff(&diff).unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, "tracked.txt");
    assert_eq!(files[0].changed_line_count(), 2);

    // Same pipeline, same scripts: TUI-built diff vs hand-written
    // equivalent diff file content must produce identical findings.
    let request = |diff_text: String| ReviewRequest {
        diff_text,
        repository: temp.path().to_path_buf(),
        config: reviewer::Config::default(),
        agents: None,
        mode: reviewer::ReviewMode::Local,
        extra_prompt: String::new(),
        pr: None,
        previous: None,
    };
    let tui_outcome =
        reviewer::run_review_with_clients(&request(diff.clone()), scripted_clients(), None)
            .unwrap();

    let equivalent =
        "--- a/tracked.txt\n+++ b/tracked.txt\n@@ -1 +1 @@\n-before\n+committed version\n";
    let file_outcome = reviewer::run_review_with_clients(
        &request(equivalent.to_owned()),
        scripted_clients(),
        None,
    )
    .unwrap();

    assert_eq!(
        finding_signature(&tui_outcome),
        finding_signature(&file_outcome)
    );
    assert_eq!(tui_outcome.report.findings.len(), 1);
    assert_eq!(tui_outcome.report.findings[0].file, "tracked.txt");
}

#[test]
fn review_scope_and_status_flow() {
    let _config_guard = crate::tests::isolate_reviewer_config();
    let _global = GLOBAL_STATE.lock().unwrap();
    let (_temp, repo) = test_repo();
    let mut app = App::new(&repo, None, &LaunchOptions::default()).unwrap();
    app.move_selection(1, &repo).unwrap(); // STAGED has the change

    // Run from the temporary repository so `reviewer.toml` discovery
    // cannot pick up a configuration file from the working tree.
    let original_dir = std::env::current_dir().unwrap();
    std::env::set_current_dir(repo.workdir().unwrap()).unwrap();

    // Unconfigured provider: the review fails with a diagnostic modal,
    // and the TUI stays fully usable.
    app.start_review(&repo);
    std::env::set_current_dir(original_dir).unwrap();
    assert!(!app.review.is_running());
    app.poll_review();
    assert!(
        matches!(&app.review.status, ReviewStatus::Failed(error) if error.contains("base URL"))
    );
    assert!(
        app.review
            .status_line()
            .unwrap()
            .starts_with("review failed:")
    );
    assert!(app.failure_modal_open());
    assert!(
        app.modal
            .as_ref()
            .unwrap()
            .message
            .contains("Provider endpoint")
    );
    assert!(app.modal.as_ref().unwrap().message.contains("base URL"));

    // Cancel path: begin a fake running review, then cancel.
    let (sender, receiver) = std::sync::mpsc::channel();
    app.review
        .begin("STAGED".to_owned(), Vec::new(), None, receiver);
    assert!(app.review.is_running());
    app.toggle_review(&repo); // running -> cancel
    assert!(matches!(app.review.status, ReviewStatus::Cancelled));
    drop(sender);
}

#[test]
fn failure_diagnostics_redact_endpoint_secrets_and_can_be_saved() {
    let (_temp, repo) = test_repo();
    let mut app = App::new(&repo, None, &LaunchOptions::default()).unwrap();
    let config = ReviewerConfig {
        base_url: Some("https://user:secret@example.test/v1".to_owned()),
        api_key_env: Some("ENMAAS_TOKEN".to_owned()),
        default_model: Some("gateway/model".to_owned()),
        specialist_model: Some("gateway/model".to_owned()),
        ..ReviewerConfig::default()
    };
    let llm_config = reviewer::LlmConfig::new(config.base_url.as_deref().unwrap(), "gateway/model");
    let context = app.diagnostic_context(
        &repo,
        Some("PULL REQUEST"),
        3,
        4,
        Some(&config),
        Some((&llm_config, true)),
    );
    app.review.diagnostic_context = Some(context);
    app.record_review_failure("agent security failed: provider returned HTTP 401".to_owned());

    let report = app.review.diagnostic_report.as_ref().unwrap().clone();
    assert!(report.contains("https://example.test/v1/chat/completions"));
    assert!(report.contains("ENMAAS_TOKEN"));
    assert!(report.contains("gateway/model"));
    assert!(report.contains("HTTP 401"));
    assert!(!report.contains("secret"));
    assert!(
        !sanitized_endpoint("https://user:secret@example.test/v1/chat/completions?token=hidden")
            .contains("hidden")
    );

    app.save_review_diagnostics(&repo).unwrap();
    let path = repo.workdir().unwrap().join(DIAGNOSTICS_FILE_NAME);
    let saved = std::fs::read_to_string(path).unwrap();
    assert_eq!(saved, report);
    assert!(app.modal.as_ref().unwrap().message.contains("Saved to:"));
}

#[test]
fn findings_modal_and_markers_render() {
    let (_temp, repo) = test_repo();
    let mut app = App::new(&repo, None, &LaunchOptions::default()).unwrap();
    app.move_selection(1, &repo).unwrap(); // STAGED: rows exist for markers

    // Inject a finished review with one finding on the current file.
    app.review.status = ReviewStatus::Finished;
    app.review.scope = "STAGED".to_owned();
    app.review.verdict = Some(reviewer::ReviewVerdict::RequestChanges);
    app.review.summary = "One defect.".to_owned();
    app.review.usage = vec![reviewer::ModelUsage {
        model: "test-model".to_owned(),
        agents: vec!["correctness".to_owned(), "synthesizer".to_owned()],
        rounds: 2,
        attempts: 2,
        prompt_tokens: 20,
        completion_tokens: 10,
        total_ms: 5_000,
        tokens_per_second: Some(2.0),
        cost_usd: Some(0.00004),
    }];
    let patch = "@@ -1,2 +1,2 @@\n context\n-old line\n+new line\n".to_owned();
    app.review.findings = vec![Finding {
        title: "Tracked rewrite".to_owned(),
        severity: Severity::High,
        confidence: reviewer::Confidence::High,
        file: "tracked.txt".to_owned(),
        line: 1,
        category: reviewer::FindingCategory::CausedByPatch,
        rationale: "reasoning".to_owned(),
        reproducer: None,
        problem: "p".to_owned(),
        impact: "i".to_owned(),
        evidence: "committed version".to_owned(),
        recommendation: Some("r".to_owned()),
        sources: vec!["correctness".to_owned()],
        patch: Some(patch),
        comment_verdict: None,
        comment_url: None,
    }];
    app.review.findings_selection = 0;

    app.open_findings_modal();
    assert!(app.review_modal_open());
    let message = app.review.modal_message();
    // The verdict renders only as the colored badge line preceded
    // by "Result:"; the message itself starts at the summary.
    assert!(message.starts_with("One defect."));
    let label = app.review.verdict_label().unwrap();
    assert_eq!(label.name, "Request Changes");
    assert_eq!(label.background, Color::Red);
    assert_eq!(app.modal.as_ref().unwrap().labels.len(), 1);
    assert!(!message.contains("REQUEST CHANGES"));
    assert!(!message.contains("patch:"));
    assert!(message.contains("Usage\n"));
    assert!(message.contains("test-model: 2 round(s) · 20 in / 10 out tok · 5.0s real time"));
    assert!(message.contains("2.0 tok/s"));
    assert!(message.contains("$0.0000"));
    assert!(message.contains("total cost: $0.0000"));

    // Enter opens the detail view for the selected entry.
    app.open_review_detail();
    let detail = app.review.detail_message();
    assert!(detail.contains("[high] Tracked rewrite"));
    assert!(detail.contains("Patch\n"));
    assert!(detail.contains("@@ -1,2 +1,2 @@"));
    assert!(detail.contains("-old line"));
    assert!(detail.contains("+new line"));
    assert_eq!(app.modal.as_ref().unwrap().message, detail);

    // Esc returns to the list; a second Esc closes the modal.
    assert!(app.close_review_detail());
    assert!(!app.review.detail_open);
    assert_eq!(
        app.modal.as_ref().unwrap().message,
        app.review.modal_message()
    );
    app.open_findings_modal();

    let backend = ratatui::backend::TestBackend::new(140, 40);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| crate::draw(frame, &mut app)).unwrap();
    let buffer = terminal.backend().buffer().clone();
    let text: String = buffer.content().iter().map(|c| c.symbol()).collect();
    assert!(text.contains("Review findings"));
    // "Result:" precedes the colored verdict badge on the same line.
    assert!(text.contains("Result:"));
    assert!(text.contains("Request Changes"));
    assert!(text.contains("[high] Tracked rewrite"));

    // Modal frames: light blue background, bright white non-bold
    // text. The pinned key-hint row is white on dark gray.
    let modal_cells: Vec<&ratatui::buffer::Cell> = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .filter(|cell| cell.bg == ratatui::style::Color::LightBlue)
        .collect();
    assert!(!modal_cells.is_empty());
    assert!(
        modal_cells
            .iter()
            .all(|cell| cell.fg == ratatui::style::Color::White
                && !cell.modifier.contains(ratatui::style::Modifier::BOLD))
    );
    let hint_cell = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .find(|cell| cell.bg == ratatui::style::Color::DarkGray)
        .expect("pinned hint row uses a dark gray background");
    assert_eq!(hint_cell.fg, ratatui::style::Color::White);
    assert!(!hint_cell.modifier.contains(ratatui::style::Modifier::BOLD));
    let title_cell = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .find(|cell| cell.bg == ratatui::style::Color::LightBlue && cell.symbol() == "R");
    assert!(
        title_cell.is_some(),
        "modal title must render on the light blue frame"
    );

    // The detail view renders within the modal frame.
    app.open_review_detail();
    terminal.draw(|frame| crate::draw(frame, &mut app)).unwrap();
    let detail_text: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    // The modal shows only the first screenful (Rationale is the
    // last visible section); the status line carries the fixed
    // help/quit suffix.
    assert!(detail_text.contains("Rationale"), "detail: {detail_text}");
    assert!(detail_text.contains("h help"), "detail: {detail_text}");
    assert!(detail_text.contains("q/Esc quit"), "detail: {detail_text}");
    app.close_review_detail();

    // Marker: the finding's line shows a severity marker in the code pane.
    app.modal = None;
    terminal.draw(|frame| crate::draw(frame, &mut app)).unwrap();
    let marker_text: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(
        marker_text.contains("⚠"),
        "severity marker must render in the code pane"
    );
    assert!(
        app.review
            .finding_severity("tracked.txt", Some(1))
            .is_some()
    );
    assert!(
        app.review
            .finding_severity("tracked.txt", Some(9))
            .is_none()
    );
    assert_eq!(severity_color(Severity::High), Color::Red);
}

#[test]
fn jump_to_finding_selects_file_and_line() {
    let (_temp, repo) = test_repo();
    let mut app = App::new(&repo, None, &LaunchOptions::default()).unwrap();
    app.move_selection(1, &repo).unwrap(); // STAGED: files and rows exist
    app.review.status = ReviewStatus::Finished;
    app.review.findings = vec![Finding {
        title: "T".to_owned(),
        severity: Severity::Low,
        confidence: reviewer::Confidence::High,
        file: "tracked.txt".to_owned(),
        line: 1,
        category: reviewer::FindingCategory::CausedByPatch,
        rationale: "reasoning".to_owned(),
        reproducer: None,
        problem: "p".to_owned(),
        impact: "i".to_owned(),
        evidence: "committed version".to_owned(),
        recommendation: Some("r".to_owned()),
        sources: vec!["correctness".to_owned()],
        patch: None,
        comment_verdict: None,
        comment_url: None,
    }];
    app.review.findings_selection = 0;
    app.open_findings_modal();
    app.jump_to_review_finding(&repo).unwrap();
    assert!(app.modal.is_none());
    assert_eq!(app.active_pane, Pane::Code);
    assert_eq!(
        app.diff_rows
            .get(app.selected_code_row)
            .and_then(|row| row.modified_number),
        Some(1)
    );
}

#[test]
fn findings_modal_selection_scrolls_to_stay_visible() {
    let (_temp, repo) = test_repo();
    let mut app = App::new(&repo, None, &LaunchOptions::default()).unwrap();
    let findings: Vec<Finding> = (0..30)
        .map(|n| Finding {
            title: format!("finding {n}"),
            severity: reviewer::Severity::High,
            confidence: reviewer::Confidence::High,
            file: format!("src/file{n}.rs"),
            line: n + 1,
            category: reviewer::FindingCategory::CausedByPatch,
            rationale: "r".to_owned(),
            reproducer: None,
            problem: "p".to_owned(),
            impact: "i".to_owned(),
            evidence: "e".to_owned(),
            recommendation: Some("rec".to_owned()),
            sources: vec!["correctness".to_owned()],
            patch: None,
            comment_verdict: None,
            comment_url: None,
        })
        .collect();
    app.review.status = ReviewStatus::Finished;
    app.review.findings = findings;
    app.review.summary = "summary text".to_owned();
    app.open_findings_modal();

    // Draw once so the selection scrolling knows the modal's
    // message-area geometry (the same size the event loop sees).
    let backend = ratatui::backend::TestBackend::new(80, crate::MIN_TERMINAL_HEIGHT);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| crate::draw(frame, &mut app)).unwrap();
    assert!(app.modal_viewport.0 > 0 && app.modal_viewport.1 > 0);

    // Walking down and back up, every selected entry's marker
    // stays on screen; the window does not move while the
    // selection is inside it.
    let marker_visible =
        |app: &mut App, terminal: &mut ratatui::Terminal<ratatui::backend::TestBackend>| {
            terminal.draw(|frame| crate::draw(frame, app)).unwrap();
            let text: String = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|cell| cell.symbol().to_owned())
                .collect();
            text.contains(&format!("> {}", app.review.findings_selection + 1))
        };
    for step in 0..40 {
        app.move_review_selection(1);
        assert!(
            marker_visible(&mut app, &mut terminal),
            "selection {} invisible walking down (step {step})",
            app.review.findings_selection
        );
    }
    let scroll_mid = app.modal.as_ref().unwrap().scroll;
    assert!(scroll_mid > 0, "long list must have scrolled");
    for step in 0..40 {
        app.move_review_selection(-1);
        assert!(
            marker_visible(&mut app, &mut terminal),
            "selection {} invisible walking up (step {step})",
            app.review.findings_selection
        );
    }
    assert_eq!(app.modal.as_ref().unwrap().scroll, 0);

    // A short list: the first entry fits without scrolling; the
    // second entry's wrapped detail may extend past the window,
    // in which case the list scrolls just enough to show the
    // whole entry.
    app.review.findings.truncate(2);
    app.review.findings_selection = 0;
    app.open_findings_modal();
    terminal.draw(|frame| crate::draw(frame, &mut app)).unwrap();
    assert_eq!(app.modal.as_ref().unwrap().scroll, 0);
    for _ in 0..4 {
        app.move_review_selection(1);
        assert!(marker_visible(&mut app, &mut terminal));
    }
    assert!(marker_visible(&mut app, &mut terminal));
}

#[test]
fn findings_modal_selection_scrolls_with_verdict_badge_and_usage() {
    // The verdict badge line and usage block shift every entry
    // down; the geometry must count them (it used to measure the
    // message without the badge, leaving the first out-of-view
    // selection invisible until the next step).
    let (_temp, repo) = test_repo();
    let mut app = App::new(&repo, None, &LaunchOptions::default()).unwrap();
    let findings: Vec<Finding> = (0..30)
        .map(|n| Finding {
            title: format!("finding {n}"),
            severity: reviewer::Severity::High,
            confidence: reviewer::Confidence::High,
            file: format!("src/file{n}.rs"),
            line: n + 1,
            category: reviewer::FindingCategory::CausedByPatch,
            rationale: "r".to_owned(),
            reproducer: None,
            problem: "p".to_owned(),
            impact: "i".to_owned(),
            evidence: "e".to_owned(),
            recommendation: Some("rec".to_owned()),
            sources: vec!["correctness".to_owned()],
            patch: None,
            comment_verdict: None,
            comment_url: None,
        })
        .collect();
    app.review.status = ReviewStatus::Finished;
    app.review.findings = findings;
    app.review.summary = "summary text".to_owned();
    app.review.verdict = Some(reviewer::ReviewVerdict::RequestChanges);
    app.review.usage = vec![reviewer::ModelUsage {
        model: "m".to_owned(),
        rounds: 1,
        prompt_tokens: 1,
        completion_tokens: 1,
        total_ms: 100,
        tokens_per_second: None,
        cost_usd: None,
        agents: vec![],
        attempts: 1,
    }];
    app.open_findings_modal();

    let backend = ratatui::backend::TestBackend::new(80, crate::MIN_TERMINAL_HEIGHT);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| crate::draw(frame, &mut app)).unwrap();

    // Walk down through every entry and back up, driving the same
    // key path the event loop uses.
    let marker_visible =
        |app: &mut App, terminal: &mut ratatui::Terminal<ratatui::backend::TestBackend>| {
            terminal.draw(|frame| crate::draw(frame, app)).unwrap();
            let text: String = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|cell| cell.symbol().to_owned())
                .collect();
            text.contains(&format!("> {}", app.review.findings_selection + 1))
        };
    for _ in 0..35 {
        app.handle_key(crate::KeyCode::Down, &repo).unwrap();
        assert!(
            marker_visible(&mut app, &mut terminal),
            "selection {} invisible walking down with badge",
            app.review.findings_selection
        );
    }
    for _ in 0..35 {
        app.handle_key(crate::KeyCode::Up, &repo).unwrap();
        assert!(
            marker_visible(&mut app, &mut terminal),
            "selection {} invisible walking up with badge",
            app.review.findings_selection
        );
    }
    // With the badge and usage block the first entry sits below
    // the first screenful, so the walk ends with the first
    // entry's marker pinned to the last visible row (scroll 7),
    // not at the top.
    assert!(marker_visible(&mut app, &mut terminal));
    assert_eq!(app.modal.as_ref().unwrap().scroll, 7);
}

#[test]
fn findings_modal_shows_whole_multi_line_entries() {
    // Entries whose title and detail lines wrap occupy several
    // rows; walking the list must keep each entry's whole block
    // visible, not just its marker line.
    let (_temp, repo) = test_repo();
    let mut app = App::new(&repo, None, &LaunchOptions::default()).unwrap();
    let findings: Vec<Finding> = (0..20)
        .map(|n| Finding {
            title: format!(
                "finding {n} with a fairly long title that also wraps around the pane width"
            ),
            severity: reviewer::Severity::High,
            confidence: reviewer::Confidence::High,
            file: format!(
                "some/deeply/nested/directory/structure/with/a/long/path/file{n}_with_long_name.rs"
            ),
            line: n + 1,
            category: reviewer::FindingCategory::CausedByPatch,
            rationale: "r".to_owned(),
            reproducer: None,
            problem: "p".to_owned(),
            impact: "i".to_owned(),
            evidence: "e".to_owned(),
            recommendation: Some("rec".to_owned()),
            sources: vec!["correctness".to_owned(), "security".to_owned()],
            patch: None,
            comment_verdict: None,
            comment_url: None,
        })
        .collect();
    app.review.status = ReviewStatus::Finished;
    app.review.findings = findings;
    app.review.summary = "summary".to_owned();
    app.open_findings_modal();

    let backend = ratatui::backend::TestBackend::new(80, crate::MIN_TERMINAL_HEIGHT);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| crate::draw(frame, &mut app)).unwrap();

    // The whole block: the marker line AND the entry's wrapped
    // detail (the distinctive file-name tail) stay on screen.
    let block_visible =
        |app: &mut App, terminal: &mut ratatui::Terminal<ratatui::backend::TestBackend>| {
            terminal.draw(|frame| crate::draw(frame, app)).unwrap();
            let text: String = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|cell| cell.symbol().to_owned())
                .collect();
            let selection = app.review.findings_selection;
            text.contains(&format!("> {}", selection + 1))
                && text.contains(&format!("file{selection}_with_long_name.rs"))
        };
    for step in 0..19 {
        app.handle_key(crate::KeyCode::Down, &repo).unwrap();
        assert!(
            block_visible(&mut app, &mut terminal),
            "entry {} cut off walking down (step {step})",
            app.review.findings_selection
        );
    }
    for step in 0..19 {
        app.handle_key(crate::KeyCode::Up, &repo).unwrap();
        assert!(
            block_visible(&mut app, &mut terminal),
            "entry {} cut off walking up (step {step})",
            app.review.findings_selection
        );
    }
}

#[test]
fn questions_are_selectable_and_jump_from_their_detail() {
    let (_temp, repo) = test_repo();
    let mut app = App::new(&repo, None, &LaunchOptions::default()).unwrap();
    app.move_selection(1, &repo).unwrap(); // STAGED: files and rows exist
    app.review.status = ReviewStatus::Finished;
    app.review.findings = vec![Finding {
        title: "F".to_owned(),
        severity: Severity::Low,
        confidence: reviewer::Confidence::High,
        file: "tracked.txt".to_owned(),
        line: 1,
        category: reviewer::FindingCategory::CausedByPatch,
        rationale: "reasoning".to_owned(),
        reproducer: None,
        problem: "p".to_owned(),
        impact: "i".to_owned(),
        evidence: "committed version".to_owned(),
        recommendation: Some("r".to_owned()),
        sources: vec!["correctness".to_owned()],
        patch: None,
        comment_verdict: None,
        comment_url: None,
    }];
    app.review.questions = vec![Question {
        title: "Why rewrite?".to_owned(),
        file: Some("tracked.txt".to_owned()),
        line: Some(1),
        confidence: Confidence::High,
        rationale: Some("reasoning".to_owned()),
        problem: "Is the rewrite intentional?".to_owned(),
        comment_verdict: None,
        comment_url: None,
    }];
    app.open_findings_modal();

    // The list interleaves findings and questions; Down moves from
    // the finding to the question.
    let list = app.review.modal_message();
    assert!(list.contains("> 1. [low] F\n"));
    assert!(list.contains("  2. [question] Why rewrite?"));
    app.move_review_selection(1);
    assert!(
        app.review
            .modal_message()
            .contains("> 2. [question] Why rewrite?")
    );
    assert!(
        app.review
            .modal_message()
            .contains("tracked.txt:1 · confidence high")
    );

    // The question's detail shows its text; Enter jumps to its line.
    app.open_review_detail();
    let detail = app.review.detail_message();
    assert!(detail.contains("[question] Why rewrite?"));
    assert!(detail.contains("Is the rewrite intentional?"));
    assert!(detail.contains("tracked.txt:1"));
    assert!(detail.contains("Confidence: high"));
    assert_eq!(app.modal.as_ref().unwrap().message, detail);

    // Detail view scrolling moves the modal scroll, not the selection.
    let scroll_before = app.modal.as_ref().unwrap().scroll;
    app.move_review_selection(1);
    app.move_review_selection(-1);
    assert_eq!(app.review.findings_selection, 1);
    assert_eq!(app.modal.as_ref().unwrap().scroll, scroll_before);

    app.jump_to_review_finding(&repo).unwrap();
    assert!(app.modal.is_none());
    assert_eq!(app.active_pane, Pane::Code);
    assert_eq!(
        app.diff_rows
            .get(app.selected_code_row)
            .and_then(|row| row.modified_number),
        Some(1)
    );

    // Drive the same flow through real key handling.
    let (_temp, repo) = test_repo();
    let mut app = App::new(&repo, None, &LaunchOptions::default()).unwrap();
    app.move_selection(1, &repo).unwrap(); // STAGED: files and rows exist
    app.review.status = ReviewStatus::Finished;
    app.review.findings = Vec::new();
    app.review.questions = vec![Question {
        title: "Why rewrite?".to_owned(),
        file: Some("tracked.txt".to_owned()),
        line: Some(1),
        confidence: Confidence::High,
        rationale: Some("reasoning".to_owned()),
        problem: "Is the rewrite intentional?".to_owned(),
        comment_verdict: None,
        comment_url: None,
    }];
    app.open_findings_modal();
    app.handle_key(crate::KeyCode::Down, &repo).unwrap(); // no-op: one entry
    app.handle_key(crate::KeyCode::Enter, &repo).unwrap();
    assert!(app.review.detail_open);
    let detail_scroll = app.modal.as_ref().unwrap().scroll;
    app.handle_key(crate::KeyCode::Down, &repo).unwrap();
    app.handle_key(crate::KeyCode::PageDown, &repo).unwrap();
    assert!(app.modal.as_ref().unwrap().scroll > detail_scroll);
    app.handle_key(crate::KeyCode::Esc, &repo).unwrap();
    assert!(!app.review.detail_open);
    assert_eq!(
        app.modal.as_ref().unwrap().message,
        app.review.modal_message()
    );
    app.handle_key(crate::KeyCode::Enter, &repo).unwrap();
    app.handle_key(crate::KeyCode::Enter, &repo).unwrap();
    assert!(app.modal.is_none());
    assert_eq!(app.active_pane, Pane::Code);
    assert_eq!(
        app.diff_rows
            .get(app.selected_code_row)
            .and_then(|row| row.modified_number),
        Some(1)
    );
}

#[test]
fn save_report_writes_next_to_repository() {
    let (temp, repo) = test_repo();
    let mut app = App::new(&repo, None, &LaunchOptions::default()).unwrap();
    app.review.status = ReviewStatus::Finished;
    app.review.report_markdown = "# Code Review\n".to_owned();
    app.review.report_json = r#"{"verdict":"request-changes","summary":"s","findings":[],"questions":[],"checks_not_performed":[],"metadata":{"agent":"reviewer","model":"none","config_source":null},"usage":[]}"#.to_owned();
    app.save_review_report(&repo).unwrap();
    // Working-tree reviews tag the file with the HEAD commit.
    let short_head = &repo
        .head()
        .unwrap()
        .peel_to_commit()
        .unwrap()
        .id()
        .to_string()[..7];
    let file_name = format!("code-review-report-{short_head}.md");
    let path = temp.path().canonicalize().unwrap().join(&file_name);
    assert!(path.is_file());
    assert_eq!(app.review.saved_to.as_deref(), Some(path.to_str().unwrap()));
    let saved = std::fs::read_to_string(&path).unwrap();
    assert!(saved.contains(reviewer::MACHINE_REPORT_MARKER));
    assert!(reviewer::extract_report(&saved).is_some());
}

#[test]
fn save_report_in_pr_mode_tags_pr_number_and_head() {
    let (temp, repo) = test_repo();
    let pr = PrData {
        owner: "o".to_owned(),
        repository: "r".to_owned(),
        number: 42,
        head_sha: "abcdefabcdefabcdefabcdefabcdefabcdefabcd".to_owned(),
        base_sha: "b".to_owned(),
        base_branch: None,
        title: "T".to_owned(),
        description: String::new(),
        author: "a".to_owned(),
        created_at: "2026-01-01".to_owned(),
        url: "https://github.com/o/r/pull/42".to_owned(),
        commits: Vec::new(),
        files: Vec::new(),
        labels: Vec::new(),
        comments: Default::default(),
        review_comments: Default::default(),
        review_comment_counts: Default::default(),
        client: reqwest::blocking::Client::new(),
        provider: provider::test_spec_github(),
        provider_token: None,
    };
    let mut app = App::new(&repo, Some(pr), &LaunchOptions::default()).unwrap();
    app.review.status = ReviewStatus::Finished;
    app.review.report_markdown = "# Code Review\n".to_owned();
    app.review.report_json = r#"{"verdict":"approve-merge","summary":"s","findings":[],"questions":[],"checks_not_performed":[],"metadata":{"agent":"reviewer","model":"none","config_source":null},"usage":[]}"#.to_owned();
    app.save_review_report(&repo).unwrap();
    let path = temp
        .path()
        .canonicalize()
        .unwrap()
        .join("code-review-report-pr42-abcdefa.md");
    assert!(path.is_file(), "{} missing", path.display());
    assert_eq!(app.review.saved_to.as_deref(), Some(path.to_str().unwrap()));
}

#[test]
fn pr_diff_headers_wrap_github_patches() {
    let client = reqwest::blocking::Client::new();
    let pr = PrData {
        owner: "o".to_owned(),
        repository: "r".to_owned(),
        number: 1,
        head_sha: "h".to_owned(),
        base_sha: "b".to_owned(),
        base_branch: None,
        title: "T".to_owned(),
        description: String::new(),
        author: "a".to_owned(),
        created_at: "2026-01-01".to_owned(),
        url: "https://github.com/o/r/pull/1".to_owned(),
        commits: Vec::new(),
        files: vec![test_pr_file("src/a.c", "@@ -1,1 +1,1 @@\n-a\n+b\n")],
        labels: Vec::new(),
        comments: Default::default(),
        review_comments: Default::default(),
        review_comment_counts: Default::default(),
        client,
        provider: provider::test_spec_github(),
        provider_token: None,
    };
    let diff = pr_unified_diff(&pr).unwrap();
    let files = reviewer::parse_unified_diff(&diff).unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, "src/a.c");
    assert_eq!(files[0].changed_line_count(), 2);
}

/// Upstream fixture with a two-commit history: `main` at commit A
/// (`file.txt = "base"`), `refs/pull/7/head` at commit B
/// (`file.txt = "head"`). Returned with (A, B) full SHAs.
fn upstream_pr_repo() -> (TempRepo, Repository, String, String) {
    let temp = TempRepo::new();
    let repo = Repository::init(temp.path()).unwrap();
    let signature = git2::Signature::now("t", "t@t").unwrap();
    let mut index = repo.index().unwrap();

    std::fs::write(temp.path().join("file.txt"), "base\n").unwrap();
    index.add_path(std::path::Path::new("file.txt")).unwrap();
    index.write().unwrap();
    let base_tree = index.write_tree().unwrap();
    let base_tree = repo.find_tree(base_tree).unwrap();
    let base = repo
        .commit(
            Some("HEAD"),
            &signature,
            &signature,
            "base",
            &base_tree,
            &[],
        )
        .unwrap();
    repo.reference("refs/heads/main", base, true, "test")
        .unwrap();
    drop(base_tree);

    std::fs::write(temp.path().join("file.txt"), "head\n").unwrap();
    index.add_path(std::path::Path::new("file.txt")).unwrap();
    index.write().unwrap();
    let head_tree = index.write_tree().unwrap();
    let head_tree = repo.find_tree(head_tree).unwrap();
    let parent = repo.find_commit(base).unwrap();
    let head = repo
        .commit(None, &signature, &signature, "head", &head_tree, &[&parent])
        .unwrap();
    drop(parent);
    repo.reference("refs/pull/7/head", head, true, "test")
        .unwrap();
    drop(head_tree);

    (temp, repo, base.to_string(), head.to_string())
}

/// Cache-home guard pointing the checkout root at a temp dir.
fn checkout_cache_home() -> PathBuf {
    let home = std::env::temp_dir().join(format!(
        "cr-tui-checkout-home-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&home).unwrap();
    home
}

#[test]
fn materialize_checkout_fetches_pr_head_and_base() {
    let _global = GLOBAL_STATE.lock().unwrap();
    let (temp, _repo, base, head) = upstream_pr_repo();
    let cache_home = checkout_cache_home();
    CACHE_HOME_OVERRIDE
        .lock()
        .unwrap()
        .replace(cache_home.clone());

    // An unrelated local repository as the clone source (kept
    // alive: its Drop removes the directory).
    let (_work_temp, work_repo) = test_repo();

    let spec = CheckoutSpec {
        fetch_url: temp.path().to_str().unwrap().to_owned(),
        number: 7,
        base_branch: Some("main".to_owned()),
        head_sha: head.clone(),
        provider: provider::test_spec_github(),
        provider_token: None,
    };
    let path = materialize_checkout(&spec, &work_repo, &cache_home).unwrap();

    assert_eq!(
        std::fs::read_to_string(path.join("file.txt")).unwrap(),
        "head\n"
    );
    assert_eq!(
        std::fs::read_to_string(path.join(".taba-checkout-sha")).unwrap(),
        head
    );
    let checkout = Repository::open(&path).unwrap();
    // Detached HEAD: the reference is not a branch.
    let head_ref = checkout.head().unwrap();
    assert!(!head_ref.is_branch());
    assert_eq!(head_ref.target().unwrap().to_string(), head);
    drop(head_ref);
    assert!(checkout.revparse_single(&base).is_ok());
    let _ = std::fs::remove_dir_all(&cache_home);
}

#[test]
fn materialize_checkout_reuses_and_resets_cached_tree() {
    let _global = GLOBAL_STATE.lock().unwrap();
    let (temp, repo, _base, head) = upstream_pr_repo();
    drop(repo);
    let cache_home = checkout_cache_home();
    CACHE_HOME_OVERRIDE
        .lock()
        .unwrap()
        .replace(cache_home.clone());

    let (_work_temp, work_repo) = test_repo();

    let spec = CheckoutSpec {
        fetch_url: temp.path().to_str().unwrap().to_owned(),
        number: 7,
        base_branch: None,
        head_sha: head.clone(),
        provider: provider::test_spec_github(),
        provider_token: None,
    };
    let first = materialize_checkout(&spec, &work_repo, &cache_home).unwrap();

    // Reuse: the same path without re-materialization.
    std::fs::write(first.join("untracked-artifact.txt"), "keep me\n").unwrap();
    let second = materialize_checkout(&spec, &work_repo, &cache_home).unwrap();
    assert_eq!(first, second);
    assert_eq!(
        std::fs::read_to_string(first.join("untracked-artifact.txt")).unwrap(),
        "keep me\n"
    );

    // A dirtied tracked file is reset to the head state.
    let mut dirtied = std::fs::read_to_string(first.join("file.txt")).unwrap();
    dirtied.push_str("junk\n");
    std::fs::write(first.join("file.txt"), dirtied).unwrap();
    let third = materialize_checkout(&spec, &work_repo, &cache_home).unwrap();
    assert_eq!(third, first);
    assert_eq!(
        std::fs::read_to_string(first.join("file.txt")).unwrap(),
        "head\n"
    );
    let _ = std::fs::remove_dir_all(&cache_home);
}

#[test]
fn checkout_spec_from_pr_builds_provider_urls() {
    fn pr_with(provider: crate::provider::ProviderSpec) -> PrData {
        PrData {
            owner: "o".to_owned(),
            repository: "r".to_owned(),
            number: 42,
            head_sha: "abcdefabcdefabcdefabcdefabcdefabcdefabcd".to_owned(),
            base_sha: "b".to_owned(),
            base_branch: Some("main".to_owned()),
            title: "T".to_owned(),
            description: String::new(),
            author: "a".to_owned(),
            created_at: "2026-01-01".to_owned(),
            url: format!("{}/o/r/pull/42", provider.url),
            commits: Vec::new(),
            files: Vec::new(),
            labels: Vec::new(),
            comments: Default::default(),
            review_comments: Default::default(),
            review_comment_counts: Default::default(),
            client: reqwest::blocking::Client::new(),
            provider,
            provider_token: None,
        }
    }

    let github = CheckoutSpec::from_pr(&pr_with(provider::test_spec_github()));
    assert_eq!(github.fetch_url, "https://github.com/o/r.git");
    assert_eq!(github.provider.git_username(), "x-access");
    assert_eq!(github.number, 42);
    assert_eq!(github.base_branch.as_deref(), Some("main"));
    assert_eq!(github.head_sha, "abcdefabcdefabcdefabcdefabcdefabcdefabcd");

    let forgejo = CheckoutSpec::from_pr(&pr_with(provider::test_spec_forgejo()));
    assert_eq!(forgejo.fetch_url, "https://git.example.com/o/r.git");
    assert_eq!(forgejo.provider.git_username(), "oauth2");

    // Token plumbing: the token configured for the provider is replayed
    // on checkout; anonymous when unset.
    let mut pr = pr_with(provider::test_spec_forgejo());
    pr.provider_token = Some("secret".to_owned());
    let spec = CheckoutSpec::from_pr(&pr);
    assert_eq!(spec.provider_token.as_deref(), Some("secret"));
}

#[test]
fn auto_review_with_cached_pr_review_asks_confirmation() {
    let _global = GLOBAL_STATE.lock().unwrap();
    let cache_home = std::env::temp_dir().join(format!(
        "cr-tui-auto-home-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&cache_home).unwrap();
    CACHE_HOME_OVERRIDE
        .lock()
        .unwrap()
        .replace(cache_home.clone());
    let (temp, repo) = test_repo();

    // A PR with a cached review (keyed by pr-<head sha>).
    let pr = PrData {
        owner: "o".to_owned(),
        repository: "r".to_owned(),
        number: 7,
        head_sha: "abcdefabcdefabcdefabcdefabcdefabcdefabcd".to_owned(),
        base_sha: "b".to_owned(),
        base_branch: None,
        title: "T".to_owned(),
        description: String::new(),
        author: "a".to_owned(),
        created_at: "2026-01-01".to_owned(),
        url: "https://github.com/o/r/pull/1".to_owned(),
        commits: vec![crate::PrCommit {
            sha: "abcdefabcdefabcdefabcdefabcdefabcdefabcd".to_owned(),
            message: "subject\n\nbody".to_owned(),
        }],
        files: vec![test_pr_file("src/a.c", "@@ -1,1 +1,1 @@\n-a\n+b\n")],
        labels: Vec::new(),
        comments: Default::default(),
        review_comments: Default::default(),
        review_comment_counts: Default::default(),
        client: reqwest::blocking::Client::new(),
        provider: provider::test_spec_github(),
        provider_token: None,
    };
    let key = review_cache_key(&repo, Some(&pr));
    assert!(
        key.starts_with("github-pr-"),
        "PR reviews key by provider and head sha: {key}"
    );
    // The same head SHA under a different provider name must produce
    // a different key.
    let mut forgejo_pr = PrData {
        owner: pr.owner.clone(),
        repository: pr.repository.clone(),
        provider: provider::test_spec_forgejo(),
        number: pr.number,
        head_sha: pr.head_sha.clone(),
        base_sha: pr.base_sha.clone(),
        base_branch: pr.base_branch.clone(),
        title: pr.title.clone(),
        description: pr.description.clone(),
        author: pr.author.clone(),
        created_at: pr.created_at.clone(),
        url: pr.url.clone(),
        commits: Vec::new(),
        files: Vec::new(),
        labels: Vec::new(),
        comments: Default::default(),
        review_comments: Default::default(),
        review_comment_counts: Default::default(),
        client: reqwest::blocking::Client::new(),
        provider_token: None,
    };
    let forgejo_key = review_cache_key(&repo, Some(&forgejo_pr));
    assert!(
        forgejo_key.starts_with("testforge-pr-"),
        "forgejo cache key uses the sanitized provider name: {forgejo_key}"
    );
    assert_ne!(forgejo_key, key, "provider names separate cache keys");
    // Built-in Codeberg must key distinctly from GitHub for the same SHA.
    forgejo_pr.provider = provider::test_spec_forgejo_named("codeberg");
    let codeberg_key = review_cache_key(&repo, Some(&forgejo_pr));
    assert!(
        codeberg_key.starts_with("codeberg-pr-"),
        "codeberg cache key uses the provider name: {codeberg_key}"
    );
    assert_ne!(codeberg_key, key);
    forgejo_pr.provider = provider::test_spec_github();
    assert_eq!(review_cache_key(&repo, Some(&forgejo_pr)), key);
    let cached = reviewer::Report {
        verdict: reviewer::ReviewVerdict::ApproveMerge,
        summary: "cached".to_owned(),
        findings: Vec::new(),
        questions: Vec::new(),
        checks_not_performed: Vec::new(),
        metadata: reviewer::ReviewMetadata {
            agent: "reviewer".to_owned(),
            model: "test-model".to_owned(),
            config_source: None,
        },
        usage: Vec::new(),
    };
    save_review_cache(&key, &cached, "# old");

    // The `--review` startup sequence: PR data loads, entries
    // rebuild, the cache restores, and the auto-start runs through
    // the same gated start_review — so it must confirm, not run.
    let mut app = App::new(&repo, None, &LaunchOptions::default()).unwrap();
    app.pr = Some(pr);
    app.rebuild_entries(&repo).unwrap();
    app.restore_cached_review(&repo);
    assert!(app.review.from_cache);
    app.start_review(&repo);
    assert!(
        app.confirm_rerun_modal_open(),
        "--review auto-start must confirm when a cached review exists"
    );
    assert!(!app.review.is_running());
    let message = app.modal.as_ref().unwrap().message.clone();
    assert!(
        message.contains("0 finding(s) and 0 question(s)"),
        "{message}"
    );

    // Esc keeps the cached results; nothing runs.
    app.handle_key(KeyCode::Esc, &repo).unwrap();
    assert!(app.modal.is_none());
    assert!(!app.review.is_running());

    // Cleanup.
    CACHE_HOME_OVERRIDE.lock().unwrap().take();
    let _ = std::fs::remove_dir_all(&cache_home);
    drop(temp);
}

#[test]
fn cached_review_round_trips_and_marks_lines() {
    let _global = GLOBAL_STATE.lock().unwrap();
    // Isolate the cache directory so the test never touches the
    // real $HOME.
    let cache_home = std::env::temp_dir().join(format!(
        "cr-tui-cache-home-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&cache_home).unwrap();
    CACHE_HOME_OVERRIDE.lock().unwrap().replace(cache_home);
    let (temp, repo) = test_repo();
    let key = review_cache_key(&repo, None);
    let report = reviewer::Report {
        verdict: reviewer::ReviewVerdict::RequestChanges,
        summary: "One defect.".to_owned(),
        findings: vec![Finding {
            title: "Tracked rewrite".to_owned(),
            severity: Severity::High,
            confidence: reviewer::Confidence::High,
            file: "tracked.txt".to_owned(),
            line: 1,
            category: reviewer::FindingCategory::CausedByPatch,
            rationale: "reasoning".to_owned(),
            reproducer: None,
            problem: "p".to_owned(),
            impact: "i".to_owned(),
            evidence: "committed version".to_owned(),
            recommendation: Some("r".to_owned()),
            sources: vec!["correctness".to_owned()],
            patch: None,
            comment_verdict: None,
            comment_url: None,
        }],
        questions: vec![Question {
            title: "Why?".to_owned(),
            file: Some("tracked.txt".to_owned()),
            line: Some(1),
            confidence: Confidence::High,
            rationale: None,
            problem: "q".to_owned(),
            comment_verdict: None,
            comment_url: None,
        }],
        checks_not_performed: Vec::new(),
        metadata: reviewer::ReviewMetadata {
            agent: "reviewer".to_owned(),
            model: "test-model".to_owned(),
            config_source: None,
        },
        usage: Vec::new(),
    };
    save_review_cache(&key, &report, "# cached markdown");

    // A fresh app over the same HEAD restores the cached results.
    let mut app = App::new(&repo, None, &LaunchOptions::default()).unwrap();
    app.move_selection(1, &repo).unwrap(); // STAGED: rows exist
    assert!(app.review.from_cache);
    assert!(matches!(app.review.status, ReviewStatus::Finished));
    assert_eq!(app.review.findings.len(), 1);
    assert_eq!(app.review.questions.len(), 1);
    assert_eq!(app.review.report_markdown, "# cached markdown");
    assert!(app.review.status_line().unwrap().contains("(cached)"));

    // The finding's line carries entries for the robot marker, and
    // the marker modal opens for it.
    assert!(!app.review.entries_at("tracked.txt", Some(1)).is_empty());
    assert!(app.review.entries_at("tracked.txt", Some(9)).is_empty());
    let modal_row = app
        .diff_rows
        .iter()
        .position(|row| row.modified_number == Some(1))
        .expect("modified line 1 exists");
    assert!(app.review_entries_at_row(modal_row));
    assert!(app.open_review_marker_modal_for_row(modal_row));
    let modal = app.modal.as_ref().unwrap();
    assert!(modal.title.contains("Review · tracked.txt:1"));
    assert!(modal.message.contains("[high] Tracked rewrite"));
    assert!(modal.message.contains("[question] Why?"));

    // Marker renders in the code pane.
    app.modal = None;
    let backend = ratatui::backend::TestBackend::new(140, 40);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| crate::draw(frame, &mut app)).unwrap();
    let text: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(text.contains("🤖"), "robot marker must render in the frame");
    // The files pane marks files with review entries, and the patch
    // pane marks hunks containing reviewed lines; both share the
    // same full-frame render, so the robot appears for all three.
    assert!(app.review.file_has_entries("tracked.txt"));
    assert!(!app.review.file_has_entries("absent.txt"));
    assert!(
        app.patch_lines.iter().any(|line| line.reviewed),
        "patch hunk containing the reviewed line must be marked"
    );

    // Re-running a review overwrites the cache (fresh state, no
    // from_cache flag).
    app.review.begin(
        "WORKING TREE".to_owned(),
        Vec::new(),
        Some(key.clone()),
        std::sync::mpsc::channel().1,
    );
    assert!(!app.review.from_cache);

    // Cleanup: clear the override and remove the isolated tree.
    let override_root = CACHE_HOME_OVERRIDE.lock().unwrap().take();
    if let Some(root) = override_root {
        let _ = std::fs::remove_dir_all(&root);
    }
    drop(temp);
}

#[test]
fn import_report_restores_findings_and_markers() {
    // No cwd or cache override is mutated; the report file lives in
    // the system temp dir, so no GLOBAL_STATE lock is needed.
    let (temp, repo) = test_repo();
    let report = reviewer::Report {
        verdict: reviewer::ReviewVerdict::RequestChanges,
        summary: "One defect.".to_owned(),
        findings: vec![Finding {
            title: "Tracked rewrite".to_owned(),
            severity: Severity::High,
            confidence: reviewer::Confidence::High,
            file: "tracked.txt".to_owned(),
            line: 1,
            category: reviewer::FindingCategory::CausedByPatch,
            rationale: "reasoning".to_owned(),
            reproducer: None,
            problem: "p".to_owned(),
            impact: "i".to_owned(),
            evidence: "committed version".to_owned(),
            recommendation: Some("r".to_owned()),
            sources: vec!["correctness".to_owned()],
            patch: None,
            comment_verdict: None,
            comment_url: None,
        }],
        questions: vec![Question {
            title: "Why?".to_owned(),
            file: Some("tracked.txt".to_owned()),
            line: Some(1),
            confidence: Confidence::High,
            rationale: None,
            problem: "q".to_owned(),
            comment_verdict: None,
            comment_url: None,
        }],
        checks_not_performed: Vec::new(),
        metadata: reviewer::ReviewMetadata {
            agent: "reviewer".to_owned(),
            model: "test-model".to_owned(),
            config_source: None,
        },
        usage: Vec::new(),
    };
    let path = std::env::temp_dir().join(format!(
        "cr-tui-shared-report-{}-{}.md",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::write(&path, report.render_shareable_markdown()).unwrap();

    let mut app = App::new(&repo, None, &LaunchOptions::default()).unwrap();
    app.move_selection(1, &repo).unwrap(); // STAGED: rows exist
    app.import_report(&path).unwrap();
    assert!(matches!(app.review.status, ReviewStatus::Finished));
    assert!(app.review.imported);
    assert!(!app.review.from_cache);
    assert!(app.review.status_line().unwrap().contains("(imported)"));
    assert!(!app.review.entries_at("tracked.txt", Some(1)).is_empty());
    app.open_findings_modal();
    assert!(app.review.modal_message().contains("Tracked rewrite"));
    assert!(!app.confirm_rerun_modal_open());

    // Error path: a file without a report fails loudly.
    let plain = std::env::temp_dir().join(format!(
        "cr-tui-plain-{}-{}.txt",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::write(&plain, "just some notes").unwrap();
    let error = app.import_report(&plain).unwrap_err().to_string();
    assert!(error.contains("no code-reviewer report found"), "{error}");

    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(&plain);
    drop(temp);
}

#[test]
fn rerun_with_cache_asks_confirmation_and_compares_results() {
    let _global = GLOBAL_STATE.lock().unwrap();
    // Run from the temporary repository so `reviewer.toml` discovery
    // cannot pick up a configuration file from the working tree.
    let original_dir = std::env::current_dir().unwrap();
    let cache_home = std::env::temp_dir().join(format!(
        "cr-tui-cmp-home-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&cache_home).unwrap();
    CACHE_HOME_OVERRIDE
        .lock()
        .unwrap()
        .replace(cache_home.clone());
    let (temp, repo) = test_repo();
    let key = review_cache_key(&repo, None);

    // A cached review with one finding and one question.
    let cached = reviewer::Report {
        verdict: reviewer::ReviewVerdict::RequestChanges,
        summary: "cached".to_owned(),
        findings: vec![Finding {
            title: "Old defect".to_owned(),
            severity: Severity::High,
            confidence: reviewer::Confidence::High,
            file: "tracked.txt".to_owned(),
            line: 1,
            category: reviewer::FindingCategory::CausedByPatch,
            rationale: "r".to_owned(),
            reproducer: None,
            problem: "p".to_owned(),
            impact: "i".to_owned(),
            evidence: "committed version".to_owned(),
            recommendation: None,
            sources: vec!["correctness".to_owned()],
            patch: None,
            comment_verdict: None,
            comment_url: None,
        }],
        questions: vec![Question {
            title: "Old question".to_owned(),
            file: Some("tracked.txt".to_owned()),
            line: Some(1),
            confidence: Confidence::High,
            rationale: None,
            problem: "q".to_owned(),
            comment_verdict: None,
            comment_url: None,
        }],
        checks_not_performed: Vec::new(),
        metadata: reviewer::ReviewMetadata {
            agent: "reviewer".to_owned(),
            model: "test-model".to_owned(),
            config_source: None,
        },
        usage: Vec::new(),
    };
    save_review_cache(&key, &cached, "# old");

    // Requesting a review with a cache in place asks for
    // confirmation instead of starting.
    std::env::set_current_dir(repo.workdir().unwrap()).unwrap();
    let mut app = App::new(&repo, None, &LaunchOptions::default()).unwrap();
    app.move_selection(1, &repo).unwrap(); // STAGED
    app.start_review(&repo);
    assert!(
        app.confirm_rerun_modal_open(),
        "confirmation modal must open"
    );
    assert!(!app.review.is_running());
    let message = app.modal.as_ref().unwrap().message.clone();
    assert!(
        message.contains("Re-running the review replaces"),
        "{message}"
    );

    // The modal carries two buttons: re-run (focused by default)
    // and keep-cached.
    {
        let modal = app.modal.as_ref().unwrap();
        assert_eq!(modal.buttons.len(), 2);
        assert_eq!(modal.button_selection, 0);
        assert_eq!(modal.buttons[0].label, "Re-run review");
        assert_eq!(modal.buttons[1].label, "Keep cached results");
    }
    // Arrow keys move the focus and wrap around.
    app.handle_key(KeyCode::Left, &repo).unwrap();
    assert_eq!(app.modal.as_ref().unwrap().button_selection, 1);
    app.handle_key(KeyCode::Right, &repo).unwrap();
    assert_eq!(app.modal.as_ref().unwrap().button_selection, 0);

    // Buttons render in the modal footer.
    let backend = ratatui::backend::TestBackend::new(80, 24);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| crate::draw(frame, &mut app)).unwrap();
    let text: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(text.contains("Re-run review"), "button must render: {text}");
    assert!(
        text.contains("Keep cached results"),
        "button must render: {text}"
    );
    assert!(
        text.contains("[ Re-run review ]"),
        "bracket-wrapped: {text}"
    );
    assert!(
        text.contains("[ Keep cached results ]"),
        "bracket-wrapped: {text}"
    );
    // Styling: focused = cyan background/bright yellow text,
    // unfocused = no background/bright white text.
    let areas = crate::ui_areas(ratatui::layout::Rect::new(0, 0, 80, 24), 0);
    let button_row = crate::modal_button_rect(areas.content).unwrap();
    let modal = app.modal.as_ref().unwrap();
    let total: usize = modal
        .buttons
        .iter()
        .map(|button| button.label.chars().count() + 4)
        .sum();
    let start = button_row.x as isize + button_row.width as isize - total as isize;
    {
        let buffer = terminal.backend().buffer();
        let focused_cell = &buffer[(start as u16, button_row.y)];
        assert_eq!(focused_cell.fg, Color::LightYellow, "focused fg");
        assert_eq!(focused_cell.bg, Color::Cyan, "focused bg");
        let first_width = modal.buttons[0].label.chars().count() + 4;
        let unfocused_cell = &buffer[((start + first_width as isize) as u16, button_row.y)];
        assert_eq!(unfocused_cell.fg, Color::White, "unfocused fg");
        assert_eq!(
            unfocused_cell.bg,
            Color::LightBlue,
            "unselected button uses the dialog background"
        );
    }
    // Clicking the focused button via the hit-test resolves its action.
    let modal_rect = crate::modal_rect(areas.content);
    assert!(button_row.y > modal_rect.y);
    let click_x = (start + 1) as u16; // inside the first button's span
    assert_eq!(
        app.modal_button_at(areas.content, click_x, button_row.y),
        Some(crate::ModalAction::ConfirmRerun),
        "clicking the first button must resolve to the re-run action"
    );
    assert!(
        app.modal_button_at(areas.content, button_row.x, button_row.y)
            .is_none(),
        "click left of the right-aligned buttons resolves no action"
    );

    // Esc declines: the modal closes and nothing runs.
    app.handle_key(KeyCode::Esc, &repo).unwrap();
    assert!(app.modal.is_none());
    assert!(!app.review.is_running());

    // Ask again, then confirm: the review runs.
    app.start_review(&repo);
    assert!(app.confirm_rerun_modal_open());
    app.handle_key(KeyCode::Enter, &repo).unwrap();
    // No provider is configured in the test environment, so the
    // run either starts (worker in flight) or fails fast with the
    // provider error — either way the confirmation was accepted.
    assert!(
        app.review.is_running()
            || matches!(&app.review.status, ReviewStatus::Failed(error) if error.contains("provider")),
        "status: {:?}",
        app.review.status
    );
    assert!(!app.confirm_rerun_modal_open());

    // Simulate the worker finishing with different results: the
    // old finding is gone, a new one appeared, the question stays.
    let new_report = reviewer::Report {
        verdict: reviewer::ReviewVerdict::RequestChanges,
        summary: "new".to_owned(),
        findings: vec![Finding {
            title: "New defect".to_owned(),
            severity: Severity::Critical,
            confidence: reviewer::Confidence::High,
            file: "tracked.txt".to_owned(),
            line: 2,
            category: reviewer::FindingCategory::CausedByPatch,
            rationale: "r".to_owned(),
            reproducer: None,
            problem: "p".to_owned(),
            impact: "i".to_owned(),
            evidence: "committed version".to_owned(),
            recommendation: None,
            sources: vec!["correctness".to_owned()],
            patch: None,
            comment_verdict: None,
            comment_url: None,
        }],
        questions: vec![Question {
            title: "Old question".to_owned(),
            file: Some("tracked.txt".to_owned()),
            line: Some(1),
            confidence: Confidence::High,
            rationale: None,
            problem: "q".to_owned(),
            comment_verdict: None,
            comment_url: None,
        }],
        checks_not_performed: Vec::new(),
        metadata: reviewer::ReviewMetadata {
            agent: "reviewer".to_owned(),
            model: "test-model".to_owned(),
            config_source: None,
        },
        usage: Vec::new(),
    };
    app.review
        .restore_finished(new_report.clone(), new_report.render_markdown());
    // Emulate the poll's Finished arm: the replaced cache was kept
    // as the previous report for comparison.
    app.review.previous_report = Some(cached);
    app.open_review_comparison_modal();
    assert!(app.review_comparison_modal_open());
    let comparison = app.modal.as_ref().unwrap().message.clone();
    assert!(
        comparison.contains("Findings: 1 before → 1 now (+1 new, -1 gone)"),
        "{comparison}"
    );
    assert!(
        comparison.contains("Questions: 1 before → 1 now (+0 new, -0 gone)"),
        "{comparison}"
    );
    assert!(
        comparison.contains("+ [critical] New defect (tracked.txt:2)"),
        "{comparison}"
    );
    assert!(
        comparison.contains("- [high] Old defect (tracked.txt:1)"),
        "{comparison}"
    );

    // 'r' switches to the full findings modal.
    app.handle_key(KeyCode::Char('r'), &repo).unwrap();
    assert!(app.review_modal_open());
    assert!(!app.review_comparison_modal_open());

    // Cleanup.
    std::env::set_current_dir(original_dir).unwrap();
    CACHE_HOME_OVERRIDE.lock().unwrap().take();
    let _ = std::fs::remove_dir_all(&cache_home);
    drop(temp);
}

#[test]
fn comparison_matches_carried_over_findings_on_file_and_title() {
    let _global = GLOBAL_STATE.lock().unwrap();
    let (temp, repo) = test_repo();
    let mut app = App::new(&repo, None, &LaunchOptions::default()).unwrap();

    // Cached report: the defect at line 1, cached wording.
    let cached = reviewer::Report {
        verdict: reviewer::ReviewVerdict::RequestChanges,
        summary: "cached".to_owned(),
        findings: vec![Finding {
            title: "Old defect".to_owned(),
            severity: Severity::High,
            confidence: reviewer::Confidence::High,
            file: "tracked.txt".to_owned(),
            line: 1,
            category: reviewer::FindingCategory::CausedByPatch,
            rationale: "r".to_owned(),
            reproducer: None,
            problem: "p".to_owned(),
            impact: "i".to_owned(),
            evidence: "committed version".to_owned(),
            recommendation: None,
            sources: vec!["correctness".to_owned()],
            patch: None,
            comment_verdict: None,
            comment_url: None,
        }],
        questions: vec![Question {
            title: "Old question".to_owned(),
            file: Some("tracked.txt".to_owned()),
            line: Some(1),
            confidence: Confidence::High,
            rationale: None,
            problem: "q".to_owned(),
            comment_verdict: None,
            comment_url: None,
        }],
        checks_not_performed: Vec::new(),
        metadata: reviewer::ReviewMetadata {
            agent: "reviewer".to_owned(),
            model: "test-model".to_owned(),
            config_source: None,
        },
        usage: Vec::new(),
    };

    // The engine's merged report carries the same defect with the
    // cached title but the current line and a different severity.
    let merged = reviewer::Report {
        verdict: reviewer::ReviewVerdict::RequestChanges,
        summary: "merged".to_owned(),
        findings: vec![Finding {
            title: "Old defect".to_owned(),
            severity: Severity::Low,
            confidence: reviewer::Confidence::Low,
            file: "tracked.txt".to_owned(),
            line: 9,
            category: reviewer::FindingCategory::ExposedByPatch,
            rationale: "r".to_owned(),
            reproducer: None,
            problem: "p".to_owned(),
            impact: "i".to_owned(),
            evidence: "committed version".to_owned(),
            recommendation: None,
            sources: vec!["correctness".to_owned()],
            patch: None,
            comment_verdict: None,
            comment_url: None,
        }],
        questions: vec![Question {
            title: "Old question".to_owned(),
            file: Some("tracked.txt".to_owned()),
            line: Some(9),
            confidence: Confidence::Low,
            rationale: None,
            problem: "q".to_owned(),
            comment_verdict: None,
            comment_url: None,
        }],
        checks_not_performed: Vec::new(),
        metadata: reviewer::ReviewMetadata {
            agent: "reviewer".to_owned(),
            model: "test-model".to_owned(),
            config_source: None,
        },
        usage: Vec::new(),
    };

    app.review
        .restore_finished(merged.clone(), merged.render_markdown());
    app.review.previous_report = Some(cached);
    app.open_review_comparison_modal();
    let comparison = app.modal.as_ref().unwrap().message.clone();
    assert!(
        comparison.contains("Findings: 1 before → 1 now (+0 new, -0 gone)"),
        "carried-over finding must match on (file, title):\n{comparison}"
    );
    assert!(
        comparison.contains("Questions: 1 before → 1 now (+0 new, -0 gone)"),
        "carried-over question must match on (file, title):\n{comparison}"
    );
    drop(temp);
}

#[test]
fn patch_target_reviews_the_patch_file_not_the_worktree() {
    let (temp, repo) = test_repo();
    let patch = temp.path().join("changes.diff");
    std::fs::write(&patch, "not a unified diff\n").unwrap();
    let mut app = App::new(
        &repo,
        None,
        &LaunchOptions {
            patch: Some(patch),
            ..LaunchOptions::default()
        },
    )
    .unwrap();
    // The patch file is the review target: its contents fail to
    // parse, even though the worktree itself has changes.
    app.start_review(&repo);
    assert!(matches!(&app.review.status, ReviewStatus::Failed(error)
            if error.contains("could not build a diff for PATCH changes.diff")));

    // A missing patch file fails the same way.
    let mut app = App::new(
        &repo,
        None,
        &LaunchOptions {
            patch: Some(temp.path().join("missing.diff")),
            ..LaunchOptions::default()
        },
    )
    .unwrap();
    app.start_review(&repo);
    assert!(matches!(&app.review.status, ReviewStatus::Failed(error)
            if error.contains("could not read patch")));
}

#[test]
fn patch_reports_are_named_after_the_patch_file() {
    let (_temp, repo) = test_repo();
    let mut app = App::new(&repo, None, &LaunchOptions::default()).unwrap();
    app.patch = Some(PathBuf::from("reviews/changes.diff"));
    assert_eq!(
        app.report_file_name(&repo),
        "code-review-report-patch-changes.md"
    );
}

#[test]
fn launch_options_flow_into_the_review_configuration() {
    let (temp, repo) = test_repo();
    let config = temp.path().join("reviewer.toml");
    let _config_guard = crate::tests::isolate_reviewer_config();
    std::fs::write(&config, "[provider]\napi_key_env = \"TUI_TEST_KEY\"\n").unwrap();
    let mut app = App::new(
        &repo,
        None,
        &LaunchOptions {
            config: Some(config),
            base_url: Some("https://example.test/v1".to_owned()),
            ..LaunchOptions::default()
        },
    )
    .unwrap();
    app.start_review(&repo);
    // The explicit config file and the --base-url override are
    // both honored: resolution fails on the missing API key (named
    // by the file) instead of on the missing base URL.
    assert!(matches!(&app.review.status, ReviewStatus::Failed(error)
            if error.contains("API key environment variable TUI_TEST_KEY")));
}

#[test]
fn launch_config_errors_are_reported() {
    let (temp, repo) = test_repo();
    let mut app = App::new(
        &repo,
        None,
        &LaunchOptions {
            config: Some(temp.path().join("missing.toml")),
            ..LaunchOptions::default()
        },
    )
    .unwrap();
    app.start_review(&repo);
    assert!(matches!(&app.review.status, ReviewStatus::Failed(error)
            if error.contains("could not load reviewer configuration")));
}

#[test]
fn poll_stores_stats_on_finished() {
    let (_temp, repo) = test_repo();
    let mut app = App::new(&repo, None, &LaunchOptions::default()).unwrap();
    let (sender, receiver) = std::sync::mpsc::channel();
    app.review.begin(
        "WORKING TREE".to_owned(),
        vec!["correctness".to_owned()],
        None,
        receiver,
    );
    let report = reviewer::Report::empty_with_scope(1, 1, 2, std::path::Path::new("."));
    let stats = reviewer::ReviewStats {
        scope_files: 1,
        scope_hunks: 1,
        scope_changed_lines: 2,
        considerations_emitted: 2,
        considerations_accepted: 1,
        considerations_refuted: 1,
        considerations_capped: 0,
        questions_raw: 0,
        pre_merge_input: 1,
        pre_merge_output: 1,
        synthesis_input: 1,
        synthesis_accepted: 1,
        synthesis_refuted: 0,
        dedup_input: 1,
        dedup_output: 1,
        questions_dropped_gate: 0,
        findings_final: 1,
        questions_final: 0,
        agents: Vec::new(),
        usage: Vec::new(),
    };
    sender
        .send(ReviewEvent::Finished {
            report: report.clone(),
            stats,
        })
        .unwrap();
    app.poll_review();
    let stats = app.review.stats.as_ref().expect("stats stored on Finished");
    assert_eq!(stats.findings_final, 1);
    assert_eq!(stats.considerations_emitted, 2);
}

#[test]
fn detail_view_shows_comment_link_and_verdict() {
    let (_temp, repo) = test_repo();
    let mut app = App::new(&repo, None, &LaunchOptions::default()).unwrap();
    app.move_selection(1, &repo).unwrap(); // STAGED: files and rows exist
    app.review.status = ReviewStatus::Finished;
    app.review.findings = vec![Finding {
        title: "[comment] Sum should be a difference".to_owned(),
        severity: Severity::High,
        confidence: reviewer::Confidence::High,
        file: "tracked.txt".to_owned(),
        line: 1,
        category: reviewer::FindingCategory::CausedByPatch,
        rationale: "reasoning".to_owned(),
        reproducer: None,
        problem: "p".to_owned(),
        impact: "i".to_owned(),
        evidence: "committed version".to_owned(),
        recommendation: Some("r".to_owned()),
        sources: vec!["comment-evaluation".to_owned()],
        patch: None,
        comment_verdict: Some(reviewer::CommentVerdict::Reject),
        comment_url: Some("https://github.com/o/r/pull/1#discussion_r7".to_owned()),
    }];
    app.review.questions = vec![Question {
        title: "[comment] Rename this".to_owned(),
        file: Some("tracked.txt".to_owned()),
        line: Some(1),
        confidence: Confidence::High,
        rationale: Some("reasoning".to_owned()),
        problem: "Is the rewrite intentional?".to_owned(),
        comment_verdict: Some(reviewer::CommentVerdict::Undecided),
        comment_url: Some("https://github.com/o/r/pull/1#discussion_r8".to_owned()),
    }];
    app.review.findings_selection = 0;
    app.review.detail_open = true;

    let detail = app.review.detail_message();
    assert!(detail.contains("Verdict\nreject"));
    assert!(detail.contains("Comment\nhttps://github.com/o/r/pull/1#discussion_r7"));

    app.review.findings_selection = 1;
    let detail = app.review.detail_message();
    assert!(detail.contains("Verdict\nundecided"));
    assert!(detail.contains("Comment\nhttps://github.com/o/r/pull/1#discussion_r8"));

    // The list row shows the verdict without opening the detail.
    let list = app.review.modal_message();
    assert!(list.contains("verdict reject"));
    assert!(list.contains("verdict undecided"));
}

#[test]
fn progress_modal_hides_comment_agent_without_pr_comments() {
    let (_temp, repo) = test_repo();
    let mut app = App::new(&repo, None, &LaunchOptions::default()).unwrap();
    app.review.status = ReviewStatus::Running;
    app.review.has_review_comments = false;
    let message = app.review.progress_message();
    assert!(!message.contains("comment-evaluation"));
    assert!(message.contains("correctness"));

    app.review.has_review_comments = true;
    let message = app.review.progress_message();
    assert!(message.contains("comment-evaluation"));
}

#[test]
fn detail_view_renders_addressed_verdict() {
    let (_temp, repo) = test_repo();
    let mut app = App::new(&repo, None, &LaunchOptions::default()).unwrap();
    app.move_selection(1, &repo).unwrap();
    app.review.status = ReviewStatus::Finished;
    app.review.questions = vec![Question {
        title: "[comment] Sum should be a difference".to_owned(),
        file: Some("tracked.txt".to_owned()),
        line: Some(1),
        confidence: Confidence::High,
        rationale: Some("The diff replaces the difference with a sum.".to_owned()),
        problem: "The comment asked for a sum.".to_owned(),
        comment_verdict: Some(reviewer::CommentVerdict::Addressed),
        comment_url: Some("https://github.com/o/r/pull/1#discussion_r9".to_owned()),
    }];
    app.review.findings_selection = 0;
    app.review.detail_open = true;

    let detail = app.review.detail_message();
    assert!(detail.contains("Verdict\naddressed"), "{detail}");
    assert!(
        detail.contains("Comment\nhttps://github.com/o/r/pull/1#discussion_r9"),
        "{detail}"
    );
    assert!(
        app.review.modal_message().contains("verdict addressed"),
        "the list row shows the verdict without opening the detail"
    );
}
