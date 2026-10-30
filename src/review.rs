//! In-TUI code review (`Ctrl+R`), backed by the `reviewer` library.
//!
//! The pipeline runs on a worker thread and reports through the event
//! channel; the UI never blocks on a request. `Ctrl+R` while a review is
//! running cancels it (the worker aborts at the next event boundary
//! when the receiver is dropped). `--pr ... --review` starts the review
//! as soon as the pull-request data is loaded.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use git2::Repository;
use ratatui::style::Color;
use reviewer::{self, Config as ReviewerConfig, Finding, Question, ReviewEvent, ReviewRequest, Severity};

use crate::{App, Entry, EntryKind, Modal, Pane, PrData};

pub const FINDINGS_MODAL_PREFIX: &str = "Review findings";
const REPORT_FILE_NAME: &str = "code-review-report.md";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewStatus {
    Idle,
    Running,
    Finished,
    Failed(String),
    Cancelled,
}

impl Default for ReviewStatus {
    fn default() -> Self {
        ReviewStatus::Idle
    }
}

/// TUI-side review state: worker handle, progress, and results.
#[derive(Default)]
pub struct ReviewState {
    receiver: Option<Receiver<ReviewEvent>>,
    /// Reviewed scope label ("STAGED", a commit id, or the PR).
    pub scope: String,
    pub status: ReviewStatus,
    pub findings: Vec<Finding>,
    pub questions: Vec<Question>,
    pub summary: String,
    pub report_markdown: String,
    /// Selected finding in the results modal.
    pub findings_selection: usize,
    /// Where the last report save wrote, for the status line.
    pub saved_to: Option<String>,
    started_at: Option<Instant>,
    agent_counts: BTreeMap<String, (usize, usize)>,
}

impl ReviewState {
    fn begin(&mut self, scope: String, receiver: Receiver<ReviewEvent>) {
        self.receiver = Some(receiver);
        self.scope = scope;
        self.status = ReviewStatus::Running;
        self.findings.clear();
        self.questions.clear();
        self.summary.clear();
        self.report_markdown.clear();
        self.findings_selection = 0;
        self.saved_to = None;
        self.started_at = Some(Instant::now());
        self.agent_counts.clear();
    }

    fn fail(&mut self, error: String) {
        self.status = ReviewStatus::Failed(error);
        self.receiver = None;
    }

    /// Report a failure from UI-side code (configuration, saving).
    pub fn fail_public(&mut self, error: String) {
        self.fail(error);
    }

    pub fn is_running(&self) -> bool {
        self.receiver.is_some()
    }

    pub fn has_results(&self) -> bool {
        matches!(self.status, ReviewStatus::Finished)
    }

    /// Drain pending worker events. Returns the last terminal event, if any.
    fn poll(&mut self) -> Option<ReviewEvent> {
        let mut terminal = None;
        while let Some(receiver) = self.receiver.as_ref() {
            match receiver.try_recv() {
                Ok(event) => {
                    match &event {
                        ReviewEvent::AgentFinished { agent, findings, questions } => {
                            self.agent_counts
                                .insert(agent.clone(), (*findings, *questions));
                        }
                        ReviewEvent::Finished { report } => {
                            self.findings = report.findings.clone();
                            self.questions = report.questions.clone();
                            self.summary = report.summary.clone();
                            self.report_markdown = report.render_markdown();
                            self.status = ReviewStatus::Finished;
                            self.receiver = None;
                        }
                        ReviewEvent::Failed { error } => {
                            self.status = ReviewStatus::Failed(error.clone());
                            self.receiver = None;
                        }
                        _ => {}
                    }
                    if matches!(event, ReviewEvent::Finished { .. } | ReviewEvent::Failed { .. }) {
                        terminal = Some(event);
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    // Worker ended without a terminal event (cancelled).
                    if self.is_running() {
                        self.status = ReviewStatus::Cancelled;
                    }
                    self.receiver = None;
                    break;
                }
            }
        }
        terminal
    }

    /// Cancel a running review: dropping the receiver makes the worker's
    /// next event send fail, aborting the pipeline between LLM calls.
    fn cancel(&mut self) {
        if self.receiver.take().is_some() {
            self.status = ReviewStatus::Cancelled;
        }
    }

    /// Status-line text, or None when idle.
    pub fn status_line(&self) -> Option<String> {
        match &self.status {
            ReviewStatus::Idle => None,
            ReviewStatus::Running => {
                let total = reviewer::registry().len();
                let done = self.agent_counts.len();
                let elapsed = self
                    .started_at
                    .map_or(0, |started| started.elapsed().as_secs());
                Some(format!(
                    "reviewing {} · {done}/{total} agents · {elapsed}s · Ctrl+R cancel",
                    self.scope
                ))
            }
            ReviewStatus::Finished => {
                let mut text = format!(
                    "review done · {} finding(s), {} question(s) · r results · Ctrl+R re-run",
                    self.findings.len(),
                    self.questions.len()
                );
                if let Some(path) = &self.saved_to {
                    text.push_str(&format!(" · report saved: {path}"));
                }
                Some(text)
            }
            ReviewStatus::Failed(error) => {
                let mut short = error.clone();
                if short.len() > 90 {
                    short.truncate(90);
                }
                Some(format!("review failed · {short} · Ctrl+R retry"))
            }
            ReviewStatus::Cancelled => Some("review cancelled · Ctrl+R restart".to_owned()),
        }
    }

    /// Marker lookup for the code panes: the most severe finding that
    /// cites `path` at `line`.
    pub fn finding_severity(&self, path: &str, line: Option<usize>) -> Option<Severity> {
        let line = line?;
        self.findings
            .iter()
            .filter(|finding| {
                (finding.file == path || finding.file.ends_with(&format!("/{path}")))
                    && finding.line as usize == line
            })
            .map(|finding| finding.severity)
            .max_by_key(|severity| severity.rank())
    }

    /// Body of the findings modal, with the selection marked.
    pub fn modal_message(&self) -> String {
        let mut out = String::new();
        out.push_str(&self.summary);
        out.push_str("\n\n");
        if self.findings.is_empty() {
            out.push_str("No findings.\n");
        } else {
            out.push_str(&format!("Findings ({}):\n", self.findings.len()));
            for (index, finding) in self.findings.iter().enumerate() {
                let marker = if index == self.findings_selection { ">" } else { " " };
                out.push_str(&format!(
                    "{marker} {}. [{}] {}\n",
                    index + 1,
                    finding.severity,
                    finding.title
                ));
                out.push_str(&format!(
                    "     {}:{} · confidence {} · sources: {}\n",
                    finding.file,
                    finding.line,
                    finding.confidence,
                    finding.sources.join(", ")
                ));
                out.push_str(&format!("     {}\n", finding.problem));
                out.push_str(&format!("     → {}\n", finding.recommendation));
            }
        }
        if !self.questions.is_empty() {
            out.push_str(&format!("\nQuestions ({}):\n", self.questions.len()));
            for (index, question) in self.questions.iter().enumerate() {
                out.push_str(&format!("  {}. {}\n", index + 1, question.title));
                if let Some(file) = &question.file {
                    let line = question.line.map(|l| format!(":{l}")).unwrap_or_default();
                    out.push_str(&format!("     {file}{line}\n"));
                }
                out.push_str(&format!("     {}\n", question.problem));
            }
        }
        out.push_str("\n↑/↓ select · Enter jump to line · s save report · Esc close");
        out
    }

    fn move_selection(&mut self, offset: isize) {
        if self.findings.is_empty() {
            return;
        }
        let next = (self.findings_selection as isize)
            .saturating_add(offset)
            .clamp(0, self.findings.len() as isize - 1) as usize;
        self.findings_selection = next;
    }
}

pub fn severity_color(severity: Severity) -> Color {
    match severity {
        Severity::Critical => Color::LightRed,
        Severity::High => Color::Red,
        Severity::Medium => Color::Yellow,
        Severity::Low => Color::Blue,
        Severity::Info => Color::Cyan,
    }
}

/// Build the unified diff text for the entry the TUI is showing.
pub fn unified_diff_for_entry(
    repo: &Repository,
    entry: &Entry,
    pr: Option<&PrData>,
) -> Result<String> {
    match &entry.kind {
        EntryKind::Unstaged(_) => {
            let diff = repo.diff_index_to_workdir(None, None)?;
            diff_to_text(&diff)
        }
        EntryKind::Staged(_) => {
            let head_tree = repo.head().ok().and_then(|head| head.peel_to_tree().ok());
            let diff = repo.diff_tree_to_index(head_tree.as_ref(), None, None)?;
            diff_to_text(&diff)
        }
        EntryKind::Commit { id, .. } => match pr {
            // PR mode: review the whole pull request from its patches.
            Some(pr) => pr_unified_diff(pr),
            None => commit_unified_diff(repo, id),
        },
    }
}

fn commit_unified_diff(repo: &Repository, id: &str) -> Result<String> {
    let oid = git2::Oid::from_str(id).context("invalid commit id")?;
    let commit = repo.find_commit(oid)?;
    let tree = commit.tree()?;
    let parent_tree = commit.parent(0).ok().and_then(|p| p.tree().ok());
    let diff = repo.diff_tree_to_tree(parent_tree.as_ref(), Some(&tree), None)?;
    diff_to_text(&diff)
}

fn pr_unified_diff(pr: &PrData) -> Result<String> {
    let mut out = String::new();
    for file in &pr.files {
        let Some(patch) = &file.patch else { continue };
        let old = file.previous_filename.as_deref().unwrap_or(&file.filename);
        out.push_str(&format!(
            "diff --git a/{old} b/{}\n",
            file.filename
        ));
        if file.status == "added" {
            out.push_str("new file mode 100644\n");
            out.push_str(&format!("--- /dev/null\n+++ b/{}\n", file.filename));
        } else if file.status == "removed" {
            out.push_str(&format!("--- a/{old}\n+++ /dev/null\n"));
        } else {
            out.push_str(&format!("--- a/{old}\n+++ b/{}\n", file.filename));
        }
        out.push_str(patch);
        if !patch.ends_with('\n') {
            out.push('\n');
        }
    }
    if out.is_empty() {
        bail!("pull request has no textual patches to review");
    }
    Ok(out)
}

fn diff_to_text(diff: &git2::Diff<'_>) -> Result<String> {
    // Per-delta `Patch::to_buf` avoids the higher-ranked closure pitfall
    // of `Diff::print`. Binary deltas produce no patch and no changed
    // lines, so they are skipped.
    let mut out = String::new();
    for index in 0..diff.deltas().len() {
        let mut patch = git2::Patch::from_diff(diff, index)?;
        let Some(patch) = patch.as_mut() else { continue };
        let buffer = patch.to_buf()?;
        out.push_str(&String::from_utf8_lossy(&buffer));
    }
    Ok(out)
}

impl App {
    /// Start (or cancel) a review of the currently selected entry.
    pub fn toggle_review(&mut self, repo: &Repository) {
        if self.review.is_running() {
            self.review.cancel();
        } else {
            self.start_review(repo);
        }
    }

    pub fn start_review(&mut self, repo: &Repository) {
        if self.review.is_running() {
            return;
        }
        if let Err(err) = self.begin_review(repo) {
            self.review.fail(err.to_string());
        }
    }

    fn begin_review(&mut self, repo: &Repository) -> Result<()> {
        let diff_text = {
            let entry = self.selected_entry();
            let pr = self.pr.as_ref();
            unified_diff_for_entry(repo, entry, pr)?
        };
        let scope = self.selected_entry().label.clone();
        let files = reviewer::parse_unified_diff(&diff_text)
            .map_err(|e| anyhow::anyhow!("could not build a diff for {scope}: {e}"))?;
        if files.iter().all(|file| file.changed_line_count() == 0) {
            bail!("no changes to review in {scope}");
        }
        let config = ReviewerConfig::load(None, None).map_err(|err| {
            let mut chain = err.to_string();
            let mut source = err.source();
            while let Some(cause) = source {
                chain.push_str(": ");
                chain.push_str(&cause.to_string());
                source = cause.source();
            }
            anyhow::anyhow!("could not load reviewer configuration: {chain}")
        })?;
        reviewer::resolve_provider(&config)?;
        let repository = repo
            .workdir()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| repo.path().to_path_buf());
        let request = ReviewRequest { diff_text, repository, config, agents: None };

        let (sender, receiver) = std::sync::mpsc::channel();
        self.review.begin(scope, receiver);
        std::thread::spawn(move || {
            let _ = reviewer::run_review(&request, Some(&sender));
        });
        Ok(())
    }

    /// Drain worker events; auto-opens the findings modal when finished.
    pub fn poll_review(&mut self) {
        if let Some(ReviewEvent::Finished { .. }) = self.review.poll() {
            self.open_findings_modal();
        }
    }

    pub fn review_modal_open(&self) -> bool {
        self.modal
            .as_ref()
            .is_some_and(|modal| modal.title.starts_with(FINDINGS_MODAL_PREFIX))
    }

    pub fn open_findings_modal(&mut self) {
        if !self.review.has_results() {
            return;
        }
        self.modal = Some(Modal {
            title: format!("{} · {}", FINDINGS_MODAL_PREFIX, self.review.scope),
            message: self.review.modal_message(),
            scroll: 0,
            close_button: true,
            labels: Vec::new(),
        });
    }

    /// Selection movement inside the findings modal; keeps the selected
    /// finding visible in the scroll window.
    pub fn move_review_selection(&mut self, offset: isize) {
        self.review.move_selection(offset);
        if self.review_modal_open() {
            if let Some(modal) = &mut self.modal {
                modal.message = self.review.modal_message();
                let selection = self.review.findings_selection as u16;
                modal.scroll = modal.scroll.max(selection.saturating_sub(4));
            }
        }
    }

    /// Jump the code pane to the selected finding's file and line.
    pub fn jump_to_review_finding(&mut self, repo: &Repository) -> Result<()> {
        let Some(finding) = self.review.findings.get(self.review.findings_selection) else {
            return Ok(());
        };
        let finding_file = finding.file.clone();
        let finding_line = finding.line;
        if let Some(position) = self.files.iter().position(|file| {
            file.path == finding_file
                || file.path.ends_with(&format!("/{finding_file}"))
                || finding_file.ends_with(&format!("/{}", file.path))
        }) {
            if position != self.selected_file {
                self.selected_file = position;
                self.diff_vertical = 0;
                self.diff_horizontal = 0;
                self.refresh_comparison(repo)?;
            }
        }
        if let Some(row) = self
            .diff_rows
            .iter()
            .position(|row| row.modified_number == Some(finding_line as usize))
        {
            self.selected_code_row = row;
            // Keep the finding third from the top, like the code pane.
            self.diff_vertical = row.saturating_sub(2) as u16;
        }
        self.active_pane = Pane::Code;
        self.modal = None;
        Ok(())
    }

    /// Save the Markdown report next to the repository.
    pub fn save_review_report(&mut self, repo: &Repository) -> Result<()> {
        if self.review.report_markdown.is_empty() {
            return Ok(());
        }
        let directory = repo
            .workdir()
            .map(PathBuf::from)
            .unwrap_or_else(|| repo.path().to_path_buf());
        let path = directory.join(REPORT_FILE_NAME);
        std::fs::write(&path, &self.review.report_markdown)
            .with_context(|| format!("could not write {}", path.display()))?;
        self.review.saved_to = Some(path.display().to_string());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{App, PrFile};
    use reviewer::llm::{LlmClient, LlmConfig, LlmError, Transport};

    struct TempRepo {
        path: std::path::PathBuf,
    }

    impl TempRepo {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "cr-tui-review-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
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
        repo.commit(Some("HEAD"), &signature, &signature, "init", &tree, &[])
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
            let content = if step == 0 { &self.specialist } else { &self.synthesizer };
            Ok(serde_json::json!({
                "model": "test-model",
                "choices": [{"index": 0, "message": {"content": content}, "finish_reason": "stop"}]
            })
            .to_string())
        }
    }

    fn scripted_clients() -> std::collections::BTreeMap<String, LlmClient> {
        let specialist = r#"{"agent":"correctness","findings":[{"title":"Tracked rewrite","severity":"high","confidence":"high","file":"tracked.txt","line":1,"category":"caused-by-patch","problem":"p","impact":"i","evidence":"committed version","recommendation":"r"}]}"#;
        let synthesizer = r#"{"summary":"One defect.","findings":[{"title":"Tracked rewrite","severity":"high","confidence":"high","file":"tracked.txt","line":1,"category":"caused-by-patch","problem":"p","impact":"i","evidence":"committed version","recommendation":"r"}]}"#;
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
                config,
                Box::new(TwoStepTransport {
                    step: std::sync::atomic::AtomicUsize::new(0),
                    specialist: specialist.to_owned(),
                    synthesizer: synthesizer.to_owned(),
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
    fn ctrl_r_on_staged_matches_standalone_review() {
        let (temp, repo) = test_repo();
        let mut app = App::new(&repo, None).unwrap();
        app.move_selection(1, &repo).unwrap(); // STAGED entry
        assert_eq!(app.selected_entry().label, "STAGED");

        let diff = unified_diff_for_entry(&repo, app.selected_entry(), None).unwrap();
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
        };
        let tui_outcome =
            reviewer::run_review_with_clients(&request(diff.clone()), scripted_clients(), None)
                .unwrap();

        let equivalent = "--- a/tracked.txt\n+++ b/tracked.txt\n@@ -1 +1 @@\n-before\n+committed version\n";
        let file_outcome =
            reviewer::run_review_with_clients(&request(equivalent.to_owned()), scripted_clients(), None)
                .unwrap();

        assert_eq!(finding_signature(&tui_outcome), finding_signature(&file_outcome));
        assert_eq!(tui_outcome.report.findings.len(), 1);
        assert_eq!(tui_outcome.report.findings[0].file, "tracked.txt");
    }

    #[test]
    fn review_scope_and_status_flow() {
        let (_temp, repo) = test_repo();
        let mut app = App::new(&repo, None).unwrap();
        app.move_selection(1, &repo).unwrap(); // STAGED has the change

        // Run from the temporary repository so `reviewer.toml` discovery
        // cannot pick up a configuration file from the working tree.
        let original_dir = std::env::current_dir().unwrap();
        std::env::set_current_dir(repo.workdir().unwrap()).unwrap();

        // Unconfigured provider: the review fails with a status message,
        // and the TUI stays fully usable.
        app.start_review(&repo);
        std::env::set_current_dir(original_dir).unwrap();
        assert!(!app.review.is_running());
        app.poll_review();
        assert!(matches!(&app.review.status, ReviewStatus::Failed(error) if error.contains("base URL")));
        assert!(app.review.status_line().unwrap().contains("review failed"));
        assert!(app.modal.is_none());

        // Cancel path: begin a fake running review, then cancel.
        let (sender, receiver) = std::sync::mpsc::channel();
        app.review.begin("STAGED".to_owned(), receiver);
        assert!(app.review.is_running());
        app.toggle_review(&repo); // running -> cancel
        assert!(matches!(app.review.status, ReviewStatus::Cancelled));
        drop(sender);
    }

    #[test]
    fn findings_modal_and_markers_render() {
        let (_temp, repo) = test_repo();
        let mut app = App::new(&repo, None).unwrap();
        app.move_selection(1, &repo).unwrap(); // STAGED: rows exist for markers

        // Inject a finished review with one finding on the current file.
        app.review.status = ReviewStatus::Finished;
        app.review.scope = "STAGED".to_owned();
        app.review.summary = "One defect.".to_owned();
        app.review.report_markdown = "# Code Review".to_owned();
        app.review.findings = vec![Finding {
            title: "Tracked rewrite".to_owned(),
            severity: Severity::High,
            confidence: reviewer::Confidence::High,
            file: "tracked.txt".to_owned(),
            line: 1,
            category: reviewer::FindingCategory::CausedByPatch,
            problem: "p".to_owned(),
            impact: "i".to_owned(),
            evidence: "committed version".to_owned(),
            recommendation: "r".to_owned(),
            sources: vec!["correctness".to_owned()],
        }];
        app.review.findings_selection = 0;

        app.open_findings_modal();
        assert!(app.review_modal_open());
        assert!(app.review.modal_message().contains("> 1. [high] Tracked rewrite"));

        let backend = ratatui::backend::TestBackend::new(140, 40);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| crate::draw(frame, &mut app))
            .unwrap();
        let buffer = terminal.backend().buffer().clone();
        let text: String = buffer.content().iter().map(|c| c.symbol()).collect();
        assert!(text.contains("Review findings"));
        assert!(text.contains("[high] Tracked rewrite"));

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
        assert!(marker_text.contains("⚠"), "severity marker must render in the code pane");
        assert!(app.review.finding_severity("tracked.txt", Some(1)).is_some());
        assert!(app.review.finding_severity("tracked.txt", Some(9)).is_none());
        assert_eq!(severity_color(Severity::High), Color::Red);
    }

    #[test]
    fn jump_to_finding_selects_file_and_line() {
        let (_temp, repo) = test_repo();
        let mut app = App::new(&repo, None).unwrap();
        app.move_selection(1, &repo).unwrap(); // STAGED: files and rows exist
        app.review.status = ReviewStatus::Finished;
        app.review.findings = vec![Finding {
            title: "T".to_owned(),
            severity: Severity::Low,
            confidence: reviewer::Confidence::High,
            file: "tracked.txt".to_owned(),
            line: 1,
            category: reviewer::FindingCategory::CausedByPatch,
            problem: "p".to_owned(),
            impact: "i".to_owned(),
            evidence: "committed version".to_owned(),
            recommendation: "r".to_owned(),
            sources: vec!["correctness".to_owned()],
        }];
        app.review.findings_selection = 0;
        app.open_findings_modal();
        app.jump_to_review_finding(&repo).unwrap();
        assert!(app.modal.is_none());
        assert_eq!(app.active_pane, Pane::Code);
        assert_eq!(
            app.diff_rows.get(app.selected_code_row).and_then(|row| row.modified_number),
            Some(1)
        );
    }

    #[test]
    fn save_report_writes_next_to_repository() {
        let (temp, repo) = test_repo();
        let mut app = App::new(&repo, None).unwrap();
        app.review.status = ReviewStatus::Finished;
        app.review.report_markdown = "# Code Review\n".to_owned();
        app.save_review_report(&repo).unwrap();
        let path = temp.path().join(REPORT_FILE_NAME);
        assert!(path.is_file());
        assert_eq!(app.review.saved_to.as_deref(), Some(path.to_str().unwrap()));
    }

    #[test]
    fn pr_diff_headers_wrap_github_patches() {
        let client = reqwest::blocking::Client::new();
        let pr = PrData {
            owner: "o".to_owned(),
            repository: "r".to_owned(),
            head_sha: "h".to_owned(),
            base_sha: "b".to_owned(),
            commits: Vec::new(),
            files: vec![test_pr_file("src/a.c", "@@ -1,1 +1,1 @@\n-a\n+b\n")],
            labels: Vec::new(),
            comments: Default::default(),
            review_comments: Default::default(),
            review_comment_counts: Default::default(),
            client,
        };
        let diff = pr_unified_diff(&pr).unwrap();
        let files = reviewer::parse_unified_diff(&diff).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "src/a.c");
        assert_eq!(files[0].changed_line_count(), 2);
    }
}
