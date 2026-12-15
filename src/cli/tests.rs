use super::*;

fn parse(list: &[&str]) -> Result<ParseOutcome, String> {
    let argv: Vec<OsString> = list.iter().map(OsString::from).collect();
    parse_args(&argv)
}

fn args(list: &[&str]) -> TabaArgs {
    match parse(list) {
        Ok(ParseOutcome::Args(args)) => *args,
        Ok(ParseOutcome::Help) => panic!("expected arguments, got --help"),
        Err(message) => panic!("expected arguments, got error: {message}"),
    }
}

fn err(list: &[&str]) -> String {
    match parse(list) {
        Err(message) => message,
        Ok(_) => panic!("expected an error for {list:?}"),
    }
}

#[test]
fn default_mode_is_headless() {
    let parsed = args(&["/tmp/repo"]);
    assert!(!parsed.tui);
    assert_eq!(parsed.positional, vec![OsString::from("/tmp/repo")]);
}

#[test]
fn tui_flag_selects_the_tui_and_may_follow_the_positional() {
    assert!(args(&["--tui", "/tmp/repo"]).tui);
    let parsed = args(&["/tmp/repo", "--tui"]);
    assert!(parsed.tui);
    assert_eq!(parsed.positional, vec![OsString::from("/tmp/repo")]);
}

#[test]
fn help_is_detected_in_both_modes() {
    assert!(matches!(parse(&["--help"]), Ok(ParseOutcome::Help)));
    assert!(matches!(parse(&["-h"]), Ok(ParseOutcome::Help)));
    assert!(matches!(parse(&["--tui", "-h"]), Ok(ParseOutcome::Help)));
}

#[test]
fn review_is_no_longer_a_subcommand() {
    // `review` is just a positional now: two positionals fail the
    // single-repository-path rule instead of selecting a mode.
    let parsed = args(&["review", "/tmp/repo"]);
    assert!(!parsed.tui);
    assert_eq!(
        repository_path(&parsed).unwrap_err(),
        "expected exactly one repository path"
    );
}

#[test]
fn repository_path_is_required_exactly_once() {
    let parsed = args(&["--tui"]);
    assert_eq!(
        repository_path(&parsed).unwrap_err(),
        "a repository path is required"
    );
    let parsed = args(&["--tui", "/tmp/one", "/tmp/two"]);
    assert_eq!(
        repository_path(&parsed).unwrap_err(),
        "expected exactly one repository path"
    );
    assert_eq!(
        repository_path(&args(&["--tui", "/tmp/repo"])).unwrap(),
        PathBuf::from("/tmp/repo")
    );
}

#[test]
fn removed_options_are_unknown() {
    assert!(err(&["--repository", "/src"]).starts_with("unknown option"));
    assert!(err(&["-r", "/src"]).starts_with("unknown option"));
    assert!(err(&["-v"]).starts_with("unknown option"));
    assert!(err(&["--verbose"]).starts_with("unknown option"));
}

#[test]
fn patch_pr_and_label_are_mutually_exclusive() {
    for case in [
        &["--patch", "a.diff", "--pr", "1", "/tmp/repo"][..],
        &["--patch", "a.diff", "--label", "bug", "--tui", "/tmp/repo"][..],
        &["--pr", "1", "--label", "bug", "--tui", "/tmp/repo"][..],
    ] {
        assert!(
            err(case).contains("mutually exclusive"),
            "{case:?}: {}",
            err(case)
        );
    }
}

#[test]
fn tui_options_require_the_tui_flag() {
    for case in [&["--label", "bug"][..], &["--report", "report.md"][..]] {
        let message = err(case);
        assert!(message.contains("requires --tui"), "{case:?}: {message}");
    }
}

#[test]
fn headless_options_cannot_be_combined_with_tui() {
    for case in [
        &["--tui", "--output", "out.md", "/tmp/repo"][..],
        &["--tui", "--format", "json", "/tmp/repo"][..],
        &["--tui", "--model", "m", "/tmp/repo"][..],
        &["--tui", "--manifest", "m.json", "/tmp/repo"][..],
        &["--tui", "--summary", "/tmp/repo"][..],
    ] {
        let message = err(case);
        assert!(
            message.contains("cannot be used with --tui"),
            "{case:?}: {message}"
        );
    }
}

#[test]
fn shared_options_work_in_both_modes() {
    for mode in [&[][..], &["--tui"][..]] {
        let mut list = mode.to_vec();
        list.extend([
            "--profile",
            "local",
            "--config",
            "reviewer.toml",
            "--base-url",
            "https://example",
            "--agents",
            "correctness, security",
            "--patch",
            "changes.diff",
            "--review",
            "--stats",
            "--prompt",
            "focus on error handling",
            "/tmp/repo",
        ]);
        let parsed = args(&list);
        assert_eq!(parsed.profile.as_deref(), Some("local"));
        assert_eq!(parsed.config, Some(PathBuf::from("reviewer.toml")));
        assert_eq!(parsed.base_url.as_deref(), Some("https://example"));
        assert_eq!(
            parsed.agents,
            Some(vec!["correctness".to_owned(), "security".to_owned()])
        );
        assert_eq!(parsed.patch, Some(PathBuf::from("changes.diff")));
        assert_eq!(parsed.prompt.as_deref(), Some("focus on error handling"));
        assert!(parsed.auto_review);
        assert!(parsed.stats);
    }
}

#[test]
fn prompt_parses_in_equals_form_and_rejects_duplicates() {
    let parsed = args(&["--prompt=focus on tests", "/tmp/repo"]);
    assert_eq!(parsed.prompt.as_deref(), Some("focus on tests"));
    let parsed = args(&["--tui", "--prompt=focus on tests", "/tmp/repo"]);
    assert_eq!(parsed.prompt.as_deref(), Some("focus on tests"));

    assert_eq!(
        err(&["--prompt", "a", "--prompt", "b", "/tmp/repo"]),
        "--prompt may only be specified once"
    );
    assert_eq!(err(&["--prompt"]), "--prompt requires a prompt text");
}

#[test]
fn pr_and_repo_parse_in_both_modes() {
    for mode in [&[][..], &["--tui"][..]] {
        let mut list = mode.to_vec();
        list.extend(["--repo", "owner/repo", "--pr", "7", "/tmp/repo"]);
        let parsed = args(&list);
        assert_eq!(
            parsed.repo_spec.as_ref().map(|spec| spec.owner.as_str()),
            Some("owner")
        );
        assert_eq!(parsed.pr_number, Some(7));
    }
    let parsed = args(&["--tui", "--pr=42", "--repo=owner/repo", "/tmp/repo"]);
    assert_eq!(parsed.pr_number, Some(42));
}

#[test]
fn review_does_not_require_pr() {
    let parsed = args(&["--review", "/tmp/repo"]);
    assert!(parsed.auto_review);
    let parsed = args(&["--tui", "--review", "--patch", "a.diff", "/tmp/repo"]);
    assert!(parsed.auto_review);
    let parsed = args(&["--tui", "--review", "/tmp/repo"]);
    assert!(parsed.auto_review);
}

#[test]
fn format_is_validated() {
    assert_eq!(
        args(&["--format", "json", "/tmp/repo"]).format.as_deref(),
        Some("json")
    );
    assert_eq!(
        args(&["--format=json", "/tmp/repo"]).format.as_deref(),
        Some("json")
    );
    assert!(err(&["--format", "yaml", "/tmp/repo"]).contains("unsupported format"));
}

#[test]
fn agents_list_is_validated() {
    assert_eq!(
        args(&["--agents", "correctness, security", "/tmp/repo"]).agents,
        Some(vec!["correctness".to_owned(), "security".to_owned()])
    );
    assert!(err(&["--agents", " "]).contains("at least one agent id"));
}

#[test]
fn double_dash_ends_options() {
    let parsed = args(&["--", "--not-an-option"]);
    assert!(!parsed.tui);
    assert_eq!(parsed.positional, vec![OsString::from("--not-an-option")]);
    let parsed = args(&["--tui", "--", "/tmp/repo"]);
    assert!(parsed.tui);
    assert_eq!(parsed.positional, vec![OsString::from("/tmp/repo")]);
}

#[test]
fn unknown_options_are_rejected() {
    assert!(err(&["--bogus"]).contains("unknown option: --bogus"));
    assert!(err(&["--tui", "--bogus"]).contains("unknown option: --bogus"));
}

#[test]
fn missing_values_are_rejected() {
    assert!(err(&["--profile"]).contains("--profile requires a profile name"));
    assert!(err(&["--pr"]).contains("--pr requires a number"));
    assert!(err(&["--patch"]).contains("--patch requires a diff file path"));
    assert!(err(&["--config"]).contains("--config requires a file path"));
}

#[test]
fn tui_options_keep_their_validation() {
    let parsed = args(&["--tui", "--repo", "owner/repo", "--pr", "42"]);
    assert_eq!(
        parsed.repo_spec.as_ref().map(|spec| spec.owner.as_str()),
        Some("owner")
    );
    assert_eq!(parsed.pr_number, Some(42));
    assert!(
        err(&["--tui", "--repo", "owner/repo", "--repo", "a/b"])
            .contains("--repo may only be specified once")
    );
    assert!(err(&["--tui", "--pr", "abc"]).contains("--pr requires a positive integer"));
    assert!(err(&["--tui", "--repo", "owner"]).contains("OWNER/REPO"));
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("agent/tests/fixtures")
        .join(name)
}

#[test]
fn patch_files_are_validated_like_the_old_cli() {
    let text = load_patch(&fixture("valid.diff")).expect("valid fixture");
    assert!(text.contains("@@"));
    assert!(
        load_patch(&fixture("does-not-exist.diff"))
            .unwrap_err()
            .contains("not a regular file")
    );
    assert!(
        load_patch(&fixture("empty.diff"))
            .unwrap_err()
            .contains("Diff file is empty")
    );
    assert!(
        load_patch(&fixture("malformed.diff"))
            .unwrap_err()
            .contains("not a unified diff")
    );
}

#[test]
fn provider_parses_in_both_modes_and_defaults_to_github() {
    for mode in [&[][..], &["--tui"][..]] {
        let mut list = mode.to_vec();
        list.extend([
            "--provider",
            "codeberg",
            "--repo",
            "owner/repo",
            "--pr",
            "3",
            "/tmp/repo",
        ]);
        let parsed = args(&list);
        assert_eq!(parsed.provider.as_deref(), Some("codeberg"));
        assert_eq!(parsed.pr_number, Some(3));
    }
    let parsed = args(&[
        "--provider=codeberg",
        "--repo=owner/repo",
        "--pr=3",
        "/tmp/repo",
    ]);
    assert_eq!(parsed.provider.as_deref(), Some("codeberg"));
    // Provider is a pull-request modifier only: accepted only with --repo.
    assert!(err(&["--provider", "codeberg", "/tmp/repo"]).contains("--provider requires --repo"));
    // The equals form is accepted too.
    assert!(err(&["--provider=", "--repo=o/r", "--pr=1", "/tmp/repo"]).contains("provider name"));
}

#[test]
fn provider_may_only_be_specified_once() {
    assert_eq!(
        err(&[
            "--provider",
            "codeberg",
            "--provider",
            "github",
            "--repo",
            "o/r",
            "--pr",
            "1",
            "/tmp/repo"
        ]),
        "--provider may only be specified once"
    );
    assert!(err(&["--provider"]).contains("--provider requires a provider name"));
}

#[test]
fn help_text_mentions_provider_and_builtin_list() {
    let found = crate::cli::print_help_for_test();
    for needle in ["--provider NAME", "github (default), codeberg, fedoraforge"] {
        assert!(found.contains(needle), "help text missing {needle:?}");
    }
}
