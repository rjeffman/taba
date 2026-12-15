//! Unified `taba` command line.
//!
//! `taba` runs an AI code review or the terminal UI over one
//! repository:
//!
//! - `taba [OPTION]... REPOSITORY_PATH` runs a code review without
//!   any user interaction (the default). The review target is the
//!   `--patch` diff, the `--repo`/`--pr` pull request, or the
//!   repository's current changes.
//! - `taba --tui [OPTION]... REPOSITORY_PATH` starts the terminal UI.
//!
//! `REPOSITORY_PATH` is required in both modes. `--patch`, `--pr`,
//! and `--label` are mutually exclusive review targets. Options that
//! mean the same thing in both modes (`--profile`, `--config`,
//! `--base-url`, `--agents`, `--repo`, `--pr`, `--patch`, `--review`,
//! and `--help`) are shared. Options that only make sense in one mode
//! are rejected in the other with exit code 2 (invalid input),
//! matching the headless review CLI's contract.

use std::{
    env,
    ffi::OsString,
    path::{Path, PathBuf},
};

use anyhow::Result;
use git2::Repository;
use reviewer::cli as headless;

use crate::{
    LaunchOptions, PrData, PrLaunch, PrSpec, RepoSpec, fetch_pr_data, parse_repo_spec, pr_snapshot,
    provider::ProviderSpec,
    review::{materialize_pr_checkout, pr_unified_diff, worktree_unified_diff},
    run,
};

/// Parsed `taba` arguments, before mode-specific validation.
#[derive(Default)]
pub(crate) struct TabaArgs {
    /// `--tui`: start the terminal UI instead of a headless review.
    tui: bool,
    // Shared options (valid in both modes).
    /// `-p` / `--profile NAME`: `reviewer.toml` profile.
    profile: Option<String>,
    /// `-c` / `--config FILE`: explicit reviewer configuration file.
    config: Option<PathBuf>,
    /// `--base-url URL`: provider API base-URL override.
    base_url: Option<String>,
    /// `-a` / `--agents LIST`: specialist subset to run.
    agents: Option<Vec<String>>,
    /// `--patch FILE`: diff file to review.
    patch: Option<PathBuf>,
    /// `--repo OWNER/REPO`: repository on the selected provider for
    /// pull-request review.
    repo_spec: Option<RepoSpec>,
    /// `--provider NAME`: git provider for pull-request review.
    provider: Option<String>,
    /// `--pr NUM`: pull-request number.
    pr_number: Option<u64>,
    /// `--stats`: print review statistics to stderr.
    stats: bool,
    /// `--review`: start the review right away (headless mode always
    /// reviews, so this is a no-op there).
    auto_review: bool,
    /// `--prompt TEXT`: extra instructions for the reviewing agents
    /// (the TUI's `Ctrl+P` window).
    prompt: Option<String>,
    // Terminal-UI-only options.
    /// `--label LABEL`: pull-request selector label.
    label: Option<String>,
    /// `--report FILE`: report to import into the TUI.
    import_report: Option<PathBuf>,
    // Headless-only options.
    /// `-o` / `--output FILE`: report output file.
    output: Option<PathBuf>,
    /// `-f` / `--format FORMAT`: report format (`md`, `json`).
    format: Option<String>,
    /// `-m` / `--model MODEL`: specialist model override.
    model: Option<String>,
    /// `--manifest FILE`: run-manifest output file.
    manifest: Option<PathBuf>,
    /// `--summary`: print a result summary to stderr.
    summary: bool,
    /// Positional arguments; the first is `REPOSITORY_PATH`.
    positional: Vec<OsString>,
    /// First headless-only option seen, for conflict errors.
    first_headless_option: Option<String>,
    /// First TUI-only option seen, for conflict errors.
    first_tui_option: Option<String>,
}

impl TabaArgs {
    fn set_profile(&mut self, value: String) -> Result<(), String> {
        if self.profile.is_some() {
            return Err("--profile may only be specified once".to_owned());
        }
        self.profile = Some(value);
        Ok(())
    }

    fn set_prompt(&mut self, value: String) -> Result<(), String> {
        if self.prompt.is_some() {
            return Err("--prompt may only be specified once".to_owned());
        }
        self.prompt = Some(value);
        Ok(())
    }

    fn set_config(&mut self, value: OsString) -> Result<(), String> {
        if self.config.is_some() {
            return Err("--config may only be specified once".to_owned());
        }
        self.config = Some(PathBuf::from(value));
        Ok(())
    }

    fn set_base_url(&mut self, value: String) -> Result<(), String> {
        if self.base_url.is_some() {
            return Err("--base-url may only be specified once".to_owned());
        }
        self.base_url = Some(value);
        Ok(())
    }

    fn set_agents(&mut self, value: &str) -> Result<(), String> {
        if self.agents.is_some() {
            return Err("--agents may only be specified once".to_owned());
        }
        let parsed: Vec<String> = value
            .split(',')
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty())
            .collect();
        if parsed.is_empty() {
            return Err("--agents requires at least one agent id".to_owned());
        }
        self.agents = Some(parsed);
        Ok(())
    }

    fn set_patch(&mut self, value: OsString) -> Result<(), String> {
        if self.patch.is_some() {
            return Err("--patch may only be specified once".to_owned());
        }
        self.patch = Some(PathBuf::from(value));
        Ok(())
    }

    fn set_repo_spec(&mut self, value: &str) -> Result<(), String> {
        if self.repo_spec.is_some() {
            return Err("--repo may only be specified once".to_owned());
        }
        self.repo_spec = Some(parse_repo_spec(value).map_err(|err| err.to_string())?);
        Ok(())
    }

    fn set_provider(&mut self, value: &str) -> Result<(), String> {
        if self.provider.is_some() {
            return Err("--provider may only be specified once".to_owned());
        }
        if value.is_empty() {
            return Err("--provider requires a provider name".to_owned());
        }
        self.provider = Some(value.to_owned());
        Ok(())
    }

    fn set_pr_number(&mut self, value: &str) -> Result<(), String> {
        if self.pr_number.is_some() {
            return Err("--pr may only be specified once".to_owned());
        }
        self.pr_number = Some(
            value
                .parse::<u64>()
                .map_err(|_| "--pr requires a positive integer".to_owned())?,
        );
        Ok(())
    }

    fn set_auto_review(&mut self) {
        self.auto_review = true;
    }

    fn set_stats(&mut self) {
        self.stats = true;
    }

    fn set_label(&mut self, value: String) -> Result<(), String> {
        if self.label.is_some() {
            return Err("--label may only be specified once".to_owned());
        }
        self.note_tui_option("--label");
        self.label = Some(value);
        Ok(())
    }

    fn set_import_report(&mut self, value: &str) -> Result<(), String> {
        if self.import_report.is_some() {
            return Err("--report may only be specified once".to_owned());
        }
        self.note_tui_option("--report");
        self.import_report = Some(PathBuf::from(value));
        Ok(())
    }

    fn set_output(&mut self, value: OsString) -> Result<(), String> {
        if self.output.is_some() {
            return Err("--output may only be specified once".to_owned());
        }
        self.note_headless_option("--output");
        self.output = Some(PathBuf::from(value));
        Ok(())
    }

    fn set_format(&mut self, value: String) -> Result<(), String> {
        if self.format.is_some() {
            return Err("--format may only be specified once".to_owned());
        }
        if value != "md" && value != "json" {
            return Err(format!("unsupported format: {value} (supported: md, json)"));
        }
        self.note_headless_option("--format");
        self.format = Some(value);
        Ok(())
    }

    fn set_model(&mut self, value: String) -> Result<(), String> {
        if self.model.is_some() {
            return Err("--model may only be specified once".to_owned());
        }
        self.note_headless_option("--model");
        self.model = Some(value);
        Ok(())
    }

    fn set_manifest(&mut self, value: OsString) -> Result<(), String> {
        if self.manifest.is_some() {
            return Err("--manifest may only be specified once".to_owned());
        }
        self.note_headless_option("--manifest");
        self.manifest = Some(PathBuf::from(value));
        Ok(())
    }

    fn set_summary(&mut self) {
        self.note_headless_option("--summary");
        self.summary = true;
    }

    /// Remember a TUI-only option so a missing `--tui` can be reported
    /// after the whole command line is parsed.
    fn note_tui_option(&mut self, option: &str) {
        if self.first_tui_option.is_none() {
            self.first_tui_option = Some(option.to_owned());
        }
    }

    /// Remember a headless-only option so a conflicting `--tui` can be
    /// reported after the whole command line is parsed.
    fn note_headless_option(&mut self, option: &str) {
        if self.first_headless_option.is_none() {
            self.first_headless_option = Some(option.to_owned());
        }
    }
}

/// Result of parsing the `taba` command line.
pub(crate) enum ParseOutcome {
    /// Arguments for one of the two modes.
    Args(Box<TabaArgs>),
    /// `-h` / `--help` was requested.
    Help,
}

/// Consume the value of the option just matched, or fail with the
/// option's own missing-value message.
fn next_value<'a>(
    it: &mut std::slice::Iter<'a, OsString>,
    message: &str,
) -> Result<&'a OsString, String> {
    it.next().ok_or_else(|| message.to_owned())
}

/// Parse the `taba` command line. Option values must be valid UTF-8
/// unless they are paths; positional paths may use any encoding.
pub(crate) fn parse_args(argv: &[OsString]) -> Result<ParseOutcome, String> {
    let mut args = TabaArgs::default();

    let mut end_of_options = false;
    let mut it = argv.iter();
    while let Some(argument) = it.next() {
        let text = argument.to_string_lossy().into_owned();
        if end_of_options {
            args.positional.push(argument.clone());
            continue;
        }
        match text.as_str() {
            "-h" | "--help" => return Ok(ParseOutcome::Help),
            "--tui" => args.tui = true,
            "--" => end_of_options = true,
            // Shared options (both modes).
            "-p" | "--profile" => {
                let value = next_value(&mut it, "--profile requires a profile name")?;
                let value = value
                    .to_str()
                    .ok_or_else(|| "--profile argument must be valid UTF-8".to_owned())?;
                args.set_profile(value.to_owned())?;
            }
            "-c" | "--config" => {
                let value = next_value(&mut it, "--config requires a file path")?;
                args.set_config(value.clone())?;
            }
            "--base-url" => {
                let value = next_value(&mut it, "--base-url requires a URL")?;
                let value = value
                    .to_str()
                    .ok_or_else(|| "--base-url argument must be valid UTF-8".to_owned())?;
                args.set_base_url(value.to_owned())?;
            }
            "-a" | "--agents" => {
                let value = next_value(&mut it, "--agents requires a comma-separated list")?;
                let value = value
                    .to_str()
                    .ok_or_else(|| "--agents argument must be valid UTF-8".to_owned())?;
                args.set_agents(value)?;
            }
            "--patch" => {
                let value = next_value(&mut it, "--patch requires a diff file path")?;
                args.set_patch(value.clone())?;
            }
            "--repo" => {
                let value = next_value(&mut it, "--repo requires OWNER/REPO")?;
                let value = value
                    .to_str()
                    .ok_or_else(|| "--repo argument must be valid UTF-8".to_owned())?;
                args.set_repo_spec(value)?;
            }
            "--provider" => {
                let value = next_value(&mut it, "--provider requires a provider name")?;
                let value = value
                    .to_str()
                    .ok_or_else(|| "--provider argument must be valid UTF-8".to_owned())?;
                args.set_provider(value)?;
            }
            "--pr" => {
                let value = next_value(&mut it, "--pr requires a number")?;
                let value = value
                    .to_str()
                    .ok_or_else(|| "--pr argument must be valid UTF-8".to_owned())?;
                args.set_pr_number(value)?;
            }
            "--review" => args.set_auto_review(),
            "--stats" => args.set_stats(),
            "--prompt" => {
                let value = next_value(&mut it, "--prompt requires a prompt text")?;
                let value = value
                    .to_str()
                    .ok_or_else(|| "--prompt argument must be valid UTF-8".to_owned())?;
                args.set_prompt(value.to_owned())?;
            }
            // Terminal-UI-only options.
            "--label" => {
                let value = next_value(&mut it, "--label requires a label")?;
                let value = value
                    .to_str()
                    .ok_or_else(|| "--label argument must be valid UTF-8".to_owned())?;
                args.set_label(value.to_owned())?;
            }
            "--report" => {
                let value = next_value(&mut it, "--report requires a file path")?;
                let value = value
                    .to_str()
                    .ok_or_else(|| "--report argument must be valid UTF-8".to_owned())?;
                args.set_import_report(value)?;
            }
            // Headless-only options.
            "-o" | "--output" => {
                let value = next_value(&mut it, "--output requires a file path")?;
                args.set_output(value.clone())?;
            }
            "-f" | "--format" => {
                let value = next_value(&mut it, "--format requires a format")?;
                let value = value
                    .to_str()
                    .ok_or_else(|| "--format argument must be valid UTF-8".to_owned())?;
                args.set_format(value.to_owned())?;
            }
            "-m" | "--model" => {
                let value = next_value(&mut it, "--model requires a model name")?;
                let value = value
                    .to_str()
                    .ok_or_else(|| "--model argument must be valid UTF-8".to_owned())?;
                args.set_model(value.to_owned())?;
            }
            "--manifest" => {
                let value = next_value(&mut it, "--manifest requires a file path")?;
                args.set_manifest(value.clone())?;
            }
            "--summary" => args.set_summary(),
            other => {
                if let Some(value) = other.strip_prefix("--profile=") {
                    args.set_profile(value.to_owned())?;
                } else if let Some(value) = other.strip_prefix("--config=") {
                    args.set_config(OsString::from(value))?;
                } else if let Some(value) = other.strip_prefix("--base-url=") {
                    args.set_base_url(value.to_owned())?;
                } else if let Some(value) = other.strip_prefix("--agents=") {
                    args.set_agents(value)?;
                } else if let Some(value) = other.strip_prefix("--patch=") {
                    args.set_patch(OsString::from(value))?;
                } else if let Some(value) = other.strip_prefix("--repo=") {
                    args.set_repo_spec(value)?;
                } else if let Some(value) = other.strip_prefix("--provider=") {
                    args.set_provider(value)?;
                } else if let Some(value) = other.strip_prefix("--pr=") {
                    args.set_pr_number(value)?;
                } else if let Some(value) = other.strip_prefix("--prompt=") {
                    args.set_prompt(value.to_owned())?;
                } else if let Some(value) = other.strip_prefix("--label=") {
                    args.set_label(value.to_owned())?;
                } else if let Some(value) = other.strip_prefix("--report=") {
                    args.set_import_report(value)?;
                } else if let Some(value) = other.strip_prefix("--output=") {
                    args.set_output(OsString::from(value))?;
                } else if let Some(value) = other.strip_prefix("--format=") {
                    args.set_format(value.to_owned())?;
                } else if let Some(value) = other.strip_prefix("--model=") {
                    args.set_model(value.to_owned())?;
                } else if let Some(value) = other.strip_prefix("--manifest=") {
                    args.set_manifest(OsString::from(value))?;
                } else if other.starts_with('-') && other.len() > 1 {
                    return Err(format!("unknown option: {other}"));
                } else {
                    args.positional.push(argument.clone());
                }
            }
        }
    }

    // --patch, --pr, and --label select the review target; only one
    // may be given.
    if args.patch.is_some() && (args.pr_number.is_some() || args.label.is_some())
        || args.pr_number.is_some() && args.label.is_some()
    {
        return Err("--patch, --pr, and --label are mutually exclusive".to_owned());
    }
    if args.provider.is_some() && args.repo_spec.is_none() {
        return Err("--provider requires --repo".to_owned());
    }
    // Mode conflicts, checked once the final `--tui` state is known.
    if args.tui {
        if let Some(option) = &args.first_headless_option {
            return Err(format!("{option} cannot be used with --tui"));
        }
    } else if let Some(option) = &args.first_tui_option {
        return Err(format!("{option} requires --tui"));
    }
    Ok(ParseOutcome::Args(Box::new(args)))
}

/// Parse the process arguments and dispatch to the selected mode: the
/// terminal UI (`--tui`) or a headless code review (default).
pub(crate) fn dispatch() -> Result<()> {
    let argv: Vec<OsString> = env::args_os().skip(1).collect();
    let args = match parse_args(&argv) {
        Ok(ParseOutcome::Args(args)) => *args,
        Ok(ParseOutcome::Help) => {
            print_help();
            return Ok(());
        }
        Err(message) => exit_invalid_input(&message),
    };
    // Both modes operate on exactly one repository path.
    let repository_path = match repository_path(&args) {
        Ok(path) => path,
        Err(message) => exit_invalid_input(&message),
    };
    if !repository_path.is_dir() {
        exit_invalid_input(&format!(
            "repository path is not a directory: {}",
            repository_path.display()
        ));
    }
    let Ok(repo) = Repository::discover(&repository_path) else {
        exit_invalid_input(&format!(
            "no Git repository found at {}",
            repository_path.display()
        ));
    };
    if args.tui {
        run_tui(&repo, &args)
    } else {
        std::process::exit(run_headless(&repo, &args));
    }
}

/// The single `REPOSITORY_PATH` positional both modes require.
fn repository_path(args: &TabaArgs) -> Result<PathBuf, String> {
    match args.positional.as_slice() {
        [path] => Ok(PathBuf::from(path)),
        [] => Err("a repository path is required".to_owned()),
        _ => Err("expected exactly one repository path".to_owned()),
    }
}

/// Resolve `--provider NAME` for this run (default `github`). Only
/// called when `--repo` is present: the provider is a pull-request
/// modifier only. On error the message is returned; callers map it to
/// their mode's failure (exit 2).
fn resolve_provider(args: &TabaArgs) -> Result<ProviderSpec, String> {
    ProviderSpec::resolve(
        args.provider.as_deref().unwrap_or("github"),
        args.config.as_deref(),
        args.profile.as_deref(),
    )
    .map_err(|err| format!("{err:#}"))
}

/// Report an invalid-input failure and exit with code 2, matching the
/// headless review CLI's contract.
fn exit_invalid_input(message: &str) -> ! {
    eprintln!("{message}");
    eprintln!("Try 'taba --help' for more information.");
    std::process::exit(2);
}

/// Start the terminal UI: validate the launch arguments and hand over
/// to the TUI event loop.
fn run_tui(repo: &Repository, args: &TabaArgs) -> Result<()> {
    if args.pr_number.is_some() && args.repo_spec.is_none() {
        exit_invalid_input("--pr requires --repo OWNER/REPO");
    }
    if args.label.is_some() && args.repo_spec.is_none() {
        exit_invalid_input("--label requires --repo OWNER/REPO");
    }
    if args.pr_number.is_none() && args.label.is_none() && args.repo_spec.is_some() {
        exit_invalid_input("--repo requires --pr or --label");
    }
    let provider = args
        .repo_spec
        .as_ref()
        .map(|_| resolve_provider(args).unwrap_or_else(|message| exit_invalid_input(&message)));
    if let Some(path) = &args.patch
        && !path.is_file()
    {
        exit_invalid_input(&format!("--patch file is not readable: {}", path.display()));
    }
    if let Some(path) = &args.import_report
        && !path.is_file()
    {
        exit_invalid_input(&format!(
            "--report file is not readable: {}",
            path.display()
        ));
    }
    let launch = LaunchOptions {
        pr_spec: args.repo_spec.clone().map(|spec| PrLaunch {
            provider: provider
                .clone()
                .expect("provider resolved when repo_spec is set"),
            spec,
            number: args.pr_number,
            label: args.label.clone(),
        }),
        auto_review: args.auto_review,
        stats: args.stats,
        profile: args.profile.clone(),
        config: args.config.clone(),
        base_url: args.base_url.clone(),
        agents: args.agents.clone(),
        patch: args.patch.clone(),
        import_report: args.import_report.clone(),
        extra_prompt: args.prompt.clone(),
    };
    run(repo, &launch)
}

/// A headless failure carrying the process exit code it maps to.
struct HeadlessFailure {
    code: i32,
    message: String,
}

impl HeadlessFailure {
    /// Invalid input (exit 2): bad arguments or nothing to review.
    fn invalid(message: String) -> Self {
        Self {
            code: headless::EXIT_INVALID_INPUT,
            message,
        }
    }

    /// Runtime failure (exit 3): the review could not be carried out.
    fn runtime(message: String) -> Self {
        Self {
            code: headless::EXIT_RUNTIME_FAILURE,
            message,
        }
    }
}

/// Run the headless code review, preserving the reviewer CLI's
/// validation, reports, and exit codes. Returns the process exit code.
fn run_headless(repo: &Repository, args: &TabaArgs) -> i32 {
    if args.pr_number.is_some() && args.repo_spec.is_none() {
        exit_invalid_input("--pr requires --repo OWNER/REPO");
    }
    if args.pr_number.is_none() && args.repo_spec.is_some() {
        exit_invalid_input("--repo requires --pr");
    }
    let provider = args
        .repo_spec
        .as_ref()
        .map(|_| resolve_provider(args).unwrap_or_else(|message| exit_invalid_input(&message)));
    let target = match headless_target(repo, args, provider.as_ref()) {
        Ok(target) => target,
        Err(failure) => {
            eprintln!("{}", failure.message);
            if failure.code == headless::EXIT_INVALID_INPUT {
                eprintln!("Try 'taba --help' for more information.");
            }
            return failure.code;
        }
    };
    let (diff_text, repository, mode, pr) = match target {
        HeadlessTarget::Local(diff_text) => {
            let repository = repo
                .workdir()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| repo.path().to_path_buf());
            (diff_text, repository, reviewer::ReviewMode::Local, None)
        }
        HeadlessTarget::PullRequest { diff_text, pr } => {
            let repository = materialize_pr_checkout(&pr, repo).map_err(|err| {
                HeadlessFailure::runtime(format!(
                    "could not prepare the pull-request tree: {err:#}"
                ))
            });
            let repository = match repository {
                Ok(path) => path,
                Err(failure) => {
                    eprintln!("{}", failure.message);
                    return failure.code;
                }
            };
            (
                diff_text,
                repository,
                reviewer::ReviewMode::PullRequest {
                    base: pr.base_sha.clone(),
                    head: pr.head_sha.clone(),
                },
                Some(pr_snapshot(&pr)),
            )
        }
    };
    let run = headless::ReviewRun {
        diff_text,
        repository,
        config: args.config.clone(),
        profile: args.profile.clone(),
        base_url: args.base_url.clone(),
        model: args.model.clone(),
        agents: args.agents.clone(),
        output: args.output.clone(),
        format: args.format.clone().unwrap_or_else(|| "md".to_owned()),
        manifest: args.manifest.clone(),
        summary: args.summary,
        stats: args.stats,
        mode,
        extra_prompt: args.prompt.clone().unwrap_or_default(),
        pr,
    };
    headless::run(&run)
}

/// The target a headless review runs against: the `--patch` file, the
/// repository's current changes, or a `--repo`/`--pr` pull request.
enum HeadlessTarget {
    /// Diff text for a working-tree or `--patch` review.
    Local(String),
    /// Diff text plus the fetched pull request.
    PullRequest { diff_text: String, pr: Box<PrData> },
}

fn headless_target(
    repo: &Repository,
    args: &TabaArgs,
    provider: Option<&ProviderSpec>,
) -> Result<HeadlessTarget, HeadlessFailure> {
    if let Some(patch) = &args.patch {
        return load_patch(patch)
            .map(HeadlessTarget::Local)
            .map_err(HeadlessFailure::invalid);
    }
    if let (Some(spec), Some(number)) = (&args.repo_spec, args.pr_number) {
        let provider = provider.expect("provider resolved when repo_spec is set");
        let pr = fetch_pr_data(
            &PrSpec {
                provider: provider.clone(),
                owner: spec.owner.clone(),
                repository: spec.repository.clone(),
                number,
            },
            provider.token().as_deref(),
        )
        .map_err(|err| {
            HeadlessFailure::runtime(format!(
                "could not fetch pull request #{number} (provider '{}'): {err:#}",
                provider.name
            ))
        })?;
        return pr_unified_diff(&pr)
            .map(|diff_text| HeadlessTarget::PullRequest {
                diff_text,
                pr: Box::new(pr),
            })
            .map_err(|err| HeadlessFailure::invalid(format!("{err:#}")));
    }
    let text = worktree_unified_diff(repo).map_err(|err| {
        HeadlessFailure::runtime(format!(
            "could not build a diff for the working tree: {err:#}"
        ))
    })?;
    if text.trim().is_empty() {
        return Err(HeadlessFailure::invalid(
            "no changes to review in the working tree".to_owned(),
        ));
    }
    let files = reviewer::parse_unified_diff(&text).map_err(|err| {
        HeadlessFailure::runtime(format!(
            "could not build a diff for the working tree: {err}"
        ))
    })?;
    if files.iter().all(|file| file.changed_line_count() == 0) {
        return Err(HeadlessFailure::invalid(
            "no changes to review in the working tree".to_owned(),
        ));
    }
    Ok(HeadlessTarget::Local(text))
}

/// Read and validate a `--patch` diff file. Messages and exit codes
/// follow the headless review CLI's contract.
fn load_patch(path: &Path) -> Result<String, String> {
    if !path.is_file() {
        return Err(format!(
            "Diff file is not a regular file: {}",
            path.display()
        ));
    }
    let text = std::fs::read_to_string(path)
        .map_err(|_| format!("Diff file is not readable: {}", path.display()))?;
    if text.trim().is_empty() {
        return Err(format!("Diff file is empty: {}", path.display()));
    }
    if !reviewer::diff::has_diff_structure(&text) {
        return Err(format!(
            "Input is not a unified diff with file and hunk headers: {}",
            path.display()
        ));
    }
    Ok(text)
}

const HELP_TEXT: &str = r#"Usage: taba [OPTION]... REPOSITORY_PATH
       taba --tui [OPTION]... REPOSITORY_PATH

Run an AI code review, or browse changes in the terminal UI. Without
--tui, taba reviews without any interaction; with --tui it starts the
terminal UI for browsing the repository's changes. The review target
is the pull request given by --repo with --pr or --label, the diff in
--patch DIFF_FILE, or the repository's current changes (staged,
unstaged, and untracked). --patch, --pr, and --label are mutually
exclusive; --review starts the review right away instead of waiting
for the TUI's Ctrl+R.

Options:
  -a, --agents LIST      run only the named specialist agents, given
                         as a comma-separated list
      --base-url URL     override the provider API base URL
  -c, --config FILE      read the reviewer configuration from FILE,
                         overlaid on the global configuration
  -f, --format FORMAT    report format: md (default) or json
                         (headless only)
  -h, --help             display this help and exit
      --label LABEL      select an open pull request by its label,
                         case-insensitively; a TUI selector opens
                         (TUI only)
  -m, --model MODEL      override the specialist model (headless only)
      --manifest FILE    write the run manifest (JSON) to FILE
                         (headless only)
  -o, --output FILE      write the report to FILE instead of stdout
                         (headless only)
      --patch DIFF_FILE  review the unified diff in DIFF_FILE
      --pr NUM           review pull request NUM of --repo OWNER/REPO
      --provider NAME    git provider for --repo/--pr/--label; built-in:
                         github (default), codeberg, fedoraforge, or a
                         custom [providers.NAME] section from
                         reviewer.toml
  -p, --profile NAME     select a reviewer.toml [profiles.<name>]
                         entry
      --prompt TEXT      extra instructions for the reviewing agents,
                         appended to every specialist's prompt; in the
                         TUI it seeds the Ctrl+P window
      --repo OWNER/REPO  OWNER/REPO repository on the selected
                         provider (default github); requires --pr or
                         --label
      --report FILE      load a previously saved review report into
                         the TUI: a code-review-report-*.md file, or
                         raw JSON (TUI only)
      --review           start the review right away: the --pr pull
                         request, the --patch diff, the pull request
                         picked via --label, or the current changes;
                         headless mode always reviews
      --stats            print review statistics to stderr after the
                         review
      --summary          print a result summary to stderr (headless
                         only)
      --tui              start the terminal UI
      --                 end of options; the next argument is the
                         repository path

Arguments:
  REPOSITORY_PATH        Git repository to review: the source context
                         for the diff, and the repository whose current
                         changes are reviewed without --patch or --pr

Environment:
  REVIEWER_PROFILE       default profile when --profile is not given
  REVIEWER_BASE_URL      default provider API base URL
  REVIEWER_MODEL         default model for every agent (specialists,
                         synthesizer, deduplicator)
  REVIEWER_API_KEY_ENV   name of the environment variable holding the
                         provider API key
  REVIEWER_API_KEY_KEYRING, REVIEWER_API_KEY_ACCOUNT
                         keyring service and account name for the
                         provider API key

Exit status:
  0  success; headless reviews additionally mean no findings
  1  findings (headless reviews) or a runtime error (TUI)
  2  invalid input
  3  runtime failure (headless reviews)
"#;

fn print_help() {
    println!("{HELP_TEXT}");
}

/// The help text, exposed for tests.
#[cfg(test)]
pub(crate) fn print_help_for_test() -> &'static str {
    HELP_TEXT
}

#[cfg(test)]
mod tests;
