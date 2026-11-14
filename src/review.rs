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
use reviewer::{
    self, Config as ReviewerConfig, Finding, Question, ReviewEvent, ReviewRequest, Severity,
};

use crate::{App, Modal, Pane, PrData};

pub const FINDINGS_MODAL_PREFIX: &str = "Review findings";
pub const PROGRESS_MODAL_PREFIX: &str = "Review in progress";
pub const FAILURE_MODAL_PREFIX: &str = "Review diagnostics";
pub const CONFIRM_RERUN_MODAL_PREFIX: &str = "Cached review";
pub const REVIEW_COMPARISON_MODAL_PREFIX: &str = "Review comparison";
const REPORT_FILE_NAME: &str = "code-review-report.md";
const DIAGNOSTICS_FILE_NAME: &str = "code-review-diagnostics.md";
/// Key under which the synthesizer reports live token usage.
const SYNTHESIZER_KEY: &str = "synthesizer";
/// Cached review results live under this directory in `$HOME`.
const CACHE_DIR: &str = ".cache/code-reviewer";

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
    /// Overall action the finished review asks for.
    pub verdict: Option<reviewer::ReviewVerdict>,
    /// LLM usage per model, from the final report.
    pub usage: Vec<reviewer::ModelUsage>,
    pub report_markdown: String,
    /// Machine-readable JSON of the finished report (`render_json`).
    pub report_json: String,
    /// Selected entry (finding or question) in the results modal.
    pub findings_selection: usize,
    /// Whether the results modal shows the selected entry's detail
    /// instead of the list.
    pub detail_open: bool,
    /// Where the last report save wrote, for the status line.
    pub saved_to: Option<String>,
    /// True when the shown results were restored from the local cache
    /// rather than produced by this run.
    pub from_cache: bool,
    /// True when the shown results were imported from a shared report
    /// file rather than produced by this run.
    pub imported: bool,
    /// Cache key of the running review; used to persist the report.
    cache_key: Option<String>,
    /// The cached report a confirmed re-review replaces; drives the
    /// differences highlighted after the new review finishes.
    previous_report: Option<reviewer::Report>,
    /// Sanitized request/config context captured for a failed review.
    diagnostic_context: Option<String>,
    /// Full failure report, excluding prompts, diffs, and credential values.
    diagnostic_report: Option<String>,
    diagnostic_saved_to: Option<String>,
    started_at: Option<Instant>,
    agent_counts: BTreeMap<String, AgentProgress>,
    /// Agents currently running, in start order.
    agents_running: Vec<String>,
    /// When each running agent started, for elapsed-time display.
    agent_starts: BTreeMap<String, Instant>,
    /// Live cumulative token usage per agent, updated after each LLM
    /// round while the agent is still running.
    agent_live_tokens: BTreeMap<String, (u64, u64)>,
    /// Latest streaming progress per running agent: (content_chars, reasoning_chars).
    agent_streaming: BTreeMap<String, (usize, usize)>,
    /// When streaming deltas first arrived per agent, for tok/s display.
    agent_stream_started: BTreeMap<String, Instant>,
    /// Last retry of each running agent: (failed attempt, error).
    agent_retries: BTreeMap<String, (u32, String)>,
    /// Skill scripts executed per agent via model tool calls.
    agent_tool_calls: BTreeMap<String, u32>,
    /// Preflight script currently running: (agent: script, started).
    preflight_running: Option<(String, Instant)>,
    /// Finished preflight scripts: (agent: script, ok, seconds, result).
    preflight_done: Vec<(String, bool, u64, String)>,
    /// Agents whose current LLM round has returned and whose output is
    /// being validated/repaired. Distinguishes "waiting on the model"
    /// from "checking output" on the running line.
    agent_round_done: BTreeMap<String, ()>,
    /// Agents enabled for this review (disabled angles are hidden).
    enabled_agents: Vec<String>,
    /// Scope size reported by `ReviewEvent::Started`.
    scope_files: usize,
    scope_hunks: usize,
    /// Repository-context build phase.
    context_running: bool,
    context_stats: Option<(usize, usize)>,
    /// Whether the synthesizer is running.
    synthesis_running: bool,
    /// When the synthesizer started, for elapsed-time display.
    synthesis_started_at: Option<Instant>,
    /// Synthesizer results once it finishes.
    synthesis_progress: AgentProgress,
}

/// Per-agent progress: findings/questions plus token usage and timing.
#[derive(Default, Clone, Copy)]
struct AgentProgress {
    findings: usize,
    questions: usize,
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
    latency_ms: Option<u64>,
    attempts: u32,
}

impl ReviewState {
    fn begin(
        &mut self,
        scope: String,
        enabled_agents: Vec<String>,
        cache_key: Option<String>,
        receiver: Receiver<ReviewEvent>,
    ) {
        self.receiver = Some(receiver);
        self.scope = scope;
        self.status = ReviewStatus::Running;
        self.from_cache = false;
        self.imported = false;
        self.cache_key = cache_key;
        self.previous_report = None;
        self.questions.clear();
        self.summary.clear();
        self.usage.clear();
        self.report_markdown.clear();
        self.report_json.clear();
        self.detail_open = false;
        self.saved_to = None;
        self.diagnostic_context = None;
        self.diagnostic_report = None;
        self.diagnostic_saved_to = None;
        self.started_at = Some(Instant::now());
        self.agent_counts.clear();
        self.agents_running.clear();
        self.agent_starts.clear();
        self.agent_live_tokens.clear();
        self.agent_streaming.clear();
        self.agent_stream_started.clear();
        self.agent_round_done.clear();
        self.agent_tool_calls.clear();
        self.preflight_running = None;
        self.preflight_done.clear();
        self.enabled_agents = enabled_agents;
        self.scope_files = 0;
        self.scope_hunks = 0;
        self.context_running = false;
        self.context_stats = None;
        self.synthesis_running = false;
        self.synthesis_started_at = None;
        self.synthesis_progress = AgentProgress::default();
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
                        ReviewEvent::Started { files, hunks } => {
                            self.scope_files = *files;
                            self.scope_hunks = *hunks;
                        }
                        ReviewEvent::ContextStarted => {
                            self.context_running = true;
                        }
                        ReviewEvent::ContextFinished {
                            expanded_files,
                            truncated_files,
                        } => {
                            self.context_running = false;
                            self.context_stats = Some((*expanded_files, *truncated_files));
                        }
                        ReviewEvent::AgentStarted { agent } => {
                            if !self.agents_running.contains(agent) {
                                self.agents_running.push(agent.clone());
                            }
                            self.agent_starts.insert(agent.clone(), Instant::now());
                            self.agent_round_done.remove(agent);
                        }
                        ReviewEvent::AgentRetrying {
                            agent,
                            attempt,
                            error,
                        } => {
                            self.agent_retries
                                .insert(agent.clone(), (*attempt, error.clone()));
                            // A retry means a new request is in flight.
                            self.agent_round_done.remove(agent);
                            self.agent_streaming.remove(agent);
                            self.agent_stream_started.remove(agent);
                        }
                        ReviewEvent::AgentToolCall { agent, .. } => {
                            *self.agent_tool_calls.entry(agent.clone()).or_insert(0) += 1;
                            // A tool round means a new request is in flight.
                            self.agent_round_done.remove(agent);
                            self.agent_streaming.remove(agent);
                            self.agent_stream_started.remove(agent);
                        }
                        ReviewEvent::PreflightStarted { agent, script } => {
                            self.preflight_running =
                                Some((format!("{agent}: {script}"), Instant::now()));
                        }
                        ReviewEvent::PreflightFinished {
                            agent,
                            script,
                            ok,
                            seconds,
                            result,
                        } => {
                            self.preflight_running = None;
                            self.preflight_done.push((
                                format!("{agent}: {script}"),
                                *ok,
                                *seconds,
                                result.clone(),
                            ));
                        }
                        ReviewEvent::AgentStreaming {
                            agent,
                            content_chars,
                            reasoning_chars,
                        } => {
                            self.agent_streaming
                                .insert(agent.clone(), (*content_chars, *reasoning_chars));
                            self.agent_stream_started
                                .entry(agent.clone())
                                .or_insert_with(Instant::now);
                        }
                        ReviewEvent::AgentUsage {
                            agent,
                            prompt_tokens,
                            completion_tokens,
                        } => {
                            // A round succeeded: any retry state is stale.
                            self.agent_retries.remove(agent);
                            self.agent_round_done.insert(agent.clone(), ());
                            self.agent_streaming.remove(agent);
                            self.agent_stream_started.remove(agent);
                            if let (Some(prompt), Some(completion)) =
                                (*prompt_tokens, *completion_tokens)
                            {
                                let entry = self
                                    .agent_live_tokens
                                    .entry(agent.clone())
                                    .or_insert((0, 0));
                                entry.0 += prompt;
                                entry.1 += completion;
                            }
                        }
                        ReviewEvent::AgentFinished {
                            agent,
                            findings,
                            questions,
                            prompt_tokens,
                            completion_tokens,
                            latency_ms,
                            attempts,
                        } => {
                            self.agents_running.retain(|id| id != agent);
                            self.agent_starts.remove(agent);
                            self.agent_live_tokens.remove(agent);
                            self.agent_retries.remove(agent);
                            self.agent_round_done.remove(agent);
                            self.agent_tool_calls.remove(agent);
                            self.agent_streaming.remove(agent);
                            self.agent_counts.insert(
                                agent.clone(),
                                AgentProgress {
                                    findings: *findings,
                                    questions: *questions,
                                    prompt_tokens: *prompt_tokens,
                                    completion_tokens: *completion_tokens,
                                    latency_ms: *latency_ms,
                                    attempts: *attempts,
                                },
                            );
                        }
                        ReviewEvent::SynthesisStarted => {
                            self.synthesis_running = true;
                            self.synthesis_started_at = Some(Instant::now());
                        }
                        ReviewEvent::SynthesisFinished {
                            findings,
                            questions,
                            prompt_tokens,
                            completion_tokens,
                            latency_ms,
                            attempts,
                        } => {
                            self.synthesis_running = false;
                            self.synthesis_started_at = None;
                            self.agent_live_tokens.remove(SYNTHESIZER_KEY);
                            self.agent_retries.remove(SYNTHESIZER_KEY);
                            self.agent_round_done.remove(SYNTHESIZER_KEY);
                            self.agent_streaming.remove(SYNTHESIZER_KEY);
                            self.agent_stream_started.remove(SYNTHESIZER_KEY);
                            self.synthesis_progress = AgentProgress {
                                findings: *findings,
                                questions: *questions,
                                prompt_tokens: *prompt_tokens,
                                completion_tokens: *completion_tokens,
                                latency_ms: *latency_ms,
                                attempts: *attempts,
                            };
                        }
                        ReviewEvent::Finished { report } => {
                            let report = report.clone();
                            self.restore_finished(report.clone(), report.render_markdown());
                            // When this run replaces a cached review,
                            // keep the old report for the comparison.
                            if self.previous_report.is_none()
                                && let Some(key) = self.cache_key.clone()
                                && let Some((previous, _)) = load_review_cache(&key)
                            {
                                self.previous_report = Some(previous);
                            }
                            // Best-effort persistence for future sessions.
                            if let Some(key) = self.cache_key.clone() {
                                save_review_cache(&key, &report, &self.report_markdown);
                            }
                            self.receiver = None;
                        }
                        ReviewEvent::Failed { error } => {
                            self.status = ReviewStatus::Failed(error.clone());
                            self.receiver = None;
                        }
                    }
                    if matches!(
                        event,
                        ReviewEvent::Finished { .. } | ReviewEvent::Failed { .. }
                    ) {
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

    /// Populate the finished state from a report's parts; used by both
    /// the live `Finished` event and cache restoration.
    fn restore_finished(&mut self, report: reviewer::Report, markdown: String) {
        self.report_json = report.render_json();
        self.findings = report.findings;
        self.questions = report.questions;
        self.summary = report.summary;
        self.usage = report.usage;
        self.verdict = Some(report.verdict);
        self.report_markdown = markdown;
        self.status = ReviewStatus::Finished;
    }

    /// Cancel a running review: dropping the receiver makes the worker's
    /// next event send fail, aborting the pipeline between LLM calls.
    fn cancel(&mut self) {
        if self.receiver.take().is_some() {
            self.status = ReviewStatus::Cancelled;
        }
    }

    /// Progress-modal contents: per-agent stats and pipeline state.
    /// The modal never scrolls, so the content stays compact. Disabled
    /// agents are neither queued nor listed.
    pub fn progress_message(&self) -> String {
        let elapsed = self
            .started_at
            .map_or(0, |started| started.elapsed().as_secs());
        let mut out = format!(
            "scope: {}\ndiff: {} file(s) · {} changed hunk(s)\nelapsed: {elapsed}s\n\n",
            self.scope, self.scope_files, self.scope_hunks
        );
        if self.context_running {
            out.push_str("● context          building repository context…\n\n");
        } else if let Some((expanded, truncated)) = self.context_stats {
            out.push_str(&format!(
                "✓ context          {expanded} file(s) expanded · {truncated} truncated\n\n"
            ));
        }
        if let Some((label, started)) = &self.preflight_running {
            out.push_str(&format!(
                "● preflight        {label} running ({}s)…\n\n",
                started.elapsed().as_secs()
            ));
        } else if !self.preflight_done.is_empty() {
            let parts: Vec<String> = self
                .preflight_done
                .iter()
                .map(|(label, ok, seconds, result)| {
                    let mark = if *ok { "✓ " } else { "✗ " };
                    if result.is_empty() {
                        format!("{mark}{label} ({seconds}s)")
                    } else {
                        format!("{mark}{label} ({seconds}s) — {result}")
                    }
                })
                .collect();
            out.push_str(&format!("● preflight        {}\n\n", parts.join(" · ")));
        }
        let mut total_prompt = 0;
        let mut total_completion = 0;
        let mut any_tokens = false;
        let format_tokens = |progress: &AgentProgress| -> String {
            match (progress.prompt_tokens, progress.completion_tokens) {
                (Some(prompt), Some(completion)) => {
                    format!("  · {prompt}+{completion} tok")
                }
                (Some(prompt), None) => format!("  · {prompt}+? tok"),
                (None, Some(completion)) => format!("  · ?+{completion} tok"),
                (None, None) => String::new(),
            }
        };
        let format_latency = |progress: &AgentProgress| -> String {
            let mut parts = Vec::new();
            if let Some(latency) = progress.latency_ms {
                parts.push(format!("{}.{:02}s", latency / 1000, (latency % 1000) / 10));
            }
            if progress.attempts > 1 {
                parts.push(format!("{} tries", progress.attempts));
            }
            if parts.is_empty() {
                String::new()
            } else {
                format!("  · {}", parts.join(" · "))
            }
        };
        for def in reviewer::registry()
            .into_iter()
            .filter(|def| self.agent_enabled(def.id))
        {
            let line = if let Some(progress) = self.agent_counts.get(def.id) {
                if let (Some(prompt), Some(completion)) =
                    (progress.prompt_tokens, progress.completion_tokens)
                {
                    total_prompt += prompt;
                    total_completion += completion;
                    any_tokens = true;
                }
                format!(
                    "✓ {:<15} {:>2} finding(s) · {} question(s){}{}",
                    def.id,
                    progress.findings,
                    progress.questions,
                    format_tokens(progress),
                    format_latency(progress)
                )
            } else if self.agents_running.iter().any(|id| id == def.id) {
                let running = self
                    .agent_starts
                    .get(def.id)
                    .map_or(0, |started| started.elapsed().as_secs());
                let mut line = format!("● {:<15} running… {running}s", def.id);
                let label = if self.agent_round_done.contains_key(def.id) {
                    "  · checking output…".to_owned()
                } else if let Some(stream) = self.streaming_label(def.id) {
                    stream
                } else {
                    "  · waiting for model".to_owned()
                };
                line.push_str(&label);
                if let Some((attempt, error)) = self.agent_retries.get(def.id) {
                    line.push_str(&format!("  · retrying after attempt {attempt}: {error}"));
                }
                if let Some(calls) = self.agent_tool_calls.get(def.id) {
                    line.push_str(&format!("  · {calls} tool call(s)"));
                }
                if let Some((prompt, completion)) = self.agent_live_tokens.get(def.id) {
                    line.push_str(&format!("  · {prompt}+{completion} tok"));
                }
                line
            } else {
                format!("○ {:<15} queued", def.id)
            };
            out.push_str(&line);
            out.push('\n');
        }
        let synthesizer_line: String = if self.synthesis_running {
            let running = self
                .synthesis_started_at
                .map_or(0, |started| started.elapsed().as_secs());
            let mut line = format!("● synthesizer     running… {running}s");
            let label = if self.agent_round_done.contains_key(SYNTHESIZER_KEY) {
                "  · checking output…".to_owned()
            } else if let Some(stream) = self.streaming_label(SYNTHESIZER_KEY) {
                stream
            } else {
                "  · waiting for model".to_owned()
            };
            line.push_str(&label);
            if let Some((attempt, error)) = self.agent_retries.get(SYNTHESIZER_KEY) {
                line.push_str(&format!("  · retrying after attempt {attempt}: {error}"));
            }
            if let Some((prompt, completion)) = self.agent_live_tokens.get(SYNTHESIZER_KEY) {
                line.push_str(&format!("  · {prompt}+{completion} tok"));
            }
            line.push('\n');
            line
        } else if self.status == ReviewStatus::Running {
            "○ synthesizer     queued\n".to_owned()
        } else {
            format!(
                "✓ synthesizer     done{}{}\n",
                format_tokens(&self.synthesis_progress),
                format_latency(&self.synthesis_progress)
            )
        };
        out.push_str(&synthesizer_line);
        if let (Some(prompt), Some(completion)) = (
            self.synthesis_progress.prompt_tokens,
            self.synthesis_progress.completion_tokens,
        ) {
            total_prompt += prompt;
            total_completion += completion;
            any_tokens = true;
        }
        // Live usage of agents (and the synthesizer) that are still
        // running counts toward the running total.
        for (prompt, completion) in self.agent_live_tokens.values() {
            total_prompt += prompt;
            total_completion += completion;
            any_tokens = true;
        }
        out.push('\n');
        if any_tokens {
            out.push_str(&format!(
                "tokens so far: {} ({} prompt · {} completion)\n\n",
                total_prompt + total_completion,
                total_prompt,
                total_completion
            ));
        } else {
            out.push('\n');
        }
        out.push_str("Ctrl+R cancel · Esc hide (review continues in the status line)");
        out
    }

    /// All findings and questions citing `path` at `line`, for the 🤖
    /// marker and its click modal.
    pub fn entries_at(&self, path: &str, line: Option<usize>) -> Vec<Entry<'_>> {
        let Some(line) = line else {
            return Vec::new();
        };
        let matches_path = |file: &str| {
            file == path
                || file.ends_with(&format!("/{path}"))
                || path.ends_with(&format!("/{file}"))
        };
        self.entries()
            .into_iter()
            .filter(|entry| match entry {
                Entry::Finding(finding) => {
                    matches_path(&finding.file) && finding.line as usize == line
                }
                Entry::Question(question) => {
                    question.file.as_deref().is_some_and(matches_path)
                        && question.line.is_some_and(|l| l as usize == line)
                }
            })
            .collect()
    }

    /// Whether any finding or question cites `path` (any line); drives
    /// the 🤖 marker in the files pane.
    pub fn file_has_entries(&self, path: &str) -> bool {
        let matches_path = |file: &str| {
            file == path
                || file.ends_with(&format!("/{path}"))
                || path.ends_with(&format!("/{file}"))
        };
        self.entries().into_iter().any(|entry| match entry {
            Entry::Finding(finding) => matches_path(&finding.file),
            Entry::Question(question) => question.file.as_deref().is_some_and(matches_path),
        })
    }

    /// Differences between the previous (cached) report and the current
    /// results, for the post-rerun comparison modal. Findings and
    /// questions are matched by (file, line, title, severity); anything
    /// unmatched in the new report is new, anything unmatched in the old
    /// one is gone.
    pub fn comparison_message(&self) -> Option<String> {
        let previous = self.previous_report.as_ref()?;
        let finding_key =
            |f: &Finding| format!("{}:{}:{}:{}", f.file, f.line, f.title, f.severity.as_str());
        let question_key = |q: &Question| {
            format!(
                "{}:{}:{}:question",
                q.file.as_deref().unwrap_or(""),
                q.line.unwrap_or(0),
                q.title
            )
        };

        let old_findings: Vec<String> = previous.findings.iter().map(finding_key).collect();
        let new_findings: Vec<String> = self.findings.iter().map(finding_key).collect();
        let old_questions: Vec<String> = previous.questions.iter().map(question_key).collect();
        let new_questions: Vec<String> = self.questions.iter().map(question_key).collect();

        let added_findings: Vec<&Finding> = self
            .findings
            .iter()
            .filter(|f| !old_findings.contains(&finding_key(f)))
            .collect();
        let removed_findings: Vec<&Finding> = previous
            .findings
            .iter()
            .filter(|f| !new_findings.contains(&finding_key(f)))
            .collect();
        let added_questions: Vec<&Question> = self
            .questions
            .iter()
            .filter(|q| !old_questions.contains(&question_key(q)))
            .collect();
        let removed_questions: Vec<&Question> = previous
            .questions
            .iter()
            .filter(|q| !new_questions.contains(&question_key(q)))
            .collect();

        let mut out = String::from("Changes since the previous review\n\n");
        out.push_str(&format!(
            "Findings: {} before → {} now (+{} new, -{} gone)\n",
            previous.findings.len(),
            self.findings.len(),
            added_findings.len(),
            removed_findings.len()
        ));
        out.push_str(&format!(
            "Questions: {} before → {} now (+{} new, -{} gone)\n",
            previous.questions.len(),
            self.questions.len(),
            added_questions.len(),
            removed_questions.len()
        ));

        for finding in &added_findings {
            out.push_str(&format!(
                "\n+ [{}] {} ({}:{})",
                finding.severity, finding.title, finding.file, finding.line
            ));
        }
        for finding in &removed_findings {
            out.push_str(&format!(
                "\n- [{}] {} ({}:{})",
                finding.severity, finding.title, finding.file, finding.line
            ));
        }
        for question in &added_questions {
            out.push_str(&format!(
                "\n+ [question] {} ({}:{})",
                question.title,
                question.file.as_deref().unwrap_or("?"),
                question.line.unwrap_or(0)
            ));
        }
        for question in &removed_questions {
            out.push_str(&format!(
                "\n- [question] {} ({}:{})",
                question.title,
                question.file.as_deref().unwrap_or("?"),
                question.line.unwrap_or(0)
            ));
        }

        if added_findings.is_empty()
            && removed_findings.is_empty()
            && added_questions.is_empty()
            && removed_questions.is_empty()
        {
            out.push_str("\n\nNo differences: the review results are identical.");
        }
        out.push_str("\n\nEsc close · r full results");
        Some(out)
    }

    /// Number of agent angles running in this review (disabled angles
    /// are not counted).
    fn total_agents(&self) -> usize {
        if self.enabled_agents.is_empty() {
            reviewer::registry().len()
        } else {
            self.enabled_agents.len()
        }
    }

    /// Whether an agent angle runs in this review: angles disabled
    /// through `reviewer.toml` are hidden from the monitor entirely.
    fn agent_enabled(&self, id: &str) -> bool {
        self.enabled_agents.is_empty() || self.enabled_agents.iter().any(|a| a == id)
    }

    /// Streaming label for a running agent that has received deltas:
    /// estimated tokens and rate, e.g. `thinking… 213 tok · 24 tok/s`.
    fn streaming_label(&self, agent: &str) -> Option<String> {
        let (content, reasoning) = self.agent_streaming.get(agent)?;
        let tokens = (content + reasoning) / 4;
        let started = self.agent_stream_started.get(agent)?;
        let secs = started.elapsed().as_secs_f64().max(1e-6);
        let rate = (tokens as f64 / secs).round() as u64;
        Some(format!("  · thinking… {tokens} tok · {rate} tok/s"))
    }
    /// Status-line text, or None when idle.
    /// Compact retry summary for the status line: one entry per agent
    /// currently retrying, e.g. `security retry 2 (provider returned
    /// HTTP 500)`. Only the first line of the error is kept so the
    /// status line stays one line.
    fn retry_summary(&self) -> Option<String> {
        if self.agent_retries.is_empty() {
            return None;
        }
        let parts: Vec<String> = self
            .agent_retries
            .iter()
            .map(|(agent, (attempt, error))| {
                let label = if agent == SYNTHESIZER_KEY {
                    "synthesizer"
                } else {
                    agent.as_str()
                };
                let mut reason = error.lines().next().unwrap_or("").to_owned();
                if reason.len() > 48 {
                    truncate_utf8(&mut reason, 48);
                    reason.push('…');
                }
                format!("{label} retry {attempt} ({reason})")
            })
            .collect();
        Some(format!("retrying: {}", parts.join(", ")))
    }

    /// Compact status-line segment for the current review state;
    /// key hints live on the status line's fixed suffix instead.
    pub fn status_line(&self) -> Option<String> {
        match &self.status {
            ReviewStatus::Idle => None,
            ReviewStatus::Running => {
                let total = self.total_agents();
                let done = self.agent_counts.len();
                let elapsed = self
                    .started_at
                    .map_or(0, |started| started.elapsed().as_secs());
                let mut text = format!("review running {done}/{total} · {elapsed}s");
                if let Some(retries) = self.retry_summary() {
                    text.push_str(&format!(" · {retries}"));
                }
                Some(text)
            }
            ReviewStatus::Finished => {
                let mut text = format!(
                    "review done: {} finding(s), {} question(s)",
                    self.findings.len(),
                    self.questions.len()
                );
                if self.from_cache {
                    text.push_str(" (cached)");
                } else if self.imported {
                    text.push_str(" (imported)");
                }
                Some(text)
            }
            ReviewStatus::Failed(error) => {
                let mut short = error.clone();
                if short.len() > 60 {
                    truncate_utf8(&mut short, 60);
                    short.push('…');
                }
                Some(format!("review failed: {short}"))
            }
            ReviewStatus::Cancelled => Some("review cancelled".to_owned()),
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

    /// Findings and questions as one navigable list of entries.
    pub fn entries(&self) -> Vec<Entry<'_>> {
        let mut entries: Vec<Entry<'_>> = self.findings.iter().map(Entry::Finding).collect();
        entries.extend(self.questions.iter().map(Entry::Question));
        entries
    }

    pub fn entry_count(&self) -> usize {
        self.findings.len() + self.questions.len()
    }

    /// Body of the findings modal list view.
    pub fn modal_message(&self) -> String {
        let mut out = String::new();
        out.push_str(&self.summary);
        out.push_str("\n\n");
        self.push_usage(&mut out);
        if self.entry_count() == 0 {
            out.push_str("No findings or questions.\n");
        } else {
            for (index, entry) in self.entries().iter().enumerate() {
                let marker = if index == self.findings_selection {
                    ">"
                } else {
                    " "
                };
                match entry {
                    Entry::Finding(finding) => {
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
                    }
                    Entry::Question(question) => {
                        out.push_str(&format!(
                            "{marker} {}. [question] {}\n",
                            index + 1,
                            question.title
                        ));
                        if let Some(file) = &question.file {
                            let line = question.line.map(|l| format!(":{l}")).unwrap_or_default();
                            out.push_str(&format!("     {file}{line}\n"));
                        }
                    }
                }
            }
        }
        if let Some(path) = &self.saved_to {
            out.push_str(&format!("\nReport saved to: {path}"));
        }
        out.push_str("\n↑/↓ select · Enter details · s save report · Esc close");
        out
    }

    /// Colored verdict badge for the findings modal: green = approve
    /// merge, red = request changes, orange = clarifying questions.
    /// `None` before a review finishes.
    pub fn verdict_label(&self) -> Option<crate::PrLabel> {
        let verdict = self.verdict?;
        let (background, name) = match verdict {
            reviewer::ReviewVerdict::ApproveMerge => (Color::Green, "Approve Merge"),
            reviewer::ReviewVerdict::RequestChanges => (Color::Red, "Request Changes"),
            reviewer::ReviewVerdict::ClarifyingQuestions => {
                (Color::LightYellow, "Clarifying Questions")
            }
        };
        Some(crate::PrLabel {
            name: name.to_owned(),
            background,
            foreground: Color::Black,
        })
    }

    /// Append per-model usage statistics to the findings modal.
    fn push_usage(&self, out: &mut String) {
        if self.usage.is_empty() {
            return;
        }
        out.push_str("Usage\n");
        let mut total_cost = 0.0;
        let mut has_cost = false;
        for usage in &self.usage {
            out.push_str(&format!(
                "  {}: {} round(s) · {} in / {} out tok · {:.1}s real time",
                usage.model,
                usage.rounds,
                usage.prompt_tokens,
                usage.completion_tokens,
                usage.total_ms as f64 / 1000.0
            ));
            if let Some(tps) = usage.tokens_per_second {
                out.push_str(&format!(" · {tps:.1} tok/s"));
            }
            if let Some(cost) = usage.cost_usd {
                has_cost = true;
                total_cost += cost;
                out.push_str(&format!(" · ${cost:.4}"));
            }
            out.push('\n');
        }
        if has_cost {
            out.push_str(&format!("  total cost: ${total_cost:.4}\n"));
        }
        out.push('\n');
    }

    /// Body of the detail view for the selected entry.
    pub fn detail_message(&self) -> String {
        let entries = self.entries();
        let Some(entry) = entries.get(self.findings_selection) else {
            return String::from("No selection.");
        };
        let mut out = String::new();
        match entry {
            Entry::Finding(finding) => {
                out.push_str(&format!("[{}] {}\n", finding.severity, finding.title));
                out.push_str(&format!(
                    "\n{}:{} · confidence {} · {}\n",
                    finding.file,
                    finding.line,
                    finding.confidence,
                    finding.category.as_str()
                ));
                out.push_str(&format!("\nProblem\n{}\n", finding.problem));
                out.push_str(&format!("\nImpact\n{}\n", finding.impact));
                out.push_str(&format!("\nEvidence\n{}\n", finding.evidence));
                out.push_str(&format!("\nRationale\n{}\n", finding.rationale));
                if let Some(reproducer) = &finding.reproducer {
                    out.push_str(&format!("\nReproducer\n{reproducer}\n"));
                }
                if let Some(recommendation) = &finding.recommendation {
                    out.push_str(&format!("\nRecommendation\n{recommendation}\n"));
                }
                out.push_str(&format!("\nSources: {}\n", finding.sources.join(", ")));
                if let Some(patch) = &finding.patch {
                    out.push_str("\nPatch\n");
                    for line in patch.lines() {
                        out.push_str(&format!("  {line}\n"));
                    }
                }
            }
            Entry::Question(question) => {
                out.push_str(&format!("[question] {}\n", question.title));
                if let Some(file) = &question.file {
                    let line = question.line.map(|l| format!(":{l}")).unwrap_or_default();
                    out.push_str(&format!("\n{file}{line}\n"));
                }
                out.push_str(&format!("\nQuestion\n{}\n", question.problem));
                if let Some(rationale) = &question.rationale {
                    out.push_str(&format!("\nRationale\n{rationale}\n"));
                }
            }
        }
        out.push_str("\n↑/↓ scroll · Enter jump to line · Esc back to list");
        out
    }

    fn move_selection(&mut self, offset: isize) {
        let count = self.entry_count();
        if count == 0 {
            return;
        }
        let next = (self.findings_selection as isize)
            .saturating_add(offset)
            .clamp(0, count as isize - 1) as usize;
        self.findings_selection = next;
    }
}

/// One selectable row of the results modal: a finding or a question.
#[derive(Debug, Clone, Copy)]
pub enum Entry<'a> {
    Finding(&'a Finding),
    Question(&'a Question),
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

/// Every local change in one diff: HEAD (or the empty tree before the
/// first commit) against the working tree through the index, so both
/// staged and unstaged changes — including untracked files — appear.
/// The unified diff of every local change (staged and unstaged,
/// including untracked files) against `HEAD` — the review target of a
/// working-tree review.
pub(crate) fn worktree_unified_diff(repo: &Repository) -> Result<String> {
    let head_tree = repo.head().ok().and_then(|head| head.peel_to_tree().ok());
    let mut options = git2::DiffOptions::new();
    options.include_untracked(true).recurse_untracked_dirs(true);
    let diff = repo.diff_tree_to_workdir_with_index(head_tree.as_ref(), Some(&mut options))?;
    diff_to_text(&diff)
}

/// The unified diff of a pull request: every file's GitHub patch
/// wrapped in the file headers the diff parser expects.
pub(crate) fn pr_unified_diff(pr: &PrData) -> Result<String> {
    let mut out = String::new();
    for file in &pr.files {
        let Some(patch) = &file.patch else { continue };
        let old = file.previous_filename.as_deref().unwrap_or(&file.filename);
        out.push_str(&format!("diff --git a/{old} b/{}\n", file.filename));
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
        let Some(patch) = patch.as_mut() else {
            continue;
        };
        let buffer = patch.to_buf()?;
        out.push_str(&String::from_utf8_lossy(&buffer));
    }
    Ok(out)
}

/// Everything needed to materialize a PR-head checkout.
pub(crate) struct CheckoutSpec {
    /// Git URL the PR refs are fetched from (the upstream repository).
    pub fetch_url: String,
    pub number: u64,
    pub base_branch: Option<String>,
    pub head_sha: String,
}

impl CheckoutSpec {
    fn from_pr(pr: &PrData) -> Self {
        Self {
            fetch_url: format!("https://github.com/{}/{}.git", pr.owner, pr.repository),
            number: pr.number,
            base_branch: pr.base_branch.clone(),
            head_sha: pr.head_sha.clone(),
        }
    }
}

/// Materialize a checkout of the pull request's head tree under the
/// review cache directory, reusing a cached checkout while the head
/// SHA matches. Preflight scripts and context expansion run against
/// it in PR mode.
pub(crate) fn materialize_pr_checkout(pr: &PrData, source: &Repository) -> Result<PathBuf> {
    let root = review_cache_root()
        .unwrap_or_else(std::env::temp_dir)
        .join(CACHE_DIR)
        .join("checkouts");
    materialize_checkout(&CheckoutSpec::from_pr(pr), source, &root)
}

fn materialize_checkout(spec: &CheckoutSpec, source: &Repository, root: &Path) -> Result<PathBuf> {
    let sha12 = &spec.head_sha[..spec.head_sha.len().min(12)];
    let path = root.join(format!("pr-{}-{}", spec.number, sha12));
    let staging = root.join(format!(".staging-pr-{}-{}", spec.number, sha12));
    let marker = path.join(".taba-checkout-sha");

    // Cache hit: the marker names the head this tree already holds.
    // Reset tracked files a previous script run may have dirtied and
    // keep untracked build artifacts — that is the point of reuse.
    if marker_matches(&marker, &spec.head_sha)
        && reset_cached_checkout(&path, &spec.head_sha).is_ok()
    {
        return Ok(path);
    }

    // Build in staging and rename into place: an interrupted run never
    // leaves a half-built checkout that a later run could mistake for
    // a cache hit (the marker is written last, inside staging).
    let _ = std::fs::remove_dir_all(&path);
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging).with_context(|| {
        format!("could not create the checkout staging directory {}", staging.display())
    })?;

    // Local clone of the user's repository: cheap (usually hardlinked)
    // and it carries the local history, which usually already contains
    // the base commit.
    let cloned = Repository::clone(source.path().to_str().unwrap_or_default(), &staging)
        .with_context(|| "could not clone the local repository")?;
    let head_oid = git2::Oid::from_str(&spec.head_sha)
        .with_context(|| format!("invalid pull-request head SHA '{}'", spec.head_sha))?;

    // Fetch the PR head from the upstream repository. Offline, or when
    // the upstream is unreachable, the local clone may already contain
    // the head commit (the user has the PR checked out); only a missing
    // commit after a successful fetch is fatal.
    let mut fetch_error = None;
    if let Err(err) = fetch_ref(&cloned, &spec.fetch_url, &format!("refs/pull/{}/head", spec.number))
    {
        fetch_error = Some(err);
    }
    if cloned.find_commit(head_oid).is_err() {
        if let Some(err) = fetch_error {
            return Err(anyhow::anyhow!(
                "could not fetch pull request #{} from {}: {err}",
                spec.number,
                spec.fetch_url
            ));
        }
        return Err(anyhow::anyhow!(
            "pull request #{} head {sha12} not found after fetching; \
             the pull request may have been updated, restart the review",
            spec.number
        ));
    }

    // Best effort: place the base commit in the object store (the
    // branch may be gone, and the local clone may already have it) so
    // scripts can diff `base..head`.
    if let Some(branch) = &spec.base_branch {
        let _ = fetch_ref(&cloned, &spec.fetch_url, &format!("refs/heads/{branch}"));
    }

    cloned
        .set_head_detached(head_oid)
        .with_context(|| "could not check out the pull-request head")?;
    cloned
        .checkout_head(Some(git2::build::CheckoutBuilder::new().force()))
        .with_context(|| "could not check out the pull-request head")?;
    std::fs::write(&staging.join(".taba-checkout-sha"), &spec.head_sha).with_context(|| {
        format!("could not write the checkout marker {}", staging.display())
    })?;
    std::fs::rename(&staging, &path).with_context(|| {
        format!("could not move the checkout into place at {}", path.display())
    })?;
    Ok(path)
}

/// Whether the marker file names the given head SHA.
fn marker_matches(marker: &Path, head_sha: &str) -> bool {
    std::fs::read_to_string(marker)
        .map(|content| content == head_sha)
        .unwrap_or(false)
}

/// Open a cached checkout and reset it to the head SHA: detached HEAD
/// plus a forced checkout restores tracked files without discarding
/// untracked build artifacts.
fn reset_cached_checkout(path: &Path, head_sha: &str) -> Result<()> {
    let repo = Repository::open(path)?;
    let head_oid = git2::Oid::from_str(head_sha)?;
    repo.set_head_detached(head_oid)?;
    repo.checkout_head(Some(git2::build::CheckoutBuilder::new().force()))?;
    Ok(())
}

/// Fetch one refspec from `url` into the repository's object store,
/// downloading no tags.
fn fetch_ref(repo: &Repository, url: &str, refspec: &str) -> Result<()> {
    let mut remote = repo.remote_anonymous(url)?;
    let mut options = git2::FetchOptions::new();
    options.download_tags(git2::AutotagOption::None);
    remote.fetch(&[refspec], Some(&mut options), None)?;
    Ok(())
}

fn sanitized_endpoint(endpoint: &str) -> String {
    let Ok(mut url) = reqwest::Url::parse(endpoint) else {
        return "<unparseable endpoint; value redacted>".to_owned();
    };
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    url.to_string().trim_end_matches('/').to_owned()
}

fn truncate_utf8(text: &mut String, max_bytes: usize) {
    let mut boundary = max_bytes.min(text.len());
    while !text.is_char_boundary(boundary) {
        boundary -= 1;
    }
    text.truncate(boundary);
}

/// The cache key for a review target: the commit the diff is built
/// against. For the working tree that is `HEAD` (or `worktree` before
/// the first commit); for a pull request, the PR head SHA.
fn review_cache_key(repo: &Repository, pr: Option<&PrData>) -> String {
    match pr {
        Some(pr) => format!("pr-{}", pr.head_sha),
        None => repo
            .head()
            .ok()
            .and_then(|head| head.peel_to_commit().ok())
            .map(|commit| commit.id().to_string())
            .unwrap_or_else(|| "worktree".to_owned()),
    }
}

/// Test-only cache root override; `None` uses `$HOME`.
#[cfg(test)]
static CACHE_HOME_OVERRIDE: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

/// Cache file path for a review target: `$HOME/.cache/code-reviewer/
/// <key>/report.json`. Subdirectories per key leave room for future
/// per-run history without a naming scheme change.
fn review_cache_path(key: &str) -> Option<PathBuf> {
    let path = review_cache_root()?
        .join(CACHE_DIR)
        .join(key)
        .join("report.json");
    path.is_absolute().then_some(path)
}

/// The home directory for the cache; tests may override it.
fn review_cache_root() -> Option<PathBuf> {
    #[cfg(test)]
    if let Some(override_root) = CACHE_HOME_OVERRIDE.lock().unwrap().clone() {
        return Some(override_root);
    }
    std::env::var_os("HOME").map(PathBuf::from)
}

/// Persist a finished report under its cache key. Failures are silent:
/// the cache is best-effort and must never fail a finished review.
fn save_review_cache(key: &str, report: &reviewer::Report, markdown: &str) {
    let Some(path) = review_cache_path(key) else {
        return;
    };
    let Some(parent) = path.parent() else {
        return;
    };
    let Ok(report_value) = serde_json::to_value(report) else {
        return;
    };
    let entry = serde_json::json!({
        "schema": 1,
        "report": report_value,
        "markdown": markdown,
    });
    let Ok(body) = serde_json::to_string(&entry) else {
        return;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, body).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

/// Load the cached report for a review target, when one exists.
fn load_review_cache(key: &str) -> Option<(reviewer::Report, String)> {
    let path = review_cache_path(key)?;
    let text = std::fs::read_to_string(path).ok()?;
    let entry: serde_json::Value = serde_json::from_str(&text).ok()?;
    if entry.get("schema")?.as_u64()? != 1 {
        return None;
    }
    let report: reviewer::Report = serde_json::from_value(entry.get("report")?.clone()).ok()?;
    let markdown = entry.get("markdown")?.as_str()?.to_owned();
    Some((report, markdown))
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
        // A cached review for this target exists: confirm before
        // re-running (the confirmation branch in handle_key proceeds).
        // `--patch` reviews are never cached, so they always run.
        if self.patch.is_none() {
            let key = review_cache_key(repo, self.pr.as_ref());
            if let Some((report, _)) = load_review_cache(&key)
                && !self.confirm_rerun_modal_open()
            {
                let (findings, questions) = (report.findings.len(), report.questions.len());
                self.modal = Some(Modal {
                    title: format!("{} · re-run review?", CONFIRM_RERUN_MODAL_PREFIX),
                    message: format!(
                        "A cached review exists for this target with {findings} finding(s) \
                         and {questions} question(s).\n\nRe-running the review replaces the \
                         cached results and shows the differences."
                    ),
                    scroll: 0,
                    close_button: false,
                    no_scroll: false,
                    labels: Vec::new(),
                    buttons: vec![
                        crate::ModalButton {
                            label: "Re-run review".to_owned(),
                            action: crate::ModalAction::ConfirmRerun,
                        },
                        crate::ModalButton {
                            label: "Keep cached results".to_owned(),
                            action: crate::ModalAction::Dismiss,
                        },
                    ],
                    button_selection: 0,
                });
                return;
            }
        }
        self.review.diagnostic_context =
            Some(self.diagnostic_context(repo, None, 0, 0, None, None));
        self.review.diagnostic_report = None;
        self.review.diagnostic_saved_to = None;
        if let Err(err) = self.begin_review(repo) {
            self.record_review_failure(format!("{err:#}"));
        }
    }

    /// Whether the cached-review confirmation modal is open.
    pub(crate) fn confirm_rerun_modal_open(&self) -> bool {
        self.modal
            .as_ref()
            .is_some_and(|modal| modal.title.starts_with(CONFIRM_RERUN_MODAL_PREFIX))
    }

    /// Start the review unconditionally, bypassing the cached-review
    /// confirmation (the user confirmed the re-run). Failures surface
    /// through the diagnostics modal like a direct start.
    pub(crate) fn begin_review_confirmed(&mut self, repo: &Repository) {
        self.review.diagnostic_context =
            Some(self.diagnostic_context(repo, None, 0, 0, None, None));
        self.review.diagnostic_report = None;
        self.review.diagnostic_saved_to = None;
        if let Err(err) = self.begin_review(repo) {
            self.record_review_failure(format!("{err:#}"));
        }
    }

    /// Whether the review-comparison modal is open.
    pub(crate) fn review_comparison_modal_open(&self) -> bool {
        self.modal
            .as_ref()
            .is_some_and(|modal| modal.title.starts_with(REVIEW_COMPARISON_MODAL_PREFIX))
    }

    /// Open the comparison between the just-finished re-review and the
    /// cached report it replaced.
    fn open_review_comparison_modal(&mut self) {
        let Some(message) = self.review.comparison_message() else {
            return;
        };
        self.modal = Some(Modal {
            title: format!("{REVIEW_COMPARISON_MODAL_PREFIX} · {}", self.review.scope),
            message,
            scroll: 0,
            close_button: true,
            no_scroll: false,
            labels: Vec::new(),
            buttons: Vec::new(),
            button_selection: 0,
        });
    }

    /// Restore the cached review for the current target (HEAD commit or
    /// PR head) so its markers show without re-running the review.
    /// Silent when no cache exists.
    pub fn restore_cached_review(&mut self, repo: &Repository) {
        let key = review_cache_key(repo, self.pr.as_ref());
        let Some((report, markdown)) = load_review_cache(&key) else {
            return;
        };
        let scope = match self.pr.as_ref() {
            Some(pr) => format!(
                "PULL REQUEST (cached {})",
                &pr.head_sha[..7.min(pr.head_sha.len())]
            ),
            None => "WORKING TREE (cached)".to_owned(),
        };
        self.review.cache_key = Some(key);
        self.review.scope = scope;
        self.review.restore_finished(report, markdown);
        self.review.from_cache = true;
    }

    /// Load a shared review report file (markdown with embedded JSON,
    /// or raw JSON) so its findings/questions and markers show without
    /// re-running the review. An import is not the user's cache: no
    /// cache key is set, so Ctrl+R re-runs without confirmation.
    pub fn import_report(&mut self, path: &Path) -> Result<()> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("could not read report {}", path.display()))?;
        let Some(report) = reviewer::extract_report(&text) else {
            bail!("no code-reviewer report found in {}", path.display());
        };
        let markdown = report.render_markdown();
        self.review.scope = "IMPORTED REPORT".to_owned();
        self.review.cache_key = None;
        self.review.restore_finished(report, markdown);
        self.review.imported = true;
        Ok(())
    }

    fn begin_review(&mut self, repo: &Repository) -> Result<()> {
        // The review covers the `--patch` diff when given, the full
        // pull request in PR mode, or every local change (staged and
        // unstaged, including untracked files) otherwise — never a
        // single commit. Patch reviews are not cached, so they always
        // run fresh.
        let (diff_text, scope, cache_key) = if let Some(patch) = &self.patch {
            let text = std::fs::read_to_string(patch)
                .with_context(|| format!("could not read patch {}", patch.display()))?;
            let name = patch
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| patch.display().to_string());
            (text, format!("PATCH {name}"), None)
        } else if let Some(pr) = self.pr.as_ref() {
            (
                pr_unified_diff(pr)?,
                "PULL REQUEST".to_owned(),
                Some(review_cache_key(repo, self.pr.as_ref())),
            )
        } else {
            (
                worktree_unified_diff(repo)?,
                "WORKING TREE".to_owned(),
                Some(review_cache_key(repo, None)),
            )
        };
        let files = reviewer::parse_unified_diff(&diff_text)
            .map_err(|e| anyhow::anyhow!("could not build a diff for {scope}: {e}"))?;
        if files.iter().all(|file| file.changed_line_count() == 0) {
            bail!("no changes to review in {scope}");
        }
        let file_count = files.len();
        let hunks = files.iter().map(|file| file.hunks.len()).sum();
        let mut config =
            ReviewerConfig::load(self.config_path.as_deref(), self.profile.selection()).map_err(
                |err| {
                    let mut chain = err.to_string();
                    let mut source = err.source();
                    while let Some(cause) = source {
                        chain.push_str(": ");
                        chain.push_str(&cause.to_string());
                        source = cause.source();
                    }
                    anyhow::anyhow!("could not load reviewer configuration: {chain}")
                },
            )?;
        if let Some(url) = &self.base_url {
            config.base_url = Some(url.clone());
        }
        self.review.diagnostic_context = Some(self.diagnostic_context(
            repo,
            Some(&scope),
            file_count,
            hunks,
            Some(&config),
            None,
        ));
        let (llm_config, api_key) = reviewer::resolve_provider(&config)?;
        self.review.diagnostic_context = Some(self.diagnostic_context(
            repo,
            Some(&scope),
            file_count,
            hunks,
            Some(&config),
            Some((&llm_config, api_key.is_some())),
        ));
        let enabled_agents: Vec<String> = reviewer::registry()
            .into_iter()
            .filter(|def| {
                config
                    .agents
                    .get(def.id)
                    .and_then(|agent| agent.enabled)
                    .unwrap_or(true)
            })
            .filter(|def| {
                self.agents
                    .as_ref()
                    .map_or(true, |selected| selected.iter().any(|id| id == def.id))
            })
            .map(|def| def.id.to_owned())
            .collect();
        let (repository, mode) = if let Some(pr) = self.pr.as_ref() {
            (
                materialize_pr_checkout(pr, repo)
                    .with_context(|| "could not prepare the pull-request tree")?,
                reviewer::ReviewMode::PullRequest {
                    base: pr.base_sha.clone(),
                    head: pr.head_sha.clone(),
                },
            )
        } else {
            (
                repo.workdir()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| repo.path().to_path_buf()),
                reviewer::ReviewMode::Local,
            )
        };
        let request = ReviewRequest {
            diff_text,
            repository,
            config,
            agents: self.agents.clone(),
            mode,
        };

        let (sender, receiver) = std::sync::mpsc::channel();
        self.review
            .begin(scope.clone(), enabled_agents, cache_key, receiver);
        self.review.diagnostic_context = Some(self.diagnostic_context(
            repo,
            Some(&scope),
            file_count,
            hunks,
            Some(&request.config),
            Some((&llm_config, api_key.is_some())),
        ));
        self.modal = Some(Modal {
            title: format!("{} · {}", PROGRESS_MODAL_PREFIX, scope),
            message: self.review.progress_message(),
            scroll: 0,
            close_button: true,
            no_scroll: true,
            labels: Vec::new(),
            buttons: Vec::new(),
            button_selection: 0,
        });
        std::thread::spawn(move || {
            let _ = reviewer::run_review(&request, Some(&sender));
        });
        Ok(())
    }

    /// Drain worker events; refreshes the progress modal while the
    /// review runs, auto-opens the findings modal when finished, and
    /// opens a diagnostic report when the review fails.
    pub fn poll_review(&mut self) {
        let terminal = self.review.poll();
        match terminal {
            Some(ReviewEvent::Finished { .. }) => {
                if self.review.previous_report.is_some() {
                    // A confirmed re-run: show what changed vs the cache.
                    self.open_review_comparison_modal();
                } else {
                    self.open_findings_modal();
                }
            }
            Some(ReviewEvent::Failed { error }) => self.record_review_failure(error),
            _ if self.progress_modal_open() => {
                if let Some(modal) = &mut self.modal {
                    modal.message = self.review.progress_message();
                }
            }
            _ => {}
        }
    }

    pub fn progress_modal_open(&self) -> bool {
        self.modal
            .as_ref()
            .is_some_and(|modal| modal.title.starts_with(PROGRESS_MODAL_PREFIX))
    }

    pub fn review_modal_open(&self) -> bool {
        self.modal
            .as_ref()
            .is_some_and(|modal| modal.title.starts_with(FINDINGS_MODAL_PREFIX))
    }

    pub fn failure_modal_open(&self) -> bool {
        self.modal
            .as_ref()
            .is_some_and(|modal| modal.title.starts_with(FAILURE_MODAL_PREFIX))
    }

    pub fn has_review_failure_diagnostics(&self) -> bool {
        self.review.diagnostic_report.is_some()
    }

    pub fn open_review_failure_modal(&mut self) {
        let Some(report) = &self.review.diagnostic_report else {
            return;
        };
        let mut message = report.clone();
        message.push_str("\n\nEsc close · s save diagnostics · m enable terminal text selection");
        if let Some(path) = &self.review.diagnostic_saved_to {
            message.push_str(&format!("\nSaved to: {path}"));
        }
        self.modal = Some(Modal {
            title: format!("{FAILURE_MODAL_PREFIX} · {}", self.review.scope),
            message,
            scroll: 0,
            close_button: true,
            no_scroll: false,
            labels: Vec::new(),
            buttons: Vec::new(),
            button_selection: 0,
        });
    }

    pub fn save_review_diagnostics(&mut self, repo: &Repository) -> Result<()> {
        let report = self
            .review
            .diagnostic_report
            .as_ref()
            .context("no review diagnostics are available")?;
        let directory = repo
            .workdir()
            .map(PathBuf::from)
            .unwrap_or_else(|| repo.path().to_path_buf());
        let path = directory.join(DIAGNOSTICS_FILE_NAME);
        std::fs::write(&path, report)
            .with_context(|| format!("could not write {}", path.display()))?;
        self.review.diagnostic_saved_to = Some(path.display().to_string());
        self.open_review_failure_modal();
        Ok(())
    }

    fn record_review_failure(&mut self, error: String) {
        let error = crate::sanitize_terminal_text(&error);
        self.review.fail(error.clone());
        let mut report = String::from("# Code review diagnostics\n\n");
        if let Some(context) = &self.review.diagnostic_context {
            report.push_str(context);
            report.push_str("\n\n");
        }
        if let Some(started) = self.review.started_at {
            report.push_str("## Pipeline progress at failure\n\n");
            report.push_str(&format!(
                "Elapsed: {}s\nDiff accepted by pipeline: {} file(s), {} hunk(s)\n",
                started.elapsed().as_secs(),
                self.review.scope_files,
                self.review.scope_hunks
            ));
            if self.review.context_running {
                report.push_str("Repository context: building\n");
            } else if let Some((expanded, truncated)) = self.review.context_stats {
                report.push_str(&format!(
                    "Repository context: complete ({expanded} expanded, {truncated} truncated)\n"
                ));
            } else {
                report.push_str("Repository context: not started\n");
            }
            let agent_ids = if self.review.enabled_agents.is_empty() {
                reviewer::registry()
                    .into_iter()
                    .map(|agent| agent.id.to_owned())
                    .collect::<Vec<_>>()
            } else {
                self.review.enabled_agents.clone()
            };
            for id in agent_ids {
                if let Some(progress) = self.review.agent_counts.get(&id) {
                    report.push_str(&format!(
                        "Agent {id}: finished ({} finding(s), {} question(s), {} attempt(s))\n",
                        progress.findings, progress.questions, progress.attempts
                    ));
                } else if self.review.agents_running.contains(&id) {
                    report.push_str(&format!("Agent {id}: running when failure surfaced\n"));
                } else {
                    report.push_str(&format!("Agent {id}: queued/not reached\n"));
                }
            }
            report.push_str(&format!(
                "Synthesizer: {}\n",
                if self.review.synthesis_progress.attempts > 0 {
                    format!(
                        "finished ({} attempt(s))",
                        self.review.synthesis_progress.attempts
                    )
                } else if self.review.synthesis_running {
                    "running when failure surfaced".to_owned()
                } else {
                    "queued/not reached".to_owned()
                }
            ));
            for (agent, (attempt, retry_error)) in &self.review.agent_retries {
                report.push_str(&format!(
                    "Last retry for {agent}: attempt {attempt} ({})\n",
                    retry_error.lines().next().unwrap_or("unknown error")
                ));
            }
            report.push('\n');
        }
        report.push_str("## Error\n\n````text\n");
        report.push_str(&error);
        report.push_str("\n````\n\n");
        report.push_str(
            "Request prompts, diffs, and credential values are intentionally omitted. \
             Save this report with `s` or copy it from the modal for troubleshooting.",
        );
        self.review.diagnostic_report = Some(crate::sanitize_terminal_text(&report));
        self.open_review_failure_modal();
    }

    fn diagnostic_context(
        &self,
        repo: &Repository,
        scope: Option<&str>,
        file_count: usize,
        hunks: usize,
        config: Option<&ReviewerConfig>,
        provider: Option<(&reviewer::LlmConfig, bool)>,
    ) -> String {
        let repo_path = repo.workdir().unwrap_or_else(|| repo.path());
        let mut out = format!(
            "## Run context\n\nRepository: {}\nWorking directory: {}\nScope: {}\nDiff size: {} file(s), {} hunk(s)\n",
            repo_path.display(),
            std::env::current_dir()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|_| "<unavailable>".to_owned()),
            scope.unwrap_or("not started"),
            file_count,
            hunks,
        );
        if let Some(pr) = &self.pr {
            out.push_str(&format!(
                "Pull request: {}/{}\nTitle: {}\nURL: {}\nBase: {}\nHead: {}\n",
                pr.owner,
                pr.repository,
                crate::sanitize_terminal_text(&pr.title),
                crate::sanitize_terminal_text(&pr.url),
                pr.base_sha,
                pr.head_sha
            ));
        }
        if let Some(config) = config {
            out.push_str(&format!(
                "\nConfiguration file: {}\n",
                config.source.as_ref().map_or_else(
                    || "<defaults/environment>".to_owned(),
                    |path| path.display().to_string()
                )
            ));
            let base_url = provider
                .map(|(llm, _)| llm.base_url.as_str())
                .or(config.base_url.as_deref());
            if let Some(base_url) = base_url {
                let endpoint = reviewer::llm::openai::chat_url(base_url);
                out.push_str(&format!(
                    "Provider endpoint: {}\n",
                    sanitized_endpoint(&endpoint)
                ));
            } else {
                out.push_str("Provider endpoint: <not configured>\n");
            }
            out.push_str(&format!(
                "Default model: {}\nSpecialist model: {}\nSynthesizer model: {}\n",
                config
                    .default_model
                    .as_deref()
                    .unwrap_or("<provider default>"),
                provider
                    .map(|(llm, _)| llm.model.as_deref().unwrap_or("<provider default>"))
                    .or(config.specialist_model.as_deref())
                    .unwrap_or("<provider default>"),
                config.synthesizer_model.as_deref().unwrap_or_else(|| {
                    config
                        .default_model
                        .as_deref()
                        .unwrap_or("<provider default>")
                })
            ));
            let overrides = config
                .agents
                .iter()
                .filter_map(|(id, agent)| {
                    agent.model.as_deref().map(|model| format!("{id}={model}"))
                })
                .collect::<Vec<_>>();
            if !overrides.is_empty() {
                out.push_str(&format!(
                    "Agent model overrides: {}\n",
                    overrides.join(", ")
                ));
            }
            let auth_sources = [
                config
                    .api_key_env
                    .as_deref()
                    .map(|name| format!("environment variable `{name}` (value omitted)")),
                config.api_key_keyring.as_deref().map(|service| {
                    format!(
                        "keyring service `{service}` / account `{}` (value omitted)",
                        config
                            .api_key_keyring_account
                            .as_deref()
                            .unwrap_or("api_key")
                    )
                }),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
            out.push_str(&format!(
                "Authentication: {}\n",
                if auth_sources.is_empty() {
                    "no key source configured; request is unauthenticated".to_owned()
                } else {
                    format!("configured via {}", auth_sources.join("; "))
                }
            ));
            if let Some((_, resolved)) = provider {
                out.push_str(&format!(
                    "Credential resolution: {} (value omitted)\n",
                    if resolved {
                        "available"
                    } else {
                        "not available"
                    }
                ));
            }
            out.push_str(&format!(
                "Request options: stream=true, json_mode={}, timeout={}s, retries={}, concurrency={}\n",
                config.json_mode,
                config.limits.request_timeout_secs,
                config.limits.max_retries,
                config.limits.max_concurrency
            ));
            let enabled = reviewer::registry()
                .into_iter()
                .filter(|agent| {
                    config
                        .agents
                        .get(agent.id)
                        .and_then(|cfg| cfg.enabled)
                        .unwrap_or(true)
                })
                .map(|agent| agent.id)
                .collect::<Vec<_>>();
            out.push_str(&format!("Enabled agents: {}\n", enabled.join(", ")));
        } else {
            out.push_str("Configuration: could not be loaded\n");
        }
        out
    }

    pub fn open_findings_modal(&mut self) {
        if !self.review.has_results() {
            return;
        }
        self.review.detail_open = false;
        self.modal = Some(Modal {
            title: format!("{} · {}", FINDINGS_MODAL_PREFIX, self.review.scope),
            message: self.review.modal_message(),
            scroll: 0,
            close_button: true,
            no_scroll: false,
            labels: self.review.verdict_label().into_iter().collect(),
            buttons: Vec::new(),
            button_selection: 0,
        });
    }

    /// Selection movement inside the findings modal list; keeps the
    /// selected entry visible in the scroll window.
    pub fn move_review_selection(&mut self, offset: isize) {
        if self.review.detail_open {
            if let Some(modal) = &mut self.modal {
                modal.scroll = if offset < 0 {
                    modal.scroll.saturating_sub(1)
                } else {
                    modal.scroll.saturating_add(1)
                };
            }
            return;
        }
        self.review.move_selection(offset);
        if self.review_modal_open() {
            if let Some(modal) = &mut self.modal {
                modal.message = self.review.modal_message();
                let selection = self.review.findings_selection as u16;
                modal.scroll = modal.scroll.max(selection.saturating_sub(4));
            }
        }
    }

    /// Open the detail view for the selected entry; returns false when
    /// the modal is not the findings modal.
    pub fn open_review_detail(&mut self) {
        if !self.review_modal_open() {
            return;
        }
        if self.review.detail_open {
            return;
        }
        self.review.detail_open = true;
        if let Some(modal) = &mut self.modal {
            modal.message = self.review.detail_message();
            modal.scroll = 0;
        }
    }

    /// Leave the detail view and return to the list; returns false when
    /// there is no detail to leave.
    pub fn close_review_detail(&mut self) -> bool {
        if !self.review_modal_open() || !self.review.detail_open {
            return false;
        }
        self.review.detail_open = false;
        if let Some(modal) = &mut self.modal {
            modal.message = self.review.modal_message();
            modal.scroll = 0;
        }
        true
    }

    /// Jump the code pane to the selected entry's file and line.
    pub fn jump_to_review_finding(&mut self, repo: &Repository) -> Result<()> {
        let entry = self
            .review
            .entries()
            .into_iter()
            .nth(self.review.findings_selection);
        let (finding_file, finding_line) = match entry {
            Some(Entry::Finding(finding)) => (finding.file.clone(), finding.line),
            Some(Entry::Question(question)) => {
                let Some(file) = question.file.clone() else {
                    return Ok(());
                };
                let Some(line) = question.line else {
                    return Ok(());
                };
                (file, line)
            }
            None => return Ok(()),
        };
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
            // Keep the entry's line third from the top, like the code pane.
            self.diff_vertical = row.saturating_sub(2) as u16;
        }
        self.active_pane = Pane::Code;
        self.modal = None;
        Ok(())
    }

    /// Save the shareable report (markdown with embedded
    /// machine-readable JSON) next to the repository.
    pub fn save_review_report(&mut self, repo: &Repository) -> Result<()> {
        if self.review.report_markdown.is_empty() {
            return Ok(());
        }
        let directory = repo
            .workdir()
            .map(PathBuf::from)
            .unwrap_or_else(|| repo.path().to_path_buf());
        let path = directory.join(self.report_file_name(repo));
        let contents =
            reviewer::assemble_shareable(&self.review.report_markdown, &self.review.report_json);
        std::fs::write(&path, contents)
            .with_context(|| format!("could not write {}", path.display()))?;
        self.review.saved_to = Some(path.display().to_string());
        Ok(())
    }

    /// Report file name tagged with the reviewed target so reports for
    /// different PRs or commits never overwrite each other:
    /// `code-review-report-pr<number>-<short head sha>.md` in PR mode,
    /// `code-review-report-patch-<patch stem>.md` for `--patch`
    /// reviews, `code-review-report-<short HEAD sha>.md` for
    /// working-tree reviews, and the plain name when the target cannot
    /// be resolved.
    fn report_file_name(&self, repo: &Repository) -> String {
        if let Some(patch) = &self.patch {
            let stem = patch
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .unwrap_or_else(|| "patch".to_owned());
            return format!("code-review-report-patch-{stem}.md");
        }
        match self.pr.as_ref() {
            Some(pr) => format!(
                "code-review-report-pr{}-{}.md",
                pr.number,
                &pr.head_sha[..7.min(pr.head_sha.len())]
            ),
            None => {
                let Some(commit) = repo.head().ok().and_then(|head| head.peel_to_commit().ok())
                else {
                    return REPORT_FILE_NAME.to_owned();
                };
                format!("code-review-report-{}.md", &commit.id().to_string()[..7])
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{App, LaunchOptions, PrFile};
    use crossterm::event::KeyCode;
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
            let path =
                std::env::temp_dir().join(format!("cr-tui-review-{}-{id}", std::process::id()));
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
        assert!(app
            .review
            .status_line()
            .unwrap()
            .starts_with("review failed:"));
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
        let mut config = ReviewerConfig::default();
        config.base_url = Some("https://user:secret@example.test/v1".to_owned());
        config.api_key_env = Some("ENMAAS_TOKEN".to_owned());
        config.default_model = Some("gateway/model".to_owned());
        config.specialist_model = Some("gateway/model".to_owned());
        let llm_config =
            reviewer::LlmConfig::new(config.base_url.as_deref().unwrap(), "gateway/model");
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
            !sanitized_endpoint(
                "https://user:secret@example.test/v1/chat/completions?token=hidden"
            )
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

        // Modal frames: light blue background, bright white non-bold text.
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
        }];
        app.review.questions = vec![Question {
            title: "Why rewrite?".to_owned(),
            file: Some("tracked.txt".to_owned()),
            line: Some(1),
            rationale: Some("reasoning".to_owned()),
            problem: "Is the rewrite intentional?".to_owned(),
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

        // The question's detail shows its text; Enter jumps to its line.
        app.open_review_detail();
        let detail = app.review.detail_message();
        assert!(detail.contains("[question] Why rewrite?"));
        assert!(detail.contains("Is the rewrite intentional?"));
        assert!(detail.contains("tracked.txt:1"));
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
            rationale: Some("reasoning".to_owned()),
            problem: "Is the rewrite intentional?".to_owned(),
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
        let path = temp.path().join(&file_name);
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
        };
        let mut app = App::new(&repo, Some(pr), &LaunchOptions::default()).unwrap();
        app.review.status = ReviewStatus::Finished;
        app.review.report_markdown = "# Code Review\n".to_owned();
        app.review.report_json = r#"{"verdict":"approve-merge","summary":"s","findings":[],"questions":[],"checks_not_performed":[],"metadata":{"agent":"reviewer","model":"none","config_source":null},"usage":[]}"#.to_owned();
        app.save_review_report(&repo).unwrap();
        let path = temp.path().join("code-review-report-pr42-abcdefa.md");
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
            .commit(Some("HEAD"), &signature, &signature, "base", &base_tree, &[])
            .unwrap();
        repo.reference("refs/heads/main", base, true, "test").unwrap();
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
        repo.reference("refs/pull/7/head", head, true, "test").unwrap();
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
        CACHE_HOME_OVERRIDE.lock().unwrap().replace(cache_home.clone());

        // An unrelated local repository as the clone source (kept
        // alive: its Drop removes the directory).
        let (_work_temp, work_repo) = test_repo();

        let spec = CheckoutSpec {
            fetch_url: temp.path().to_str().unwrap().to_owned(),
            number: 7,
            base_branch: Some("main".to_owned()),
            head_sha: head.clone(),
        };
        let path = materialize_checkout(&spec, &work_repo, &cache_home).unwrap();

        assert_eq!(std::fs::read_to_string(path.join("file.txt")).unwrap(), "head\n");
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
        CACHE_HOME_OVERRIDE.lock().unwrap().replace(cache_home.clone());

        let (_work_temp, work_repo) = test_repo();

        let spec = CheckoutSpec {
            fetch_url: temp.path().to_str().unwrap().to_owned(),
            number: 7,
            base_branch: None,
            head_sha: head.clone(),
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
        assert_eq!(std::fs::read_to_string(first.join("file.txt")).unwrap(), "head\n");
        let _ = std::fs::remove_dir_all(&cache_home);
    }

    #[test]
    fn checkout_spec_from_pr_builds_github_url() {
        let client = reqwest::blocking::Client::new();
        let pr = PrData {
            owner: "o".to_owned(),
            repository: "r".to_owned(),
            number: 42,
            head_sha: "abcdefabcdefabcdefabcdefabcdefabcdefabcd".to_owned(),
            base_sha: "b".to_owned(),
            base_branch: Some("main".to_owned()),
            title: "T".to_owned(),
            author: "a".to_owned(),
            created_at: "2026-01-01".to_owned(),
            url: "https://github.com/o/r/pull/42".to_owned(),
            commits: Vec::new(),
            files: Vec::new(),
            labels: Vec::new(),
            comments: Default::default(),
            review_comments: Default::default(),
            review_comment_counts: Default::default(),
            client,
        };
        let spec = CheckoutSpec::from_pr(&pr);
        assert_eq!(spec.fetch_url, "https://github.com/o/r.git");
        assert_eq!(spec.number, 42);
        assert_eq!(spec.base_branch.as_deref(), Some("main"));
        assert_eq!(spec.head_sha, pr.head_sha);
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
        };
        let key = review_cache_key(&repo, Some(&pr));
        assert!(key.starts_with("pr-"), "PR reviews key by head sha: {key}");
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
            }],
            questions: vec![Question {
                title: "Why?".to_owned(),
                file: Some("tracked.txt".to_owned()),
                line: Some(1),
                rationale: None,
                problem: "q".to_owned(),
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
            }],
            questions: vec![Question {
                title: "Why?".to_owned(),
                file: Some("tracked.txt".to_owned()),
                line: Some(1),
                rationale: None,
                problem: "q".to_owned(),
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
            }],
            questions: vec![Question {
                title: "Old question".to_owned(),
                file: Some("tracked.txt".to_owned()),
                line: Some(1),
                rationale: None,
                problem: "q".to_owned(),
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
            }],
            questions: vec![Question {
                title: "Old question".to_owned(),
                file: Some("tracked.txt".to_owned()),
                line: Some(1),
                rationale: None,
                problem: "q".to_owned(),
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
}
