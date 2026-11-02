//! CLI argument parsing, input validation, and exit-code mapping.
//!
//! Validation rules mirror `scripts/review-diff` exactly: violations
//! exit `2` before any pipeline work. Runtime failures exit `3`.

use std::path::PathBuf;

use reviewer::{ReviewRequest, diff, resolve_provider, run_review};

/// Exit codes per `docs/review-format.md`.
pub const EXIT_OK: i32 = 0;
pub const EXIT_FINDINGS: i32 = 1;
pub const EXIT_INVALID_INPUT: i32 = 2;
pub const EXIT_RUNTIME_FAILURE: i32 = 3;

#[derive(Debug, PartialEq)]
pub struct Args {
    pub diff_file: PathBuf,
    pub repository: PathBuf,
    pub output: Option<PathBuf>,
    pub config: Option<PathBuf>,
    pub format: String,
    pub verbose: bool,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub manifest: Option<PathBuf>,
    /// Specialist subset (agent ids), or None for all enabled.
    pub agents: Option<Vec<String>>,
    /// Configuration profile name.
    pub profile: Option<String>,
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

fn usage() -> String {
    "Usage: reviewer review [--repository DIR] [--output FILE] [--config FILE] \
     [--base-url URL] [--model MODEL] [--profile NAME] [--manifest FILE] \
     [--agents a,b,c] [--format md] [--verbose] DIFF_FILE"
        .to_owned()
}

pub fn print_usage() {
    eprintln!("{}", usage());
}

/// Parse and validate arguments. All invalid-input paths return
/// `CliError::InvalidInput` (exit `2`) before any I/O beyond validation.
/// A leading `review` subcommand is accepted and optional.
pub fn parse_args(argv: &[String]) -> Result<Args, CliError> {
    let invalid = |msg: String| Err(CliError::InvalidInput(msg));
    let mut rest: &[String] = argv;
    if rest.first().is_some_and(|a| a == "review") {
        rest = &rest[1..];
    }
    let mut diff_file: Option<PathBuf> = None;
    let mut repository: PathBuf = std::env::var("REVIEW_REPOSITORY")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."));
    let mut output: Option<PathBuf> = None;
    let mut config: Option<PathBuf> = None;
    let mut format = "md".to_owned();
    let mut verbose = false;
    let mut base_url: Option<String> = None;
    let mut model: Option<String> = None;
    let mut manifest: Option<PathBuf> = None;
    let mut agents: Option<Vec<String>> = None;
    let mut profile: Option<String> = None;

    let mut it = rest.iter();
    while let Some(arg) = it.next() {
        let value =
            |it: &mut std::slice::Iter<'_, String>, flag: &str| -> Result<String, CliError> {
                it.next()
                    .cloned()
                    .ok_or_else(|| CliError::InvalidInput(format!("{flag} requires a value")))
            };
        match arg.as_str() {
            "--help" | "-h" => return invalid(usage()),
            "--repository" | "-r" => repository = PathBuf::from(value(&mut it, arg)?),
            "--output" | "-o" => output = Some(PathBuf::from(value(&mut it, arg)?)),
            "--config" | "-c" => config = Some(PathBuf::from(value(&mut it, arg)?)),
            "--format" | "-f" => {
                format = value(&mut it, arg)?;
                if format != "md" && format != "json" {
                    return invalid(format!(
                        "unsupported format: {format} (supported: md, json)"
                    ));
                }
            }
            "--base-url" => base_url = Some(value(&mut it, arg)?),
            "--model" | "-m" => model = Some(value(&mut it, arg)?),
            "--manifest" => manifest = Some(PathBuf::from(value(&mut it, arg)?)),
            "--profile" | "-p" => profile = Some(value(&mut it, arg)?),
            "--agents" | "-a" => {
                let list = value(&mut it, arg)?;
                let parsed: Vec<String> = list
                    .split(',')
                    .map(|id| id.trim().to_owned())
                    .filter(|id| !id.is_empty())
                    .collect();
                if parsed.is_empty() {
                    return invalid("--agents requires at least one agent id".to_owned());
                }
                agents = Some(parsed);
            }
            "--verbose" | "-v" => verbose = true,
            other if other.starts_with("--") => {
                return invalid(format!("Unknown option: {other}"));
            }
            positional => {
                if diff_file.is_some() {
                    return invalid("Exactly one diff file must be supplied.".to_owned());
                }
                diff_file = Some(PathBuf::from(positional));
            }
        }
    }

    let diff_file = match diff_file {
        Some(path) => path,
        None => return invalid(usage()),
    };

    if !repository.is_dir() {
        return invalid(format!(
            "Repository is not a directory: {}",
            repository.display()
        ));
    }
    let repository = repository.canonicalize().map_err(|_| {
        CliError::InvalidInput(format!(
            "Unable to resolve repository directory: {}",
            repository.display()
        ))
    })?;

    if !diff_file.is_file() {
        return invalid(format!(
            "Diff file is not a regular file: {}",
            diff_file.display()
        ));
    }
    let diff_text = std::fs::read_to_string(&diff_file).map_err(|_| {
        CliError::InvalidInput(format!(
            "Diff file is not readable: {}",
            diff_file.display()
        ))
    })?;
    if diff_text.trim().is_empty() {
        return invalid(format!("Diff file is empty: {}", diff_file.display()));
    }
    if !diff::has_diff_structure(&diff_text) {
        return invalid(format!(
            "Input is not a unified diff with file and hunk headers: {}",
            diff_file.display()
        ));
    }

    if let Some(out) = &output {
        if let Some(parent) = out.parent() {
            if !parent.as_os_str().is_empty() && !parent.is_dir() {
                return invalid(format!(
                    "Output directory does not exist: {}",
                    parent.display()
                ));
            }
        }
    }

    Ok(Args {
        diff_file,
        repository,
        output,
        config,
        format,
        verbose,
        base_url,
        model,
        manifest,
        agents,
        profile,
    })
}

/// Execute a validated run. Returns the process exit code.
pub fn run(args: &Args) -> i32 {
    match run_inner(args) {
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

fn run_inner(args: &Args) -> Result<i32, CliError> {
    let profile = args.profile.clone().or_else(|| {
        std::env::var("REVIEWER_PROFILE")
            .ok()
            .filter(|value| !value.is_empty())
    });
    let mut config = reviewer::Config::load(args.config.as_deref(), profile.as_deref())
        .map_err(|e| CliError::InvalidInput(format!("Invalid configuration: {e}")))?;
    if let Some(url) = &args.base_url {
        config.base_url = Some(url.clone());
    }
    if let Some(model) = &args.model {
        config.specialist_model = Some(model.clone());
    }
    // Configuration problems are exit 2, before any agent runs.
    resolve_provider(&config)
        .map_err(|e| CliError::InvalidInput(format!("Invalid configuration: {e}")))?;

    let diff_text = std::fs::read_to_string(&args.diff_file).map_err(|_| {
        CliError::Runtime(format!(
            "Unable to read diff file: {}",
            args.diff_file.display()
        ))
    })?;

    let request = ReviewRequest {
        diff_text,
        repository: args.repository.clone(),
        config,
        agents: args.agents.clone(),
    };
    let outcome =
        run_review(&request, None).map_err(|e| CliError::Runtime(format!("Review failed: {e}")))?;
    let content = if args.format == "json" {
        outcome.report.render_json()
    } else {
        outcome.report.render_markdown()
    };

    match &args.output {
        Some(path) => std::fs::write(path, content)
            .map_err(|e| CliError::Runtime(format!("Unable to write output file: {e}")))?,
        None => print!("{content}"),
    }
    if let Some(path) = &args.manifest {
        std::fs::write(path, outcome.manifest.render_json())
            .map_err(|e| CliError::Runtime(format!("Unable to write manifest file: {e}")))?;
    }

    if args.verbose {
        eprintln!(
            "reviewer: Result: {} ({}) — {} finding(s), {} question(s)",
            outcome.report.verdict.label(),
            outcome.report.verdict,
            outcome.report.findings.len(),
            outcome.report.questions.len()
        );
    }
    Ok(if outcome.report.has_confirmed_findings() {
        EXIT_FINDINGS
    } else {
        EXIT_OK
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn tmp() -> tempfile::TempDir {
        tempfile::tempdir().expect("tempdir")
    }

    fn write_fixture(dir: &Path, name: &str) -> PathBuf {
        let src = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
        let dst = dir.join(name);
        std::fs::copy(&src, &dst).expect("copy fixture");
        dst
    }

    fn args(diff: &Path, extra: &[&str]) -> Vec<String> {
        let mut argv: Vec<String> = extra.iter().map(|s| s.to_string()).collect();
        argv.push(diff.display().to_string());
        argv
    }

    #[test]
    fn review_subcommand_is_accepted() {
        let dir = tmp();
        let diff = write_fixture(dir.path(), "valid.diff");
        let mut argv = vec!["review".to_owned()];
        argv.extend(args(&diff, &["-r", dir.path().to_str().unwrap()]));
        let parsed = parse_args(&argv).expect("valid with subcommand");
        assert_eq!(parsed.diff_file, diff);
    }

    #[test]
    fn missing_diff_file_is_invalid_input() {
        let err = parse_args(&[]).unwrap_err();
        assert!(matches!(err, CliError::InvalidInput(_)));
    }

    #[test]
    fn two_positionals_are_rejected() {
        let dir = tmp();
        let diff = write_fixture(dir.path(), "valid.diff");
        let mut argv = args(&diff, &[]);
        argv.push("second.diff".to_owned());
        let err = parse_args(&argv).unwrap_err();
        assert!(err.to_string().contains("Exactly one diff file"));
    }

    #[test]
    fn empty_and_malformed_diffs_are_invalid() {
        let dir = tmp();
        for name in ["empty.diff", "malformed.diff"] {
            let diff = write_fixture(dir.path(), name);
            let err = parse_args(&args(&diff, &[])).unwrap_err();
            assert!(matches!(err, CliError::InvalidInput(_)), "{name}");
        }
    }

    #[test]
    fn valid_diff_with_repository_parses() {
        let dir = tmp();
        let diff = write_fixture(dir.path(), "valid.diff");
        let parsed = parse_args(&args(
            &diff,
            &["--repository", dir.path().to_str().unwrap()],
        ))
        .expect("valid");
        assert_eq!(parsed.repository, dir.path().canonicalize().unwrap());
        assert_eq!(parsed.format, "md");
    }

    #[test]
    fn missing_repository_is_invalid() {
        let dir = tmp();
        let diff = write_fixture(dir.path(), "valid.diff");
        let err = parse_args(&args(&diff, &["--repository", "/nonexistent-dir-xyz"])).unwrap_err();
        assert!(err.to_string().contains("Repository is not a directory"));
    }

    #[test]
    fn missing_output_directory_is_invalid() {
        let dir = tmp();
        let diff = write_fixture(dir.path(), "valid.diff");
        let err = parse_args(&args(
            &diff,
            &["--output", "/nonexistent-dir-xyz/review.md"],
        ))
        .unwrap_err();
        assert!(err.to_string().contains("Output directory does not exist"));
    }

    #[test]
    fn json_format_is_accepted() {
        let dir = tmp();
        let diff = write_fixture(dir.path(), "valid.diff");
        let parsed = parse_args(&args(&diff, &["--format", "json"])).unwrap();
        assert_eq!(parsed.format, "json");
        let err = parse_args(&args(&diff, &["--format", "yaml"])).unwrap_err();
        assert!(err.to_string().contains("unsupported format"));
    }

    #[test]
    fn unknown_option_is_rejected() {
        let dir = tmp();
        let diff = write_fixture(dir.path(), "valid.diff");
        let err = parse_args(&args(&diff, &["--bogus"])).unwrap_err();
        assert!(err.to_string().contains("Unknown option"));
    }

    #[test]
    fn profile_flag_parses() {
        let dir = tmp();
        let diff = write_fixture(dir.path(), "valid.diff");
        let parsed = parse_args(&args(&diff, &["--profile", "local"])).unwrap();
        assert_eq!(parsed.profile.as_deref(), Some("local"));
    }

    #[test]
    fn agents_flag_parses_comma_list() {
        let dir = tmp();
        let diff = write_fixture(dir.path(), "valid.diff");
        let parsed = parse_args(&args(&diff, &["--agents", "correctness, security"])).unwrap();
        assert_eq!(
            parsed.agents,
            Some(vec!["correctness".to_owned(), "security".to_owned()])
        );
        let err = parse_args(&args(&diff, &["--agents", " "])).unwrap_err();
        assert!(err.to_string().contains("at least one agent"));
    }

    #[test]
    fn run_without_provider_is_config_error() {
        let dir = tmp();
        let diff = write_fixture(dir.path(), "valid.diff");
        let out = dir.path().join("review.md");
        let parsed = parse_args(&args(
            &diff,
            &[
                "--output",
                out.to_str().unwrap(),
                "-r",
                dir.path().to_str().unwrap(),
            ],
        ))
        .unwrap();
        // No provider configured in an empty temp config: exit 2, no report.
        let empty_config = dir.path().join("empty.toml");
        std::fs::write(&empty_config, "").unwrap();
        let parsed = Args {
            config: Some(empty_config),
            ..parsed
        };
        assert_eq!(run(&parsed), EXIT_INVALID_INPUT);
        assert!(!out.exists());
    }
}
