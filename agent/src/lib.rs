//! Multi-agent code reviewer library.
//!
//! Library surface shared by the `reviewer` binary and the
//! `code-reviewer` TUI (`Ctrl+R` integration). Phase 1: input
//! validation, diff parsing, configuration, and report rendering.
//! LLM calls arrive in later phases.

pub mod config;
pub mod diff;
pub mod report;

pub use config::Config;
pub use diff::{parse_unified_diff, FileDiff, Hunk};
pub use report::{Confidence, Finding, FindingCategory, Report, ReviewMetadata, Severity, Question};

use std::path::PathBuf;
use std::sync::mpsc::Sender;

/// Input to a review run. Built by the CLI from a diff file, or by the
/// TUI from the currently selected entry.
#[derive(Debug, Clone)]
pub struct ReviewRequest {
    /// Raw unified diff text.
    pub diff_text: String,
    /// Absolute, read-only repository path.
    pub repository: PathBuf,
    /// Resolved configuration.
    pub config: Config,
}

/// Progress events emitted during a review. The TUI drains these from a
/// worker thread; the CLI logs them when verbose.
#[derive(Debug, Clone)]
pub enum ReviewEvent {
    /// The pipeline accepted the input; `files`/`hunks` describe the scope.
    Started { files: usize, hunks: usize },
    /// The final report is ready.
    Finished { report: Report },
}

/// Run a full review. Synchronous; callers that need background
/// execution (the TUI) own the thread and the event channel.
///
/// Phase 1: validates and parses the diff and renders an empty report
/// without any inference. The report records that no LLM review was
/// performed, per the review contract's evidence rules.
pub fn run_review(
    request: &ReviewRequest,
    events: Option<&Sender<ReviewEvent>>,
) -> anyhow::Result<Report> {
    let files = parse_unified_diff(&request.diff_text)
        .map_err(|e| anyhow::anyhow!("diff parse error: {e}"))?;
    let hunks: usize = files.iter().map(|f| f.hunks.len()).sum();
    let changed: usize = files.iter().map(FileDiff::changed_line_count).sum();

    if let Some(tx) = events {
        tx.send(ReviewEvent::Started { files: files.len(), hunks })?;
    }

    // Phase 2+ replaces this with the multi-agent pipeline.
    let mut report = Report::empty_with_scope(files.len(), hunks, changed, &request.repository);
    if let Some(source) = &request.config.source {
        report.metadata.config_source = Some(source.display().to_string());
    }

    if let Some(tx) = events {
        tx.send(ReviewEvent::Finished { report: report.clone() })?;
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> String {
        let path = format!("{}/tests/fixtures/{}", env!("CARGO_MANIFEST_DIR"), name);
        std::fs::read_to_string(path).expect("fixture readable")
    }

    #[test]
    fn run_review_parses_and_reports_scope() {
        let (tx, rx) = std::sync::mpsc::channel();
        let request = ReviewRequest {
            diff_text: fixture("valid.diff"),
            repository: PathBuf::from("/repo"),
            config: Config::default(),
        };
        let report = run_review(&request, Some(&tx)).unwrap();
        assert!(!report.has_confirmed_findings());
        assert!(report.summary.contains("1 file(s)"));
        // Disconnect the channel so the iterator terminates after the
        // last event instead of blocking on a sender this test still owns.
        drop(tx);
        let events: Vec<ReviewEvent> = rx.iter().collect();
        assert!(matches!(events[0], ReviewEvent::Started { files: 1, hunks: 1 }));
        assert!(matches!(&events[1], ReviewEvent::Finished { .. }));
    }

    #[test]
    fn run_review_rejects_malformed_diff() {
        let request = ReviewRequest {
            diff_text: fixture("malformed.diff"),
            repository: PathBuf::from("/repo"),
            config: Config::default(),
        };
        assert!(run_review(&request, None).is_err());
    }
}
