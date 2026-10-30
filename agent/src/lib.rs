//! Multi-agent code reviewer library.
//!
//! Library surface shared by the `reviewer` binary and the
//! `code-reviewer` TUI (`Ctrl+R` integration). Phase 2: one specialist
//! (`correctness`) runs end-to-end over an OpenAI-compatible endpoint,
//! with schema validation, a repair round-trip, and evidence checks.

pub mod agents;
pub mod config;
pub mod diff;
pub mod llm;
pub mod manifest;
pub mod report;

pub use config::{Config, LimitsConfig};
pub use diff::{parse_unified_diff, FileDiff, Hunk};
pub use llm::{LlmClient, LlmConfig, LlmError, LlmOutput};
pub use manifest::{Manifest, ProviderSummary};
pub use report::{Confidence, Finding, FindingCategory, Question, Report, ReviewMetadata, Severity};

use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::time::Duration;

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
    /// A specialist agent started.
    AgentStarted { agent: String },
    /// A specialist agent finished; counts are post-validation.
    AgentFinished { agent: String, findings: usize, questions: usize },
    /// The final report is ready.
    Finished { report: Report },
}

/// Result of a completed review: the report plus the run manifest.
#[derive(Debug, Clone)]
pub struct ReviewOutcome {
    pub report: Report,
    pub manifest: Manifest,
}

/// Resolve the provider settings from configuration. Missing base URL,
/// model, or API key is a configuration error — callers surface it as
/// exit code `2` before any agent runs.
pub fn resolve_provider(config: &Config) -> anyhow::Result<(LlmConfig, Option<String>)> {
    let base_url = config.base_url.as_ref().ok_or_else(|| {
        anyhow::anyhow!(
            "provider base URL is not configured: set provider.base_url in reviewer.toml, \
             REVIEWER_BASE_URL, or --base-url"
        )
    })?;
    let model = config.specialist_model.clone().ok_or_else(|| {
        anyhow::anyhow!(
            "review model is not configured: set a specialist model in reviewer.toml, \
             REVIEWER_MODEL, or --model"
        )
    })?;
    let api_key = match &config.api_key_env {
        Some(var) => {
            let key = std::env::var(var)
                .map_err(|_| anyhow::anyhow!("API key environment variable {var} is not set"))?;
            if key.is_empty() {
                anyhow::bail!("API key environment variable {var} is empty");
            }
            Some(key)
        }
        None => None,
    };
    let llm_config = LlmConfig {
        base_url: base_url.clone(),
        model,
        temperature: 0.0,
        max_tokens: None,
        json_mode: true,
        timeout: Duration::from_secs(config.limits.request_timeout_secs),
        max_retries: config.limits.max_retries,
        retry_base_delay: Duration::from_millis(config.limits.retry_base_delay_ms),
    };
    Ok((llm_config, api_key))
}

/// Run a full review over the default HTTP transport.
pub fn run_review(
    request: &ReviewRequest,
    events: Option<&Sender<ReviewEvent>>,
) -> anyhow::Result<ReviewOutcome> {
    let (llm_config, api_key) = resolve_provider(&request.config)?;
    let api_key_used = api_key.is_some();
    let client = LlmClient::new(llm_config, api_key)?;
    let mut outcome = run_review_with_client(request, client, events)?;
    outcome.manifest.provider.api_key_used = api_key_used;
    Ok(outcome)
}

/// Run a full review over an injected client (tests, embedders).
pub fn run_review_with_client(
    request: &ReviewRequest,
    client: LlmClient,
    events: Option<&Sender<ReviewEvent>>,
) -> anyhow::Result<ReviewOutcome> {
    let files = parse_unified_diff(&request.diff_text)
        .map_err(|e| anyhow::anyhow!("diff parse error: {e}"))?;
    let hunks: usize = files.iter().map(|f| f.hunks.len()).sum();
    let changed: usize = files.iter().map(FileDiff::changed_line_count).sum();

    if let Some(tx) = events {
        tx.send(ReviewEvent::Started { files: files.len(), hunks })?;
    }

    let llm_config = client.config().clone();
    let mut manifest = Manifest::new(ProviderSummary {
        base_url: llm_config.base_url.clone(),
        model: llm_config.model.clone(),
        api_key_used: false,
    });

    // Phase 3 replaces this single specialist with the fan-out registry.
    let def = agents::correctness();
    let outcome =
        agents::run_specialist(&def, &client, &request.diff_text, &files, &request.repository, events)?;
    manifest.record(outcome.stats.clone());

    let mut report = Report::empty_with_scope(files.len(), hunks, changed, &request.repository);
    report.findings = outcome.findings;
    report.questions = outcome.questions;
    report.checks_not_performed.clear();
    report.checks_not_performed
        .push("Repository contents were not inspected (diff-only review).".to_owned());
    report.metadata.model = llm_config.model.clone();
    if let Some(source) = &request.config.source {
        report.metadata.config_source = Some(source.display().to_string());
    }

    if let Some(tx) = events {
        tx.send(ReviewEvent::Finished { report: report.clone() })?;
    }
    Ok(ReviewOutcome { report, manifest })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> String {
        let path = format!("{}/tests/fixtures/{}", env!("CARGO_MANIFEST_DIR"), name);
        std::fs::read_to_string(path).expect("fixture readable")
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

    #[test]
    fn provider_resolution_requires_base_url_and_model() {
        let err = resolve_provider(&Config::default()).unwrap_err();
        assert!(err.to_string().contains("base URL"));

        let mut config = Config::default();
        config.base_url = Some("http://localhost:1/v1".into());
        let err = resolve_provider(&config).unwrap_err();
        assert!(err.to_string().contains("model"));

        config.specialist_model = Some("m".into());
        let (llm, key) = resolve_provider(&config).unwrap();
        assert_eq!(llm.model, "m");
        assert!(key.is_none());
        assert_eq!(llm.retry_base_delay, Duration::from_millis(500));
    }

    #[test]
    fn provider_resolution_enforces_api_key_env() {
        let mut config = Config::default();
        config.base_url = Some("http://localhost:1/v1".into());
        config.specialist_model = Some("m".into());
        config.api_key_env = Some("REVIEWER_TEST_MISSING_KEY_VAR".into());
        let err = resolve_provider(&config).unwrap_err();
        assert!(err.to_string().contains("REVIEWER_TEST_MISSING_KEY_VAR"));
    }
}
