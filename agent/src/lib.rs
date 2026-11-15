//! Multi-agent code reviewer library.
//!
//! Library surface shared by the `taba` binary: the headless review
//! CLI (`cli` module, `taba`'s default mode) and the TUI (`Ctrl+R`
//! integration). Phase 3: bounded-parallel specialist fan-out over all
//! angles, deterministic pre-merge, and a synthesizer pass whose output
//! is mechanically validated.

pub mod agents;
pub mod cli;
pub mod config;
pub mod context;
pub mod diff;
pub mod llm;
pub mod manifest;
pub mod report;
pub mod skills;
pub mod synthesis;

pub use agents::{AgentDefinition, AgentRunOutcome, AgentStats, registry};
pub use config::{Config, LimitsConfig, Pricing, PricingConfig, ProfileSelection};
pub use context::{RepoContext, Toolchain};
pub use diff::{FileDiff, Hunk, parse_unified_diff};
pub use llm::{LlmClient, LlmConfig, LlmError, LlmOutput};
pub use manifest::{Manifest, ProviderSummary};
pub use report::{
    Confidence, Finding, FindingCategory, ModelUsage, Question, Report, ReviewMetadata,
    ReviewVerdict, Severity, MACHINE_REPORT_MARKER, assemble_shareable, extract_report,
};
pub use synthesis::{SynthesisOutcome, pre_merge, run_synthesis};

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::time::Duration;

/// Which tree a review targets; selects preflight script lists and the
/// environment skill scripts run with.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ReviewMode {
    /// Working-tree (or `--patch`) review of the local repository.
    #[default]
    Local,
    /// A pull request; `base`/`head` are the SHAs the diff spans,
    /// as reported by GitHub.
    PullRequest { base: String, head: String },
}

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
    /// Specialist subset to run (agent ids); `None` runs all enabled.
    pub agents: Option<Vec<String>>,
    /// Selects preflight script lists and the script environment;
    /// scripts run against `repository`.
    pub mode: ReviewMode,
}

/// The review's diff written to a temp file for script inspection;
/// removed when the review ends.
struct DiffFileGuard(PathBuf);

impl DiffFileGuard {
    /// Write the diff to a uniquely named temp file. Parallel runs can
    /// observe the same nanosecond under load; a per-process counter
    /// keeps every file unique even then.
    fn write(diff_text: &str) -> anyhow::Result<Self> {
        static DIFF_FILE_SEQUENCE: std::sync::atomic::AtomicUsize =
            std::sync::atomic::AtomicUsize::new(0);
        let unique = DIFF_FILE_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "taba-diff-{}-{nanos}-{unique}.diff",
            std::process::id()
        ));
        std::fs::write(&path, diff_text)?;
        Ok(Self(path))
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for DiffFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

impl ReviewMode {
    /// Environment every skill script (preflight and tool) runs with:
    /// the review mode, the reviewed diff on disk, and the diff's git
    /// endpoints. Local diffs are against the working tree, so the
    /// base is `HEAD` and there is no head ref.
    fn script_env(&self, diff_file: &std::path::Path) -> BTreeMap<String, String> {
        let mut env = BTreeMap::new();
        env.insert(
            "TABA_DIFF_FILE".to_owned(),
            diff_file.display().to_string(),
        );
        match self {
            ReviewMode::Local => {
                env.insert("TABA_REVIEW_MODE".to_owned(), "local".to_owned());
                env.insert("TABA_DIFF_BASE".to_owned(), "HEAD".to_owned());
            }
            ReviewMode::PullRequest { base, head } => {
                env.insert("TABA_REVIEW_MODE".to_owned(), "pull-request".to_owned());
                env.insert("TABA_DIFF_BASE".to_owned(), base.clone());
                env.insert("TABA_DIFF_HEAD".to_owned(), head.clone());
            }
        }
        env
    }
}

/// Progress events emitted during a review. The TUI drains these from a
/// worker thread; the CLI logs them when verbose.
#[derive(Debug, Clone)]
pub enum ReviewEvent {
    /// The pipeline accepted the input; `files`/`hunks` describe the scope.
    Started { files: usize, hunks: usize },
    /// Repository context building (toolchains, hunk expansion) started.
    ContextStarted,
    /// Repository context building finished.
    ContextFinished {
        expanded_files: usize,
        truncated_files: usize,
    },
    /// A specialist agent started.
    AgentStarted { agent: String },
    /// Live token usage for one completed LLM round of an agent;
    /// emitted as soon as the round returns, before the agent itself
    /// finishes, so monitors can update while the agent is running.
    AgentUsage {
        agent: String,
        prompt_tokens: Option<u64>,
        completion_tokens: Option<u64>,
    },
    /// Live streaming progress for an in-flight LLM round: cumulative
    /// answer and reasoning characters received so far. Emitted (throttled)
    /// once deltas start arriving, proving the model is answering.
    AgentStreaming {
        agent: String,
        content_chars: usize,
        reasoning_chars: usize,
    },
    /// An agent's LLM round failed and will be retried; emitted before
    /// the backoff sleep so monitors can show retry progress.
    AgentRetrying {
        agent: String,
        attempt: u32,
        error: String,
    },
    /// A specialist executed a skill script requested by the model via
    /// a tool call.
    AgentToolCall {
        agent: String,
        tool: String,
        args: String,
    },
    /// A preflight script (`[agents.<id>] preflight`) started running
    /// before the agent's first LLM round.
    PreflightStarted {
        agent: String,
        script: String,
    },
    /// A preflight script finished; `ok` is true when it exited zero
    /// within its time budget, and `result` is the one-line
    /// distillation of its output. The full output is injected into
    /// the agent's context, not carried in the event.
    PreflightFinished {
        agent: String,
        script: String,
        ok: bool,
        seconds: u64,
        result: String,
    },
    /// A specialist agent finished; counts are post-validation, and
    /// token usage is the cumulative total across all of its rounds.
    AgentFinished {
        agent: String,
        findings: usize,
        questions: usize,
        prompt_tokens: Option<u64>,
        completion_tokens: Option<u64>,
        latency_ms: Option<u64>,
        attempts: u32,
    },
    /// The synthesizer started.
    SynthesisStarted,
    /// The synthesizer finished; counts are post-validation, and token
    /// usage is the cumulative total across all of its rounds.
    SynthesisFinished {
        findings: usize,
        questions: usize,
        prompt_tokens: Option<u64>,
        completion_tokens: Option<u64>,
        latency_ms: Option<u64>,
        attempts: u32,
    },
    /// The final report is ready.
    Finished { report: Report },
    /// The review failed; the error text is included.
    Failed { error: String },
}

/// Result of a completed review: the report plus the run manifest.
#[derive(Debug, Clone)]
pub struct ReviewOutcome {
    pub report: Report,
    pub manifest: Manifest,
}

/// Default keyring account (user) name when none is configured.
const DEFAULT_KEYRING_ACCOUNT: &str = "api_key";

/// In-process cache of the last successful keyring lookup: reading a
/// keyring entry can prompt the user for authorization (macOS Keychain),
/// so the key is fetched at most once per process run.
static KEYRING_CACHE: std::sync::OnceLock<(String, String, String)> = std::sync::OnceLock::new();

/// Resolve the API key: the environment variable named by
/// `provider.api_key_env` wins when set; otherwise the system keyring
/// entry named by `provider.api_key_keyring` (service) and
/// `provider.api_key_keyring_account` (account, default `"api_key"`)
/// is read. An unset or empty key on every configured source is a
/// configuration error. Keyring results are cached in-process so the
/// user is prompted for keychain authorization at most once.
fn resolve_api_key(config: &Config) -> anyhow::Result<Option<String>> {
    let mut env_missing: Option<&String> = None;
    if let Some(var) = &config.api_key_env {
        match std::env::var(var) {
            Ok(key) if !key.is_empty() => return Ok(Some(key)),
            Ok(_) => anyhow::bail!("API key environment variable {var} is empty"),
            Err(_) => env_missing = Some(var),
        }
    }
    if let Some(service) = &config.api_key_keyring {
        let account = config
            .api_key_keyring_account
            .as_deref()
            .unwrap_or(DEFAULT_KEYRING_ACCOUNT);
        if let Some((cached_service, cached_account, key)) = KEYRING_CACHE.get()
            && cached_service == service
            && cached_account == account
        {
            return Ok(Some(key.clone()));
        }
        let entry = keyring::Entry::new(service, account).map_err(|e| {
            anyhow::anyhow!("could not open system keyring entry {service}/{account}: {e}")
        })?;
        let key = entry.get_password().map_err(|e| {
            if let Some(var) = env_missing {
                anyhow::anyhow!(
                    "API key environment variable {var} is not set and the system keyring \
                     entry {service}/{account} could not be read: {e}"
                )
            } else {
                anyhow::anyhow!(
                    "could not read API key from system keyring entry {service}/{account}: {e}"
                )
            }
        })?;
        if key.is_empty() {
            anyhow::bail!("API key in system keyring entry {service}/{account} is empty");
        }
        let _ = KEYRING_CACHE.set((service.clone(), account.to_owned(), key.clone()));
        return Ok(Some(key));
    }
    if let Some(var) = env_missing {
        anyhow::bail!("API key environment variable {var} is not set");
    }
    Ok(None)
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
    // No model configured: the request omits the `model` field and the
    // provider uses its default.
    let model = config.specialist_model.clone();
    let api_key = resolve_api_key(config)?;
    let llm_config = LlmConfig {
        base_url: base_url.clone(),
        model,
        temperature: 0.0,
        max_output_tokens: config
            .limits
            .max_output_tokens
            .and_then(normalize_output_cap),
        reasoning_effort: config.reasoning_effort.clone(),
        json_mode: config.json_mode,
        stream: true,
        tools: None,
        timeout: Duration::from_secs(config.limits.request_timeout_secs),
        max_retries: config.limits.max_retries,
        retry_base_delay: Duration::from_millis(config.limits.retry_base_delay_ms),
    };
    Ok((llm_config, api_key))
}

/// Map a configured output-token cap to the wire value: `0` disables
/// the cap (TOML has no null), any other value is passed through.
fn normalize_output_cap(cap: u32) -> Option<u32> {
    match cap {
        0 => None,
        cap => Some(cap),
    }
}

/// Per-agent LLM config: the resolved provider config with the agent's
/// `[agents.<id>]` model, output-cap, and reasoning-effort overrides
/// applied. Agents without overrides keep the global values.
fn specialist_config(config: &Config, base: &LlmConfig, agent_id: &str) -> LlmConfig {
    let mut llm_config = base.clone();
    if let Some(model) = config.agents.get(agent_id).and_then(|a| a.model.clone()) {
        llm_config.model = Some(model);
    }
    if let Some(cap) = config
        .agents
        .get(agent_id)
        .and_then(|a| a.max_output_tokens)
    {
        llm_config.max_output_tokens = normalize_output_cap(cap);
    }
    if let Some(effort) = config
        .agents
        .get(agent_id)
        .and_then(|a| a.reasoning_effort.clone())
    {
        llm_config.reasoning_effort = Some(effort);
    }
    llm_config
}

/// Run a full review over the default HTTP transport, selecting agents
/// from configuration and the request's agent subset. Failures are
/// reported as [`ReviewEvent::Failed`] before being returned.
pub fn run_review(
    request: &ReviewRequest,
    events: Option<&Sender<ReviewEvent>>,
) -> anyhow::Result<ReviewOutcome> {
    emit_failure(events, run_review_default(request, events))
}

fn run_review_default(
    request: &ReviewRequest,
    events: Option<&Sender<ReviewEvent>>,
) -> anyhow::Result<ReviewOutcome> {
    let (llm_config, api_key) = resolve_provider(&request.config)?;

    let selection = registry()
        .into_iter()
        .filter(|def| {
            request
                .config
                .agents
                .get(def.id)
                .and_then(|agent| agent.enabled)
                .unwrap_or(true)
        })
        .filter(|def| {
            request
                .agents
                .as_ref()
                .map_or(true, |selected| selected.iter().any(|id| id == def.id))
        })
        .collect::<Vec<_>>();
    if selection.is_empty() {
        anyhow::bail!("no agents selected for this review");
    }


    let mut clients: BTreeMap<String, LlmClient> = BTreeMap::new();
    for def in &selection {
        let config = specialist_config(&request.config, &llm_config, def.id);
        clients.insert(def.id.to_owned(), LlmClient::new(config, api_key.clone())?);
    }
    let mut synth_config = llm_config.clone();
    synth_config.model = request
        .config
        .synthesizer_model
        .clone()
        .or(llm_config.model.clone());
    clients.insert(
        synthesis::SYNTHESIZER_ID.to_owned(),
        LlmClient::new(synth_config, api_key.clone())?,
    );

    let mut outcome = run_review_with_clients(request, clients, events)?;
    outcome.manifest.provider.api_key_used = api_key.is_some();
    Ok(outcome)
}

/// Run a full review over injected per-agent clients (tests, embedders).
/// The specialist set is the registry restricted to the client map's
/// keys; a `synthesizer` client must be present. Runs specialists with
/// bounded concurrency, pre-merges findings, synthesizes, and validates.
/// Failures are reported as [`ReviewEvent::Failed`] before being returned.
pub fn run_review_with_clients(
    request: &ReviewRequest,
    clients: BTreeMap<String, LlmClient>,
    events: Option<&Sender<ReviewEvent>>,
) -> anyhow::Result<ReviewOutcome> {
    emit_failure(
        events,
        run_review_with_clients_inner(request, clients, events),
    )
}

fn emit_failure(
    events: Option<&Sender<ReviewEvent>>,
    result: anyhow::Result<ReviewOutcome>,
) -> anyhow::Result<ReviewOutcome> {
    if let (Err(err), Some(tx)) = (&result, events) {
        let _ = tx.send(ReviewEvent::Failed {
            error: format!("{err:#}"),
        });
    }
    result
}

fn run_review_with_clients_inner(
    request: &ReviewRequest,
    clients: BTreeMap<String, LlmClient>,
    events: Option<&Sender<ReviewEvent>>,
) -> anyhow::Result<ReviewOutcome> {
    let files = parse_unified_diff(&request.diff_text)
        .map_err(|e| anyhow::anyhow!("diff parse error: {e}"))?;
    let files = std::sync::Arc::new(files);
    let hunks: usize = files.iter().map(|f| f.hunks.len()).sum();
    let changed: usize = files.iter().map(FileDiff::changed_line_count).sum();

    if let Some(tx) = events {
        tx.send(ReviewEvent::Started {
            files: files.len(),
            hunks,
        })?;
    }

    // Repository context: toolchain detection, triage notes, and hunk
    // expansion within the token budget (never truncating the diff).
    if let Some(tx) = events {
        tx.send(ReviewEvent::ContextStarted)?;
    }
    let context = context::RepoContext::build(
        &request.repository,
        &files,
        request.config.limits.context_expansion_lines,
        request.config.limits.max_diff_tokens.unwrap_or(60_000) as usize,
        request.diff_text.len(),
    );
    if let Some(tx) = events {
        tx.send(ReviewEvent::ContextFinished {
            expanded_files: context.expansion.len(),
            truncated_files: context.truncated.len(),
        })?;
    }

    let synth_client = clients
        .get(synthesis::SYNTHESIZER_ID)
        .ok_or_else(|| anyhow::anyhow!("no synthesizer client provided"))?;

    let mut defs: Vec<AgentDefinition> = registry()
        .into_iter()
        .filter(|def| clients.contains_key(def.id))
        .collect();
    if defs.is_empty() {
        anyhow::bail!("no specialist clients provided");
    }

    // Bind skills: a configured `[agents.<id>] skill` replaces the
    // agent's system prompt and contributes its scripts as tools.
    // Unknown names fail loudly before any request is sent.
    let skills = skills::load_skills(&request.config.skills.directories)?;
    let preflight_timeout =
        std::time::Duration::from_secs(request.config.limits.preflight_timeout_secs);
    for def in &mut defs {
        let agent_config = request.config.agents.get(def.id);
        // Config caps override the registry default; the key is only
        // applied when set ([agents.<id>] max_findings > default 10).
        if let Some(max) = agent_config.and_then(|agent| agent.max_findings) {
            def.max_findings = max;
        }
        let preflight_entries = agent_config
            .map(|agent| agent.preflight.entries_for(&request.mode))
            .unwrap_or_default();
        let Some(skill_name) = agent_config.and_then(|agent| agent.skill.clone()) else {
            if !preflight_entries.is_empty() {
                anyhow::bail!(
                    "agent {}: preflight requires a bound skill (set [agents.{}] skill)",
                    def.id,
                    def.id
                );
            }
            continue;
        };
        let skill = skills
            .iter()
            .find(|skill| skill.name == skill_name)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "agent {}: skill '{skill_name}' not found in configured skill directories",
                    def.id
                )
            })?;
        def.system_prompt = skill.instructions.clone();
        def.scripts = skill.scripts.clone();
        // Preflight entries resolve against the bound skill's scripts;
        // unknown or path-shaped names fail loudly before any request.
        def.preflight = preflight_entries
            .iter()
            .map(|entry| skill.resolve_preflight(entry, preflight_timeout))
            .collect::<anyhow::Result<Vec<_>>>()?;
    }

    // Skill scripts (preflight and tools) run with the review's mode
    // and diff facts in their environment.
    let diff_guard = DiffFileGuard::write(&request.diff_text)?;
    let script_env = std::sync::Arc::new(request.mode.script_env(diff_guard.path()));

    // Fan out with bounded concurrency; aggregate in registry order.
    let semaphore = agents::Semaphore::new(request.config.limits.max_concurrency);
    let (result_tx, result_rx) =
        std::sync::mpsc::channel::<(String, anyhow::Result<AgentRunOutcome>)>();
    std::thread::scope(|scope| {
        for def in &defs {
            let client = clients
                .get(def.id)
                .expect("client checked for every definition");
            let semaphore = &semaphore;
            let result_tx = result_tx.clone();
            let files = std::sync::Arc::clone(&files);
            let context = std::sync::Arc::new(context.clone());
            let script_env = std::sync::Arc::clone(&script_env);
            scope.spawn(move || {
                semaphore.acquire();
                let outcome = agents::run_specialist(
                    def,
                    client,
                    &request.diff_text,
                    &files,
                    &context,
                    &script_env,
                    events,
                );
                semaphore.release();
                let _ = result_tx.send((def.id.to_owned(), outcome));
            });
        }
    });
    drop(result_tx);
    let mut results: BTreeMap<String, anyhow::Result<AgentRunOutcome>> = result_rx.iter().collect();

    let mut findings: Vec<Finding> = Vec::new();
    let mut questions: Vec<Question> = Vec::new();
    let mut agent_stats: Vec<AgentStats> = Vec::new();
    for def in &defs {
        match results.remove(def.id).expect("result for every agent") {
            Ok(outcome) => {
                findings.extend(outcome.findings);
                questions.extend(outcome.questions);
                agent_stats.push(outcome.stats);
            }
            Err(err) => return Err(anyhow::anyhow!("agent {} failed: {err}", def.id)),
        }
    }

    let mut merged = synthesis::pre_merge(findings);
    let synthesis_outcome = synthesis::run_synthesis(
        synth_client,
        &merged,
        &files,
        &context,
        &mut questions,
        events,
    )?;
    merged.clear();
    agent_stats.push(synthesis_outcome.stats.clone());

    let mut report = Report::empty_with_scope(files.len(), hunks, changed, &request.repository);
    report.findings = synthesis_outcome.findings;
    report.questions = questions;
    report.verdict = ReviewVerdict::from_report(report.findings.len(), report.questions.len());
    report.summary = if synthesis_outcome.summary.trim().is_empty() {
        format!(
            "Reviewed {} file(s) and {hunks} hunk(s); {} finding(s), {} question(s).",
            files.len(),
            report.findings.len(),
            report.questions.len()
        )
    } else {
        synthesis_outcome.summary
    };
    report.checks_not_performed.clear();
    report
        .checks_not_performed
        .push("Repository contents were not inspected (diff-only review).".to_owned());
    for check in context.checks_not_performed() {
        report.checks_not_performed.push(check);
    }
    for def in registry() {
        if !defs.iter().any(|d| d.id == def.id) {
            report
                .checks_not_performed
                .push(format!("Agent `{}` did not run in this review.", def.id));
        }
    }
    let mut models: Vec<String> = agent_stats.iter().map(|s| s.model.clone()).collect();
    models.sort();
    models.dedup();
    report.metadata.model = models.join(", ");
    if let Some(source) = &request.config.source {
        report.metadata.config_source = Some(source.display().to_string());
    }
    report.usage = aggregate_usage(&agent_stats, &request.config.pricing);

    let mut manifest = Manifest::new(ProviderSummary {
        base_url: synth_client.config().base_url.clone(),
        model: synth_client
            .config()
            .model
            .clone()
            .unwrap_or_else(|| agents::DEFAULT_MODEL_LABEL.to_owned()),
        api_key_used: false,
    });
    manifest.context = Some(manifest::ContextSummary {
        toolchains: context
            .toolchains
            .iter()
            .map(|t| t.as_str().to_owned())
            .collect(),
        expanded_files: context.expansion.len(),
        truncated_files: context.truncated.len() + usize::from(context.budget_exceeded),
    });
    for stats in agent_stats {
        manifest.record(stats);
    }

    if let Some(tx) = events {
        tx.send(ReviewEvent::Finished {
            report: report.clone(),
        })?;
    }
    Ok(ReviewOutcome { report, manifest })
}

/// Aggregate per-agent stats into per-model usage rows, sorted by model
/// name. `total_ms` is the total real time: the span from the earliest
/// round start to the latest round end across all agents on the model,
/// so concurrently running agents are not double-counted. The mean
/// tok/s divides total completion tokens by that real time. Cost is
/// estimated when the configuration prices the model.
fn aggregate_usage(stats: &[AgentStats], pricing: &config::Pricing) -> Vec<ModelUsage> {
    use std::collections::BTreeMap;

    #[derive(Default)]
    struct Totals {
        agents: Vec<String>,
        rounds: u32,
        attempts: u32,
        prompt_tokens: u64,
        completion_tokens: u64,
        wall_started_ms: Option<u64>,
        wall_ended_ms: Option<u64>,
    }

    let mut by_model: BTreeMap<String, Totals> = BTreeMap::new();
    for stat in stats {
        let entry = by_model.entry(stat.model.clone()).or_default();
        if !entry.agents.contains(&stat.id) {
            entry.agents.push(stat.id.clone());
        }
        entry.rounds += stat.rounds;
        entry.attempts += stat.attempts;
        entry.prompt_tokens += stat.prompt_tokens.unwrap_or(0);
        entry.completion_tokens += stat.completion_tokens.unwrap_or(0);
        entry.wall_started_ms = Some(
            entry
                .wall_started_ms
                .unwrap_or(u64::MAX)
                .min(stat.wall_started_ms.unwrap_or(u64::MAX)),
        );
        entry.wall_ended_ms = Some(
            entry
                .wall_ended_ms
                .unwrap_or(0)
                .max(stat.wall_ended_ms.unwrap_or(0)),
        );
    }

    by_model
        .into_iter()
        .map(|(model, totals)| {
            let total_ms = match (totals.wall_started_ms, totals.wall_ended_ms) {
                (Some(start), Some(end)) if end >= start && start != u64::MAX => end - start,
                _ => 0,
            };
            let seconds = total_ms as f64 / 1000.0;
            ModelUsage {
                cost_usd: pricing.get(&model).map(|price| {
                    totals.prompt_tokens as f64 / 1_000_000.0 * price.input.unwrap_or(0.0)
                        + totals.completion_tokens as f64 / 1_000_000.0
                            * price.output.unwrap_or(0.0)
                }),
                tokens_per_second: (total_ms > 0)
                    .then(|| totals.completion_tokens as f64 / seconds),
                model,
                agents: totals.agents,
                rounds: totals.rounds,
                attempts: totals.attempts,
                prompt_tokens: totals.prompt_tokens,
                completion_tokens: totals.completion_tokens,
                total_ms,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> String {
        let path = format!("{}/tests/fixtures/{}", env!("CARGO_MANIFEST_DIR"), name);
        std::fs::read_to_string(path).expect("fixture readable")
    }

    fn request() -> ReviewRequest {
        ReviewRequest {
            diff_text: fixture("valid.diff"),
            repository: PathBuf::from(env!("CARGO_MANIFEST_DIR")),
            config: Config::default(),
            agents: None,
            mode: ReviewMode::Local,
        }
    }

    #[test]
    fn run_review_rejects_malformed_diff() {
        let mut request = request();
        request.diff_text = fixture("malformed.diff");
        assert!(run_review(&request, None).is_err());
    }

    #[test]
    fn provider_resolution_requires_base_url_and_model() {
        let err = resolve_provider(&Config::default()).unwrap_err();
        assert!(err.to_string().contains("base URL"));

        let mut config = Config::default();
        config.base_url = Some("http://localhost:1/v1".into());
        // No model configured: the provider's default model is used.
        let (llm, key) = resolve_provider(&config).unwrap();
        assert_eq!(llm.model, None);
        assert!(key.is_none());
        assert_eq!(llm.retry_base_delay, Duration::from_millis(500));

        config.specialist_model = Some("m".into());
        let (llm, _) = resolve_provider(&config).unwrap();
        assert_eq!(llm.model.as_deref(), Some("m"));
    }

    #[test]
    fn provider_resolution_applies_output_cap_with_zero_unlimited() {
        let mut config = Config {
            base_url: Some("http://localhost:1/v1".into()),
            ..Config::default()
        };
        // Default: 16,384 from LimitsConfig::default.
        let (llm, _) = resolve_provider(&config).unwrap();
        assert_eq!(llm.max_output_tokens, Some(16_384));

        // Explicit override passes through.
        config.limits.max_output_tokens = Some(1234);
        let (llm, _) = resolve_provider(&config).unwrap();
        assert_eq!(llm.max_output_tokens, Some(1234));

        // 0 disables the cap.
        config.limits.max_output_tokens = Some(0);
        let (llm, _) = resolve_provider(&config).unwrap();
        assert_eq!(llm.max_output_tokens, None);
    }

    #[test]
    fn specialist_config_applies_per_agent_overrides() {
        let mut config = Config {
            base_url: Some("http://localhost:1/v1".into()),
            ..Config::default()
        };
        config.reasoning_effort = Some("medium".into()); // global default
        config.limits.max_output_tokens = Some(1234);
        config.agents.insert(
            "correctness".to_owned(),
            config::AgentConfig {
                model: Some("agent-model".into()),
                max_output_tokens: Some(999),
                reasoning_effort: Some("high".into()),
                ..Default::default()
            },
        );
        config.agents.insert(
            "performance".to_owned(),
            config::AgentConfig {
                max_output_tokens: Some(0), // disables the cap
                ..Default::default()
            },
        );

        let (base, _) = resolve_provider(&config).unwrap();
        let correctness = specialist_config(&config, &base, "correctness");
        assert_eq!(correctness.model.as_deref(), Some("agent-model"));
        assert_eq!(correctness.max_output_tokens, Some(999));
        assert_eq!(correctness.reasoning_effort.as_deref(), Some("high"));

        let performance = specialist_config(&config, &base, "performance");
        assert_eq!(performance.max_output_tokens, None);
        // No per-agent effort: the global default applies.
        assert_eq!(performance.reasoning_effort.as_deref(), Some("medium"));

        let security = specialist_config(&config, &base, "security");
        assert_eq!(security.max_output_tokens, Some(1234));
        assert_eq!(security.reasoning_effort.as_deref(), Some("medium"));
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

    #[test]
    fn provider_resolution_reports_keyring_failures() {
        let mut config = Config::default();
        config.base_url = Some("http://localhost:1/v1".into());
        config.specialist_model = Some("m".into());
        config.api_key_keyring = Some("reviewer-test-missing-service".into());
        let err = resolve_provider(&config).unwrap_err();
        assert!(err.to_string().contains("keyring"));

        // An empty service name cannot be opened at all.
        config.api_key_keyring = Some(String::new());
        let err = resolve_provider(&config).unwrap_err();
        assert!(err.to_string().contains("keyring"));
    }

    #[test]
    fn provider_resolution_prefers_env_over_keyring() {
        let mut config = Config::default();
        config.base_url = Some("http://localhost:1/v1".into());
        config.specialist_model = Some("m".into());
        config.api_key_env = Some("PATH".into()); // always set and non-empty
        config.api_key_keyring = Some("reviewer-test-missing-service".into());
        let (_, key) = resolve_provider(&config).unwrap();
        assert!(key.is_some());
    }

    #[test]
    fn registry_has_six_angles() {
        let ids: Vec<&str> = registry().iter().map(|d| d.id).collect();
        assert_eq!(
            ids,
            vec![
                "correctness",
                "security",
                "tests",
                "api-compat",
                "performance",
                "maintainability"
            ]
        );
    }

    #[test]
    fn missing_synthesizer_client_is_rejected() {
        let transport = crate::tests_support::scripted_transport(vec![]);
        let mut clients = BTreeMap::new();
        clients.insert(
            "correctness".to_owned(),
            LlmClient::with_transport(LlmConfig::new("http://x", "m"), Box::new(transport)),
        );
        let err = run_review_with_clients(&request(), clients, None).unwrap_err();
        assert!(err.to_string().contains("no synthesizer client"));
    }
}

/// Test-support helpers shared between unit and integration tests.
#[cfg(any(test, doc))]
pub mod tests_support {
    use crate::llm::{LlmError, Transport};

    /// Minimal scripted transport for unit tests.
    pub struct UnitTransport {
        pub steps: std::sync::Mutex<Vec<Result<String, LlmError>>>,
    }

    impl Transport for UnitTransport {
        fn send(&self, _url: &str, _body: &str) -> Result<String, LlmError> {
            self.steps
                .lock()
                .unwrap()
                .pop()
                .unwrap_or_else(|| Err(LlmError::Network("script exhausted".into())))
        }
    }

    pub fn scripted_transport(steps: Vec<Result<String, LlmError>>) -> UnitTransport {
        let mut steps = steps;
        steps.reverse();
        UnitTransport {
            steps: std::sync::Mutex::new(steps),
        }
    }
}
