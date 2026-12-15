//! Headless review execution for `taba`'s default (non-interactive)
//! mode: configuration loading, provider resolution, report rendering,
//! and exit-code mapping.
//!
//! The command line itself is parsed by the `taba` binary, which also
//! assembles the diff under review (`--patch` file, pull request, or
//! the repository's current changes) and hands it over as a
//! [`ReviewRun`]. Validation rules mirror `scripts/review-diff`
//! exactly: violations exit `2` before any pipeline work. Runtime
//! failures exit `3`.

use std::path::PathBuf;

use crate::{ReviewMode, ReviewRequest, resolve_provider, run_review};

/// Exit codes per `docs/review-format.md`.
pub const EXIT_OK: i32 = 0;
pub const EXIT_FINDINGS: i32 = 1;
pub const EXIT_INVALID_INPUT: i32 = 2;
pub const EXIT_RUNTIME_FAILURE: i32 = 3;

/// A fully-resolved headless review request: the diff to review, the
/// repository holding the reviewed sources, and the reviewer options.
#[derive(Debug, Default, PartialEq)]
pub struct ReviewRun {
    /// Raw unified diff text to review.
    pub diff_text: String,
    /// Repository containing the reviewed sources.
    pub repository: PathBuf,
    /// Explicit reviewer configuration file (`--config`).
    pub config: Option<PathBuf>,
    /// Configuration profile name (`--profile`).
    pub profile: Option<String>,
    /// Provider API base-URL override (`--base-url`).
    pub base_url: Option<String>,
    /// Specialist model override (`--model`).
    pub model: Option<String>,
    /// Specialist subset to run (agent ids); `None` runs all enabled.
    pub agents: Option<Vec<String>>,
    /// Write the report here instead of stdout (`--output`).
    pub output: Option<PathBuf>,
    /// Report format: `md` (default) or `json`.
    pub format: String,
    /// Write the run manifest (JSON) here (`--manifest`).
    pub manifest: Option<PathBuf>,
    /// Print a result summary to stderr (`--summary`).
    pub summary: bool,
    /// Print review statistics to stderr (`--stats`).
    pub stats: bool,
    /// Review mode: local working tree, or a pull request whose
    /// base/head SHAs the diff spans. Defaults to local.
    pub mode: ReviewMode,
    /// Extra instructions for the reviewing agents (`--prompt`).
    pub extra_prompt: String,
    /// The pull request under review; `None` for local and `--patch`
    /// reviews.
    pub pr: Option<crate::PrSnapshot>,
}

#[derive(Debug, PartialEq)]
pub enum CliError {
    InvalidInput(String),
    Runtime(String),
}

impl std::fmt::Display for CliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CliError::InvalidInput(msg) | CliError::Runtime(msg) => f.write_str(msg),
        }
    }
}

/// Execute a headless review. Returns the process exit code.
pub fn run(run: &ReviewRun) -> i32 {
    match run_inner(run) {
        Ok(code) => code,
        Err(CliError::InvalidInput(msg)) => {
            eprintln!("{msg}");
            EXIT_INVALID_INPUT
        }
        Err(CliError::Runtime(msg)) => {
            eprintln!("{msg}");
            EXIT_RUNTIME_FAILURE
        }
    }
}

fn run_inner(run: &ReviewRun) -> Result<i32, CliError> {
    let format = if run.format.is_empty() {
        "md"
    } else {
        run.format.as_str()
    };
    if format != "md" && format != "json" {
        return Err(CliError::InvalidInput(format!(
            "unsupported format: {format} (supported: md, json)"
        )));
    }

    if let Some(out) = &run.output
        && let Some(parent) = out.parent()
        && !parent.as_os_str().is_empty()
        && !parent.is_dir()
    {
        return Err(CliError::InvalidInput(format!(
            "Output directory does not exist: {}",
            parent.display()
        )));
    }

    let mut config = crate::Config::load(run.config.as_deref(), run.profile.as_deref())
        .map_err(|e| CliError::InvalidInput(format!("Invalid configuration: {e}")))?;
    if let Some(url) = &run.base_url {
        config.base_url = Some(url.clone());
    }
    if let Some(model) = &run.model {
        config.specialist_model = Some(model.clone());
    }
    // Configuration problems are exit 2, before any agent runs.
    resolve_provider(&config)
        .map_err(|e| CliError::InvalidInput(format!("Invalid configuration: {e}")))?;

    let request = ReviewRequest {
        diff_text: run.diff_text.clone(),
        repository: run.repository.clone(),
        config,
        agents: run.agents.clone(),
        mode: run.mode.clone(),
        extra_prompt: run.extra_prompt.trim().to_owned(),
        pr: run.pr.clone(),
        previous: None,
    };
    let outcome =
        run_review(&request, None).map_err(|e| CliError::Runtime(format!("Review failed: {e}")))?;
    let content = if format == "json" {
        outcome.report.render_json()
    } else {
        outcome.report.render_shareable_markdown()
    };

    match &run.output {
        Some(path) => std::fs::write(path, content)
            .map_err(|e| CliError::Runtime(format!("Unable to write output file: {e}")))?,
        None => print!("{content}"),
    }
    if let Some(path) = &run.manifest {
        std::fs::write(path, outcome.manifest.render_json())
            .map_err(|e| CliError::Runtime(format!("Unable to write manifest file: {e}")))?;
    }

    if run.stats {
        eprintln!("{}", outcome.stats.render());
    }
    if run.summary {
        eprintln!(
            "taba: Result: {} ({}) — {} finding(s), {} question(s)",
            outcome.report.verdict.label(),
            outcome.report.verdict,
            outcome.report.findings.len(),
            outcome.report.questions.len()
        );
        // Preflight visibility: which gate scripts ran, how they ended,
        // and — in one line — why, so a zero-second run is explained
        // instead of silently reported as "ok".
        let preflight: Vec<String> = outcome
            .manifest
            .agents
            .iter()
            .flat_map(|stats| {
                stats.preflight.iter().map(|run| {
                    let verdict = if run.ok { "ok" } else { "failed" };
                    if run.result.is_empty() {
                        format!("{} {} ({}s)", run.script, verdict, run.seconds)
                    } else {
                        format!(
                            "{} {} ({}s) — {}",
                            run.script, verdict, run.seconds, run.result
                        )
                    }
                })
            })
            .collect();
        if !preflight.is_empty() {
            eprintln!("taba: preflight: {}", preflight.join(", "));
        }
    }
    Ok(if outcome.report.has_confirmed_findings() {
        EXIT_FINDINGS
    } else {
        EXIT_OK
    })
}

#[cfg(test)]
mod tests;
