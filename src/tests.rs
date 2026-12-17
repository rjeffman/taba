use std::{
    collections::HashMap,
    fs,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use git2::{Repository, Signature};

use super::{
    App, Color, CommentSide, EntryKind, FjFile, FjIssueSummary, FjPull, FjReview, FjReviewComment,
    LaunchOptions, MIN_TERMINAL_HEIGHT, Pane, PrCommentAnchor, PrCommit, PrData, PrFile, PrLabel,
    PrReviewComment, ProfileChoice, Rect, absorb_forgejo_review_comments, align_file_lines,
    build_patch_summary, comment_sinks, forgejo_files, label_foreground, mark_pr_comments,
    modal_close_rect, parse_github_color, parse_pr_spec, parse_repo_spec, pr_file_change,
    pr_file_has_comment, pr_header_height, pr_snapshot, provider, review_thread_for_row,
    sanitize_terminal_text, ui_areas, wrap::WrapMode,
};

struct TempDirectory(PathBuf);

impl TempDirectory {
    fn new() -> Self {
        // Parallel test threads can observe the same nanosecond
        // under load; a per-process counter keeps every directory
        // unique even then.
        static SEQUENCE: AtomicUsize = AtomicUsize::new(0);
        let unique = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "code-reviewer-{}-{nanos}-{unique}",
            std::process::id()
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Isolate configuration loading from the user's environment: hold the
/// reviewer config-load lock (serializing tests that mutate process
/// state) and point the global `~/.config/reviewer/reviewer.toml` slot
/// at a nonexistent path, so only the project/explicit config file
/// under test is loaded. The slot is restored and the lock released
/// when the guard drops.
pub(crate) struct ReviewerConfigGuard(#[allow(dead_code)] std::sync::MutexGuard<'static, ()>);

pub(crate) fn isolate_reviewer_config() -> ReviewerConfigGuard {
    let guard = reviewer::config::CONFIG_LOAD_LOCK.lock().unwrap();
    reviewer::config::GLOBAL_CONFIG_FILE_OVERRIDE
        .lock()
        .unwrap()
        .replace(std::path::PathBuf::from(
            "/nonexistent-global-reviewer.toml",
        ));
    ReviewerConfigGuard(guard)
}

impl Drop for ReviewerConfigGuard {
    fn drop(&mut self) {
        reviewer::config::GLOBAL_CONFIG_FILE_OVERRIDE
            .lock()
            .unwrap()
            .take();
    }
}

#[test]
fn terminal_control_characters_are_rendered_as_text() {
    assert_eq!(
        sanitize_terminal_text("subject\n\u{1b}[31mred\u{7}"),
        "subject\n\\u{001b}[31mred\\u{0007}"
    );
}

#[test]
fn parses_public_pr_identifiers() {
    let repo = parse_repo_spec("octocat/hello-world").unwrap();
    let pr = parse_pr_spec(provider::test_spec_github(), &repo, "42").unwrap();
    assert_eq!(pr.owner, "octocat");
    assert_eq!(pr.repository, "hello-world");
    assert_eq!(pr.number, 42);
    assert!(parse_repo_spec("octocat").is_err());
    assert!(parse_pr_spec(provider::test_spec_github(), &repo, "0").is_err());
}

#[test]
fn review_comment_lines_are_marked_on_the_matching_side() {
    let mut rows = align_file_lines(&["old".to_owned()], &["new".to_owned()]);
    let mut comments = HashMap::new();
    comments.insert(
        "src/file.rs".to_owned(),
        vec![
            PrCommentAnchor {
                line: 1,
                side: CommentSide::Left,
            },
            PrCommentAnchor {
                line: 1,
                side: CommentSide::Right,
            },
        ],
    );
    let pr = PrData {
        owner: "owner".to_owned(),
        repository: "repo".to_owned(),
        number: 1,
        head_sha: "head".to_owned(),
        base_sha: "base".to_owned(),
        base_branch: None,
        title: "PR title".to_owned(),
        description: String::new(),
        author: "author".to_owned(),
        created_at: "2026-01-01".to_owned(),
        url: "https://github.com/owner/repo/pull/1".to_owned(),
        commits: Vec::new(),
        files: Vec::new(),
        labels: Vec::new(),
        comments,
        review_comments: HashMap::new(),
        review_comment_counts: HashMap::new(),
        client: reqwest::blocking::Client::new(),
        provider: provider::test_spec_github(),
        provider_token: None,
    };
    mark_pr_comments(&mut rows, "src/file.rs", "head", &pr);
    assert!(rows[0].original_has_comment);
    assert!(rows[0].modified_has_comment);
    assert!(
        build_patch_summary(&rows, "src/file.rs", &crate::review::ReviewState::default())[1]
            .commented
    );
}

#[test]
fn review_comment_modal_groups_replies_into_a_thread() {
    let rows = align_file_lines(&["before".to_owned()], &["after".to_owned()]);
    let comments = vec![
        PrReviewComment {
            id: 10,
            in_reply_to_id: None,
            line: Some(1),
            side: CommentSide::Right,
            body: "Please clarify this change.".to_owned(),
            author: "reviewer".to_owned(),
            created_at: "2026-10-27T10:00:00Z".to_owned(),
            url: "https://github.com/owner/repo/pull/1#discussion_r10".to_owned(),
        },
        PrReviewComment {
            id: 11,
            in_reply_to_id: Some(10),
            line: Some(1),
            side: CommentSide::Right,
            body: "Updated with more detail.".to_owned(),
            author: "author".to_owned(),
            created_at: "2026-10-27T11:00:00Z".to_owned(),
            url: "https://github.com/owner/repo/pull/1#discussion_r11".to_owned(),
        },
    ];
    let (line, thread) = review_thread_for_row(&comments, &rows[0]).unwrap();
    assert_eq!(line, 1);
    assert!(thread.contains("    Please clarify this change."));
    assert!(thread.contains("    ------"));
    assert!(thread.contains("    ↳ author"));
    assert!(thread.contains("        Updated with more detail."));
}

#[test]
fn github_label_color_is_parsed_for_a_badge_background() {
    let background = parse_github_color("ff0000");
    assert_eq!(background, Color::Rgb(255, 0, 0));
    assert_eq!(label_foreground(background), Color::White);
}

#[test]
fn panes_keep_five_content_rows_at_supported_terminal_heights() {
    for height in MIN_TERMINAL_HEIGHT..80 {
        let areas = ui_areas(Rect::new(0, 0, 120, height), 0);
        for pane in [
            areas.commits,
            areas.files,
            areas.patch,
            areas.original,
            areas.modified,
        ] {
            assert!(pane.height.saturating_sub(2) >= 5, "height={height}");
        }
    }
}

#[test]
fn pr_mode_reserves_a_bordered_header_pane_above_the_panes() {
    let temp = TempDirectory::new();
    let repo = Repository::init(&temp.0).unwrap();
    let app = App::new(&repo, None, &LaunchOptions::default()).unwrap();
    assert_eq!(pr_header_height(&app), 0);
    drop(app);

    let areas = ui_areas(Rect::new(0, 0, 120, MIN_TERMINAL_HEIGHT + 6), 6);
    assert_eq!(areas.header.height, 6);
    assert_eq!(areas.header.y, 0);
    assert_eq!(areas.status.y, MIN_TERMINAL_HEIGHT + 6 - 1);
    for pane in [
        areas.commits,
        areas.files,
        areas.patch,
        areas.original,
        areas.modified,
    ] {
        assert!(pane.y >= 6);
        assert!(pane.height.saturating_sub(2) >= 5);
    }
}

#[test]
fn worktree_entries_precede_history_and_selection_updates_details() {
    let temp = TempDirectory::new();
    let repo = Repository::init(&temp.0).unwrap();

    let original = "line 1\nline 2\nline 3\nline 4\nbefore\nline 6\nline 7\nline 8\nline 9\nline 10\nline 11\nline 12\nline 13\nbefore 2\nline 15\n";
    let modified = "line 1\nline 2\nline 3\nline 4\ncommitted version\nline 6\nline 7\nline 8\nline 9\nline 10\nline 11\nline 12\nline 13\ncommitted version 2\nline 15\n";
    fs::write(temp.0.join("tracked.txt"), original).unwrap();
    let mut index = repo.index().unwrap();
    index.add_path(std::path::Path::new("tracked.txt")).unwrap();
    index.write().unwrap();
    let tree_id = index.write_tree().unwrap();
    let tree = repo.find_tree(tree_id).unwrap();
    let signature = Signature::now("TUI Test", "tui@example.com").unwrap();
    let initial_id = repo
        .commit(
            Some("HEAD"),
            &signature,
            &signature,
            "Initial commit\n\nCommit body",
            &tree,
            &[],
        )
        .unwrap();

    fs::write(temp.0.join("tracked.txt"), modified).unwrap();
    let mut index = repo.index().unwrap();
    index.add_path(std::path::Path::new("tracked.txt")).unwrap();
    index.write().unwrap();
    let tree_id = index.write_tree().unwrap();
    let tree = repo.find_tree(tree_id).unwrap();
    let initial_commit = repo.find_commit(initial_id).unwrap();
    repo.commit(
        Some("HEAD"),
        &signature,
        &signature,
        "Modify tracked file",
        &tree,
        &[&initial_commit],
    )
    .unwrap();

    fs::write(temp.0.join("tracked.txt"), "after\n").unwrap();
    fs::write(temp.0.join("staged.txt"), "staged\n").unwrap();
    let mut index = repo.index().unwrap();
    index.add_path(std::path::Path::new("staged.txt")).unwrap();
    index.write().unwrap();
    fs::write(temp.0.join("untracked.txt"), "untracked\n").unwrap();

    let mut app = App::new(&repo, None, &LaunchOptions::default()).unwrap();
    assert_eq!(app.entries[0].label, "UNSTAGED");
    assert_eq!(app.entries[1].label, "STAGED");
    assert_eq!(app.entries.len(), 4);

    let EntryKind::Unstaged(changes) = &app.entries[0].kind else {
        panic!("first entry should represent unstaged changes");
    };
    assert_eq!(changes.len(), 2);
    assert!(app.message().contains("tracked.txt"));
    assert!(app.message().contains("untracked.txt"));

    app.move_selection(1, &repo).unwrap();
    assert!(app.highlight_rx.is_some());
    assert!(app.message().contains("staged.txt"));
    assert_eq!(app.files.len(), 1);
    assert_eq!(app.files[0].path, "staged.txt");
    app.move_selection(1, &repo).unwrap();
    assert!(app.message().contains("Modify tracked file"));
    assert_eq!(app.files.len(), 1);
    assert_eq!(app.files[0].path, "tracked.txt");
    assert_eq!(app.files[0].code, 'M');
    assert_eq!(app.diff_rows.len(), 15);
    assert_eq!(app.diff_rows[4].original_text, "before");
    assert_eq!(app.diff_rows[4].modified_text, "committed version");
    assert!(app.diff_rows[4].original_changed);
    assert!(app.diff_rows[4].modified_changed);
    assert_eq!(app.diff_vertical, 2);
    assert!(app.patch_lines[0].text.contains("+2 / -2 lines"));
    assert_eq!(app.patch_lines[1].text, "@@ -2,7 +2,7 @@");
    assert_eq!(app.patch_lines[2].text, "@@ -11,5 +11,5 @@");
    app.active_pane = Pane::Patch;
    app.handle_key(KeyCode::Down, &repo).unwrap();
    assert_eq!(app.selected_patch, 2);
    assert_eq!(app.diff_vertical, 10);
    let second_changed_row = app
        .diff_rows
        .iter()
        .enumerate()
        .filter(|(_, row)| row.original_changed || row.modified_changed)
        .nth(1)
        .unwrap()
        .0;
    assert_eq!(app.diff_vertical as usize + 3, second_changed_row);
    app.handle_key(KeyCode::Enter, &repo).unwrap();
    assert_eq!(app.active_pane, Pane::Code);
    app.handle_key(KeyCode::Down, &repo).unwrap();
    assert_eq!(app.selected_code_row, 14);
    assert_eq!(app.diff_vertical, 10);
    app.handle_key(KeyCode::Down, &repo).unwrap();
    assert_eq!(app.selected_code_row, 14);
    assert_eq!(app.diff_vertical, 10);
    app.handle_key(KeyCode::BackTab, &repo).unwrap();
    assert_eq!(app.active_pane, Pane::Patch);
    app.active_pane = Pane::Commits;
    app.handle_key(KeyCode::Enter, &repo).unwrap();
    assert!(
        app.modal
            .as_ref()
            .unwrap()
            .message
            .contains("Modify tracked file")
    );
    app.handle_key(KeyCode::Down, &repo).unwrap();
    assert_eq!(app.modal.as_ref().unwrap().scroll, 1);
    app.handle_key(KeyCode::Esc, &repo).unwrap();
    assert!(app.modal.is_none());

    app.move_selection(1, &repo).unwrap();
    assert!(app.message().contains("Initial commit"));
    assert!(app.message().contains("Commit body"));
    assert_eq!(app.files.len(), 1);
    assert_eq!(app.files[0].path, "tracked.txt");
    assert_eq!(app.files[0].code, 'A');

    let areas = ui_areas(Rect::new(0, 0, 120, 120), 0);
    let commit_click = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: areas.commits.x + 1,
        row: areas.commits.y + 4,
        modifiers: KeyModifiers::NONE,
    };
    app.handle_mouse(commit_click, &areas, &repo).unwrap();
    app.handle_mouse(commit_click, &areas, &repo).unwrap();
    assert!(app.modal.as_ref().unwrap().close_button);
    let close_button = modal_close_rect(areas.content).unwrap();
    app.handle_mouse(
        MouseEvent {
            column: close_button.x,
            row: close_button.y,
            ..commit_click
        },
        &areas,
        &repo,
    )
    .unwrap();
    assert!(app.modal.is_none());

    app.move_selection(isize::MIN, &repo).unwrap();
    let file_click = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: areas.files.x + 1,
        row: areas.files.y + 2,
        modifiers: KeyModifiers::NONE,
    };
    app.handle_mouse(file_click, &areas, &repo).unwrap();
    assert_eq!(app.selected_file, 1);
    assert!(app.highlight_rx.is_some());
    app.handle_mouse(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: areas.patch.x + 1,
            row: areas.patch.y + 2,
            modifiers: KeyModifiers::NONE,
        },
        &areas,
        &repo,
    )
    .unwrap();
    assert_eq!(app.active_pane, Pane::Patch);
    assert_eq!(app.selected_patch, 1);
    app.handle_mouse(
        MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: areas.original.x + 1,
            row: areas.original.y + 1,
            modifiers: KeyModifiers::NONE,
        },
        &areas,
        &repo,
    )
    .unwrap();
    assert_eq!(app.selected_code_row, 0);
    assert_eq!(app.diff_vertical, 0);

    app.handle_mouse(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: areas.files.x + 1,
            row: areas.files.y + 1,
            modifiers: KeyModifiers::NONE,
        },
        &areas,
        &repo,
    )
    .unwrap();
    app.code_viewport_height = usize::from(areas.original.height.saturating_sub(2));
    let previous_scroll = app.diff_vertical;
    app.handle_mouse(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: areas.original.x + 1,
            row: areas.original.y + 5,
            modifiers: KeyModifiers::NONE,
        },
        &areas,
        &repo,
    )
    .unwrap();
    assert_eq!(app.selected_code_row, usize::from(previous_scroll) + 4);
    assert_eq!(app.diff_vertical, previous_scroll);

    let mut pr_app = App::new(
        &repo,
        Some(PrData {
            owner: "octocat".to_owned(),
            number: 1,
            repository: "hello-world".to_owned(),
            head_sha: "0123456789abcdef0123456789abcdef01234567".to_owned(),
            base_sha: "fedcba9876543210fedcba9876543210fedcba98".to_owned(),
            base_branch: None,
            title: "Test PR".to_owned(),
            description: String::new(),
            author: "octocat".to_owned(),
            created_at: "2026-10-27".to_owned(),
            url: "https://github.com/octocat/hello-world/pull/1".to_owned(),
            commits: vec![PrCommit {
                sha: "0123456789abcdef0123456789abcdef01234567".to_owned(),
                message: "PR-only commit".to_owned(),
            }],
            files: vec![PrFile {
                filename: "pr-file.rs".to_owned(),
                previous_filename: None,
                status: "added".to_owned(),
                additions: 1,
                deletions: 0,
                patch: Some("@@ -0,0 +1 @@\n+fn from_pr() {}".to_owned()),
            }],
            labels: Vec::new(),
            comments: HashMap::new(),
            review_comments: HashMap::from([(
                "pr-file.rs".to_owned(),
                vec![PrReviewComment {
                    id: 100,
                    in_reply_to_id: None,
                    line: Some(1),
                    side: CommentSide::Right,
                    body: "Review note".to_owned(),
                    author: "reviewer".to_owned(),
                    created_at: "2026-10-27T12:00:00Z".to_owned(),
                    url: "https://github.com/owner/repo/pull/1#discussion_r100".to_owned(),
                }],
            )]),
            review_comment_counts: HashMap::from([(
                "0123456789abcdef0123456789abcdef01234567".to_owned(),
                2,
            )]),
            client: reqwest::blocking::Client::new(),
            provider: provider::test_spec_github(),
            provider_token: None,
        }),
        &LaunchOptions::default(),
    )
    .unwrap();
    assert_eq!(pr_app.entries.len(), 1);
    assert!(pr_app.entries[0].label.contains("PR-only commit"));
    assert!(pr_app.entries[0].label.contains("💬 2"));
    assert!(
        !pr_app
            .entries
            .iter()
            .any(|entry| entry.label.contains("Initial commit"))
    );
    assert!(!pr_app.entries.iter().any(|entry| entry.label == "UNSTAGED"));
    assert!(!pr_app.entries.iter().any(|entry| entry.label == "STAGED"));
    pr_app.selected = 0;
    pr_app.files = pr_app
        .pr
        .as_ref()
        .unwrap()
        .files
        .iter()
        .map(pr_file_change)
        .collect();
    assert_eq!(pr_app.files.len(), 1);
    assert_eq!(pr_app.files[0].path, "pr-file.rs");
    assert!(pr_file_has_comment(&pr_app, &pr_app.files[0]));
}

#[test]
fn profile_selector_lists_selects_and_applies_profiles() {
    let temp = TempDirectory::new();
    let repo = Repository::init(&temp.0).unwrap();

    // No profiles in an empty repository configuration: the
    // selector still opens with the base configuration entry.
    // Run from the temp directory so reviewer.toml discovery
    // cannot pick up a configuration from the working tree.
    let _config_guard = isolate_reviewer_config();
    let original_dir = std::env::current_dir().unwrap();
    std::env::set_current_dir(&temp.0).unwrap();
    let mut app = App::new(&repo, None, &LaunchOptions::default()).unwrap();
    std::env::set_current_dir(original_dir).unwrap();
    assert_eq!(app.profile, ProfileChoice::Auto);
    assert!(app.available_profiles.is_empty());
    app.handle_key(KeyCode::Char('P'), &repo).unwrap();
    assert!(app.profile_selector.is_some());
    app.handle_key(KeyCode::Down, &repo).unwrap(); // clamped
    app.handle_key(KeyCode::Enter, &repo).unwrap();
    assert!(app.profile_selector.is_none());
    assert_eq!(app.profile, ProfileChoice::Base); // base configuration

    // Simulated available profiles (a reviewer.toml with two
    // profiles): the selector lists base + both, `↓` + `Enter`
    // applies the first profile.
    app.available_profiles = vec!["fast".to_owned(), "slow".to_owned()];
    app.handle_key(KeyCode::Char('P'), &repo).unwrap();
    app.handle_key(KeyCode::Down, &repo).unwrap(); // base -> fast
    app.handle_key(KeyCode::Enter, &repo).unwrap();
    assert_eq!(app.profile, ProfileChoice::Named("fast".to_owned()));

    // Esc cancels without changing the selection.
    app.handle_key(KeyCode::Char('P'), &repo).unwrap();
    app.handle_key(KeyCode::Up, &repo).unwrap(); // fast -> base
    app.handle_key(KeyCode::Esc, &repo).unwrap();
    assert!(app.profile_selector.is_none());
    assert_eq!(app.profile, ProfileChoice::Named("fast".to_owned()));

    // Selecting the base entry clears the override.
    app.handle_key(KeyCode::Char('P'), &repo).unwrap();
    app.handle_key(KeyCode::Home, &repo).unwrap();
    app.handle_key(KeyCode::Enter, &repo).unwrap();
    assert_eq!(app.profile, ProfileChoice::Base);
}

#[test]
fn help_modal_opens_scrolls_and_closes() {
    let temp = TempDirectory::new();
    let repo = Repository::init(&temp.0).unwrap();
    let mut app = App::new(&repo, None, &LaunchOptions::default()).unwrap();

    // `h` opens the shortcuts modal with every section present.
    app.handle_key(KeyCode::Char('h'), &repo).unwrap();
    let modal = app.modal.as_ref().expect("help modal open");
    assert_eq!(modal.title, "Keyboard shortcuts");
    assert!(modal.message.contains("Ctrl+R"), "{}", modal.message);
    assert!(modal.message.contains("Tab / Shift+Tab"));
    assert!(modal.message.contains('P'));
    assert!(modal.close_button);

    // While open, keys only scroll the modal; `h` re-toggles it
    // closed the same way Esc does.
    let scroll_before = app.modal.as_ref().unwrap().scroll;
    app.handle_key(KeyCode::PageDown, &repo).unwrap();
    assert!(app.modal.as_ref().unwrap().scroll > scroll_before);
    app.handle_key(KeyCode::Char('h'), &repo).unwrap();
    assert!(app.modal.is_none());

    // Esc closes it too.
    app.handle_key(KeyCode::Char('h'), &repo).unwrap();
    assert!(app.modal.is_some());
    app.handle_key(KeyCode::Esc, &repo).unwrap();
    assert!(app.modal.is_none());
}

#[test]
fn launch_prompt_seeds_review_and_prompt_window() {
    let temp = TempDirectory::new();
    let repo = Repository::init(&temp.0).unwrap();

    // `--tui --prompt` seeds the review prompt; the Ctrl+P window
    // opens pre-filled with it (trimmed).
    let launch = LaunchOptions {
        extra_prompt: Some("  focus on error handling  ".to_owned()),
        ..LaunchOptions::default()
    };
    let mut app = App::new(&repo, None, &launch).unwrap();
    assert_eq!(app.review.extra_prompt, "focus on error handling");
    app.open_prompt_input();
    let prompt = app.prompt_input.as_ref().unwrap();
    assert_eq!(prompt.text, "focus on error handling");
    assert_eq!(prompt.cursor, "focus on error handling".chars().count());

    // Without the option nothing is seeded.
    let app = App::new(&repo, None, &LaunchOptions::default()).unwrap();
    assert_eq!(app.review.extra_prompt, "");
}

#[test]
fn r_refreshes_pr_updates_entries_and_keeps_prompt() {
    let temp = TempDirectory::new();
    let repo = Repository::init(&temp.0).unwrap();
    let mut app = App::new(&repo, None, &LaunchOptions::default()).unwrap();
    app.review.extra_prompt = "focus on error handling".to_owned();

    // Outside PR mode `R` does nothing (no fetch, no modal).
    app.handle_key(KeyCode::Char('R'), &repo).unwrap();
    assert!(app.modal.is_none());

    // PR mode: a fresh head installs, entries rebuild from the
    // new commits, and the modal reports the move. The prompt is
    // untouched.
    let make_pr = |head: &str, subject: &str| PrData {
        owner: "o".to_owned(),
        repository: "r".to_owned(),
        number: 7,
        head_sha: head.to_owned(),
        base_sha: "base".to_owned(),
        base_branch: None,
        title: "T".to_owned(),
        description: String::new(),
        author: "a".to_owned(),
        created_at: "2026-01-01".to_owned(),
        url: "https://github.com/o/r/pull/7".to_owned(),
        commits: vec![PrCommit {
            sha: head.to_owned(),
            message: subject.to_owned(),
        }],
        files: Vec::new(),
        labels: Vec::new(),
        comments: Default::default(),
        review_comments: Default::default(),
        review_comment_counts: Default::default(),
        client: reqwest::blocking::Client::new(),
        provider: provider::test_spec_github(),
        provider_token: None,
    };
    let old_head = "1111111111111111111111111111111111111111".to_owned();
    let new_head = "2222222222222222222222222222222222222222".to_owned();
    app.pr = Some(make_pr(&old_head, "old subject"));
    app.rebuild_entries(&repo).unwrap();

    let refresh = app.apply_pr_refresh(&repo, make_pr(&new_head, "new subject"));
    assert_eq!(refresh.old_head, old_head);
    assert_eq!(refresh.new_head, new_head);
    assert_eq!(app.pr.as_ref().unwrap().head_sha, new_head);
    assert!(
        app.entries
            .iter()
            .any(|entry| entry.label.contains("new subject"))
    );
    assert!(
        !app.entries
            .iter()
            .any(|entry| entry.label.contains("old subject"))
    );
    assert_eq!(app.review.extra_prompt, "focus on error handling");

    app.open_pr_refresh_modal(refresh);
    let modal = app.modal.as_ref().unwrap();
    assert!(modal.title.contains("#7"), "{}", modal.title);
    assert!(modal.message.contains("1111111"), "{}", modal.message);
    assert!(modal.message.contains("2222222"), "{}", modal.message);
    assert!(modal.message.contains("prompt is unchanged"));

    // An unchanged head reports no move.
    let refresh = app.apply_pr_refresh(&repo, make_pr(&new_head, "new subject"));
    app.open_pr_refresh_modal(refresh);
    assert!(app.modal.as_ref().unwrap().message.contains("unchanged"));

    // While a review runs, `R` is inert (no fetch).
    let (sender, receiver) = std::sync::mpsc::channel();
    app.review
        .begin("PULL REQUEST".to_owned(), Vec::new(), None, receiver);
    assert!(app.review.is_running());
    app.handle_key(KeyCode::Char('R'), &repo).unwrap();
    assert_eq!(app.pr.as_ref().unwrap().head_sha, new_head);
    drop(sender);
}

#[test]
fn ctrl_p_prompt_window_edits_and_starts_review() {
    let temp = TempDirectory::new();
    let repo = Repository::init(&temp.0).unwrap();
    let mut app = App::new(&repo, None, &LaunchOptions::default()).unwrap();

    // The window opens with the current prompt (empty at first)
    // and captures all keys as text.
    app.open_prompt_input();
    assert!(app.prompt_input.is_some());
    app.handle_key(KeyCode::Char('f'), &repo).unwrap();
    app.handle_key(KeyCode::Char('o'), &repo).unwrap();
    app.handle_key(KeyCode::Char('c'), &repo).unwrap();
    app.handle_key(KeyCode::Left, &repo).unwrap();
    app.handle_key(KeyCode::Char('u'), &repo).unwrap();
    app.handle_key(KeyCode::Backspace, &repo).unwrap();
    let prompt = app.prompt_input.as_ref().unwrap();
    assert_eq!(prompt.text, "foc");
    assert_eq!(prompt.cursor, 2);

    // Esc closes the window without starting a review or changing
    // the active prompt.
    app.handle_key(KeyCode::Esc, &repo).unwrap();
    assert!(app.prompt_input.is_none());
    assert_eq!(app.review.extra_prompt, "");
    assert!(!app.review.is_running());

    // Re-open: pre-filled with the last prompt, editable.
    app.review.extra_prompt = "old prompt".to_owned();
    app.open_prompt_input();
    let prompt = app.prompt_input.as_ref().unwrap();
    assert_eq!(prompt.text, "old prompt");
    assert_eq!(prompt.cursor, "old prompt".chars().count());
    app.handle_key(KeyCode::End, &repo).unwrap();
    app.handle_key(KeyCode::Char('!'), &repo).unwrap();
    app.handle_key(KeyCode::Home, &repo).unwrap();
    app.handle_key(KeyCode::Delete, &repo).unwrap();
    let prompt = app.prompt_input.as_ref().unwrap();
    assert_eq!(prompt.text, "ld prompt!");

    // Enter closes the window and starts the review with the
    // trimmed prompt. The provider is unconfigured, so the review
    // fails — but the prompt was applied and survives for the
    // next window. Run from the temp directory so reviewer.toml
    // discovery cannot pick up a configuration from the working
    // tree.
    let original_dir = std::env::current_dir().unwrap();
    std::env::set_current_dir(&temp.0).unwrap();
    app.handle_key(KeyCode::Enter, &repo).unwrap();
    std::env::set_current_dir(original_dir).unwrap();
    assert!(app.prompt_input.is_none());
    assert_eq!(app.review.extra_prompt, "ld prompt!");
    assert!(!app.review.is_running());
    assert!(matches!(
        app.review.status,
        crate::review::ReviewStatus::Failed(_)
    ));

    // The progress message carries the prompt's first line.
    app.review.status = crate::review::ReviewStatus::Running;
    let message = app.review.progress_message();
    assert!(message.contains("prompt: ld prompt!"), "{message}");
    assert!(message.contains("scope:"), "{message}");

    // The window cannot open while a review runs.
    let (sender, receiver) = std::sync::mpsc::channel();
    app.review
        .begin("WORKING TREE".to_owned(), Vec::new(), None, receiver);
    assert!(app.review.is_running());
    app.open_prompt_input();
    assert!(app.prompt_input.is_none());
    drop(sender);
}

#[test]
fn prompt_window_renders_text_field_and_footer() {
    let temp = TempDirectory::new();
    let repo = Repository::init(&temp.0).unwrap();
    let mut app = App::new(&repo, None, &LaunchOptions::default()).unwrap();
    app.open_prompt_input();
    for character in "focus on error handling".chars() {
        app.handle_key(KeyCode::Char(character), &repo).unwrap();
    }

    let backend = ratatui::backend::TestBackend::new(80, MIN_TERMINAL_HEIGHT);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| super::draw(frame, &mut app)).unwrap();
    let buffer = terminal.backend().buffer().clone();
    let text: String = buffer
        .content
        .iter()
        .map(|cell| cell.symbol().to_owned())
        .collect();
    assert!(text.contains("Review prompt"));
    assert!(text.contains("focus on error handling"));
    assert!(text.contains("Enter start review"));
    assert!(text.contains("Esc cancel"));
    // The terminal cursor blinks in the text field, right after
    // the typed text: the window is 65% of 80 columns wide
    // centered at x=14, its inner field starts at x=15, and the
    // 23-character text ends at x=37.
    let position = terminal.get_cursor_position().unwrap();
    assert_eq!(position.x, 15 + 23);
    // The row holds the typed text itself.
    let row_text: String = (0..usize::from(buffer.area.width))
        .map(|column| {
            buffer.content[usize::from(position.y) * usize::from(buffer.area.width) + column]
                .symbol()
                .to_owned()
        })
        .collect();
    assert!(row_text.contains("focus on error handling"), "{row_text}");
}

#[test]
fn profile_selector_renders_entries_and_current_marker() {
    let temp = TempDirectory::new();
    let repo = Repository::init(&temp.0).unwrap();
    let mut app = App::new(&repo, None, &LaunchOptions::default()).unwrap();
    app.available_profiles = vec!["fast".to_owned(), "slow".to_owned()];
    app.profile = ProfileChoice::Named("fast".to_owned());
    app.open_profile_selector();

    let backend = ratatui::backend::TestBackend::new(80, MIN_TERMINAL_HEIGHT);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| super::draw(frame, &mut app)).unwrap();
    let buffer = terminal.backend().buffer().clone();
    let text: String = buffer
        .content
        .iter()
        .map(|cell| cell.symbol().to_owned())
        .collect();
    assert!(text.contains("Configuration profile"));
    assert!(text.contains("(base configuration)"));
    assert!(text.contains("fast"));
    assert!(text.contains("slow"));
    // The status line keeps its fixed short form with the
    // selector open.
    assert!(text.contains("h help · q/Esc quit"));
    // The active profile is marked with a bullet.
    assert_eq!(text.match_indices("● fast").count(), 1);
}

/// Repository with one tracked file whose worktree (unstaged)
/// version extends the third line well past the test wrap width:
/// rows 0, 1, 3, 4 stay single lines, row 2 wraps.
fn repo_with_wrap_candidate() -> (TempDirectory, Repository) {
    let temp = TempDirectory::new();
    let repo = Repository::init(&temp.0).unwrap();
    fs::write(
        temp.0.join("long.txt"),
        "line 1\nline 2\naaaa bbbb cccc dddd\nline 4\nline 5\n",
    )
    .unwrap();
    let mut index = repo.index().unwrap();
    index.add_path(std::path::Path::new("long.txt")).unwrap();
    index.write().unwrap();
    let tree_id = index.write_tree().unwrap();
    let signature = Signature::now("TUI Test", "tui@example.com").unwrap();
    {
        let tree = repo.find_tree(tree_id).unwrap();
        repo.commit(
            Some("HEAD"),
            &signature,
            &signature,
            "Initial commit",
            &tree,
            &[],
        )
        .unwrap();
    }
    fs::write(
        temp.0.join("long.txt"),
        "line 1\nline 2\naaaa bbbb cccc dddd eeee ffff\nline 4\nline 5\n",
    )
    .unwrap();
    (temp, repo)
}

#[test]
fn wrap_mode_key_cycles_and_resets_horizontal_scroll() {
    let (_temp, repo) = repo_with_wrap_candidate();
    let mut app = App::new(&repo, None, &LaunchOptions::default()).unwrap();
    // Word wrap is on from the start.
    assert_eq!(app.wrap_mode, WrapMode::BreakWord);
    app.active_pane = Pane::Code;

    // Toggling off enables horizontal scrolling again.
    app.handle_key(KeyCode::Char('w'), &repo).unwrap();
    assert_eq!(app.wrap_mode, WrapMode::NoBreak);
    app.diff_horizontal = 7;
    app.handle_key(KeyCode::Right, &repo).unwrap();
    assert_eq!(app.diff_horizontal, 8);
    // Toggling back on resets the horizontal scroll...
    app.handle_key(KeyCode::Char('w'), &repo).unwrap();
    assert_eq!(app.wrap_mode, WrapMode::BreakWord);
    assert_eq!(app.diff_horizontal, 0);
    // ...and horizontal scrolling is ignored while lines break.
    app.handle_key(KeyCode::Right, &repo).unwrap();
    assert_eq!(app.diff_horizontal, 0);
}

#[test]
fn wrapped_rows_scroll_by_rendered_lines() {
    let (_temp, repo) = repo_with_wrap_candidate();
    let mut app = App::new(&repo, None, &LaunchOptions::default()).unwrap();
    // Simulate draw having synced the pane geometry: at width 15
    // row 2 wraps into two original and three modified segments.
    app.code_wrap_width = 15;
    app.code_viewport_height = 3;
    app.wrap_mode = WrapMode::BreakWord;
    app.code_layout = None;
    app.ensure_code_layout();
    let layout = app.code_layout.as_ref().unwrap();
    assert_eq!(layout.row_height(2), 3);
    assert_eq!(layout.row_starts, [0, 1, 2, 5, 6]);
    assert_eq!(layout.total_lines, 7);

    app.select_code_row(4, false);
    // Without wrapping the scroll would be row 4 - 2 = 2; with the
    // wrapped row above it, row 4 starts at rendered line 6 and the
    // scroll keeps two rendered lines of context above it.
    assert_eq!(app.diff_vertical, 4);
}

#[test]
fn clicking_a_continuation_line_selects_its_row() {
    let (_temp, repo) = repo_with_wrap_candidate();
    let mut app = App::new(&repo, None, &LaunchOptions::default()).unwrap();
    let areas = ui_areas(Rect::new(0, 0, 120, MIN_TERMINAL_HEIGHT), 0);
    app.code_viewport_height = usize::from(areas.original.height.saturating_sub(2));
    app.wrap_mode = WrapMode::BreakWord;
    app.code_wrap_width = 15;
    app.code_layout = None;
    app.diff_vertical = 0;

    // Row 2 occupies rendered lines 2-4 (three segments on the
    // modified side); click its middle continuation line.
    let click = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: areas.original.x + 1,
        row: areas.original.y + 1 + 3,
        modifiers: KeyModifiers::NONE,
    };
    app.handle_mouse(click, &areas, &repo).unwrap();
    assert_eq!(app.active_pane, Pane::Code);
    assert_eq!(app.selected_code_row, 2);
}

#[test]
fn code_panes_render_soft_breaks_with_the_return_glyph() {
    let (_temp, repo) = repo_with_wrap_candidate();
    let mut app = App::new(&repo, None, &LaunchOptions::default()).unwrap();
    app.active_pane = Pane::Code;
    app.wrap_mode = WrapMode::BreakWord;
    app.code_layout = None;

    // 48 columns: each code pane is 24 wide, 22 of content, 14 of
    // it usable after the gutter, so the changed line soft-breaks.
    let backend = ratatui::backend::TestBackend::new(48, MIN_TERMINAL_HEIGHT);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| super::draw(frame, &mut app)).unwrap();
    let buffer = terminal.backend().buffer().clone();
    let text: String = buffer
        .content
        .iter()
        .map(|cell| cell.symbol().to_owned())
        .collect();

    // The wrapped row is split at its spaces...
    assert!(text.contains("aaaa bbbb"));
    assert!(text.contains("cccc dddd"));
    assert!(text.contains("eeee ffff"));
    // ...every continued segment carries the return glyph (one on
    // the original side, two on the modified side).
    assert_eq!(text.match_indices("↵").count(), 3);

    // The status line stays short: repository, review state, and
    // the fixed help/quit suffix.
    let backend = ratatui::backend::TestBackend::new(120, MIN_TERMINAL_HEIGHT);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| super::draw(frame, &mut app)).unwrap();
    let buffer = terminal.backend().buffer().clone();
    let text: String = buffer
        .content
        .iter()
        .map(|cell| cell.symbol().to_owned())
        .collect();
    assert!(text.contains("h help · q/Esc quit"));
    let status_row: String = buffer
        .content
        .iter()
        .skip((buffer.area.width * (buffer.area.height - 1)) as usize)
        .map(|cell| cell.symbol().to_owned())
        .collect();
    let status_text = status_row
        .split("[ Rendering... ]")
        .next()
        .unwrap_or(status_row.as_str())
        .trim_end();
    assert!(status_text.chars().count() <= 80, "{status_text}");
}

#[test]
fn scrollbars_appear_only_when_content_overflows() {
    // A repository with a long history (the commits pane scrolls)
    // and a working-tree file with many lines (the code panes
    // scroll).
    let temp = TempDirectory::new();
    let repo = Repository::init(&temp.0).unwrap();
    fs::write(temp.0.join("tracked.txt"), "base\n").unwrap();
    let mut index = repo.index().unwrap();
    index.add_path(std::path::Path::new("tracked.txt")).unwrap();
    index.write().unwrap();
    let tree_id = index.write_tree().unwrap();
    let signature = Signature::now("t", "t@t").unwrap();
    {
        let tree = repo.find_tree(tree_id).unwrap();
        repo.commit(Some("HEAD"), &signature, &signature, "init", &tree, &[])
            .unwrap();
    }
    let mut builder = repo.branches(None).unwrap();
    let _ = builder.next();
    fs::write(temp.0.join("tracked.txt"), "modified\n").unwrap();

    let mut app = App::new(&repo, None, &LaunchOptions::default()).unwrap();
    // Enough entries to overflow the commits pane at the minimum
    // height (5 visible rows): UNSTAGED, STAGED, and 6 commits.
    let extra_entries: Vec<crate::Entry> = (0..6)
        .map(|n| crate::Entry {
            label: format!("0000000  commit {n}"),
            kind: EntryKind::Commit {
                id: format!("{n}"),
                message: format!("commit {n}"),
            },
        })
        .collect();
    app.entries.extend(extra_entries);

    let backend = ratatui::backend::TestBackend::new(80, MIN_TERMINAL_HEIGHT);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| super::draw(frame, &mut app)).unwrap();
    let buffer = terminal.backend().buffer().clone();

    // The commits pane spans the full width of the top band; its
    // scrollbar sits on the inner right edge (column 78 at 80
    // columns): a thumb `█` over the visible window and a track
    // `│` below it. With the selection at the top (offset 0) the
    // thumb must sit in the FIRST track cell...
    let commits_edge: String = (1..buffer.area.height - 1)
        .filter(|row| *row < 6)
        .map(|row| buffer.content[row as usize * 80 + 78].symbol().to_owned())
        .collect();
    assert!(
        commits_edge.starts_with('█'),
        "thumb must start at the top of the track: {commits_edge}"
    );
    assert!(
        commits_edge.contains('│'),
        "commits pane must show a track: {commits_edge}"
    );

    // ...and with the selection at the very bottom (offset at the
    // maximum scroll) the thumb must sit in the LAST track cell,
    // not stop short of it.
    app.selected = app.entries.len() - 1;
    terminal.draw(|frame| super::draw(frame, &mut app)).unwrap();
    let buffer = terminal.backend().buffer().clone();
    let commits_edge: String = (1..buffer.area.height - 1)
        .filter(|row| *row < 6)
        .map(|row| buffer.content[row as usize * 80 + 78].symbol().to_owned())
        .collect();
    assert!(
        commits_edge.ends_with('█'),
        "thumb must reach the bottom of the track: {commits_edge}"
    );

    // A short list (no changed files) shows no scrollbar in its
    // pane: the files pane is in the middle band, left half.
    let areas = ui_areas(ratatui::layout::Rect::new(0, 0, 80, MIN_TERMINAL_HEIGHT), 0);
    let files_edge: String = (areas.files.y + 1..areas.files.y + areas.files.height - 1)
        .map(|row| {
            buffer.content[row as usize * 80 + (areas.files.x + areas.files.width - 2) as usize]
                .symbol()
                .to_owned()
        })
        .collect();
    assert!(
        !files_edge.contains('█') && !files_edge.contains('│'),
        "empty file list must not show a scrollbar: {files_edge}"
    );
}

#[test]
fn scrollbar_column_is_reserved_not_drawn_over_text() {
    // Full-width modal lines: the scrollbar must sit beside the
    // text, never replace its last character.
    let temp = TempDirectory::new();
    let repo = Repository::init(&temp.0).unwrap();
    let mut app = App::new(&repo, None, &LaunchOptions::default()).unwrap();
    // Modal at 80 columns: message area x15..64 (50 wide); with
    // the bar reserved, 49 text columns hold a 49-char line.
    let message: String = (0..20)
        .map(|n| format!("{:049}", n))
        .collect::<Vec<_>>()
        .join("\n");
    app.modal = Some(super::Modal {
        title: "T".to_owned(),
        message,
        scroll: 0,
        close_button: true,
        no_scroll: false,
        labels: Vec::new(),
        buttons: Vec::new(),
        button_selection: 0,
    });
    let backend = ratatui::backend::TestBackend::new(80, MIN_TERMINAL_HEIGHT);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| super::draw(frame, &mut app)).unwrap();
    let buffer = terminal.backend().buffer().clone();
    // All 49 digits of the first line are present, the thumb is
    // the next cell, and the border after it.
    let row: String = (15..67)
        .map(|c| buffer.content[6 * 80 + c].symbol().to_owned())
        .collect();
    assert!(
        row.starts_with(&"0".repeat(49)),
        "first 49 columns must hold text: {row}"
    );
    assert!(row.contains('█'), "overflowing modal must show the thumb");

    // Same guarantee for the code panes: long lines in no-break
    // mode render to the column before the bar, border intact.
    let mut app = App::new(&repo, None, &LaunchOptions::default()).unwrap();
    let mut rows = Vec::new();
    for n in 0..60 {
        let text = format!("{:060}", n);
        rows.push(super::AlignedRow {
            original_number: Some(n + 1),
            original_text: text.clone(),
            original_changed: false,
            original_tokens: vec![super::CodeToken {
                text: text.clone(),
                color: Color::White,
            }],
            original_has_comment: false,
            modified_number: Some(n + 1),
            modified_text: text.clone(),
            modified_changed: false,
            modified_tokens: vec![super::CodeToken {
                text,
                color: Color::White,
            }],
            modified_has_comment: false,
        });
    }
    app.diff_rows = rows;
    app.code_layout = None;
    app.wrap_mode = WrapMode::NoBreak;
    let backend = ratatui::backend::TestBackend::new(80, 40);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| super::draw(frame, &mut app)).unwrap();
    let buffer = terminal.backend().buffer().clone();
    // Left code pane: inner x1..38; the bar owns x38, so x37
    // still holds text and x39 the border.
    let text_and_bar: String = (30..41)
        .map(|c| buffer.content[16 * 80 + c].symbol().to_owned())
        .collect();
    assert!(
        text_and_bar.chars().take(7).all(|c| c == '0'),
        "text must render through the column before the bar: {text_and_bar}"
    );
    assert!(text_and_bar.contains('█'), "code pane must show the thumb");
}

#[test]
fn wrapped_line_count_matches_paragraph_wrapping() {
    use super::wrapped_line_count_str as count;

    // Ordinary words: flush when the next word would reach the
    // width (separator included).
    assert_eq!(count("aa bb cc dd ee ff gg", 10), 3);
    assert_eq!(count("0123456789 xx", 10), 2);
    assert_eq!(count("second line", 10), 2);
    assert_eq!(count("", 10), 1);
    assert_eq!(count("short", 10), 1);

    // Words longer than the width hard-fill whole lines and their
    // remainder continues as an ordinary word.
    assert_eq!(count("abcdefghijabcdefghijabcdefghij", 10), 3);
    assert_eq!(count("aa bbbbbbbbbbbbbb cc", 10), 3);
    assert_eq!(count("abcdefghij".repeat(11).as_str(), 50), 3);

    // Each case is cross-checked against a real Paragraph render
    // at the same width, so the geometry never drifts from what
    // the widget draws.
    let render_lines = |text: &str, width: u16| {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 20)).unwrap();
        terminal
            .draw(|frame| {
                let paragraph = ratatui::widgets::Paragraph::new(text.to_owned())
                    .wrap(ratatui::widgets::Wrap { trim: false });
                frame.render_widget(
                    paragraph,
                    ratatui::layout::Rect {
                        x: 0,
                        y: 0,
                        width,
                        height: 20,
                    },
                );
            })
            .unwrap();
        let buffer = terminal.backend().buffer().clone();
        (0..20usize)
            .take_while(|&y| {
                (0..width as usize).any(|x| buffer.content[y * 40 + x].symbol() != " ")
            })
            .count()
    };
    for (text, width) in [
        ("aa bb cc dd ee ff gg", 10u16),
        ("abcdefghijabcdefghijabcdefghij", 10),
        ("aa bbbbbbbbbbbbbb cc", 10),
        ("0123456789 xx", 10),
        ("line with several ordinary words in it", 13),
    ] {
        assert_eq!(
            count(text, width as usize),
            render_lines(text, width),
            "count mismatch for {text:?} at width {width}"
        );
    }
}

#[test]
fn modal_help_line_stays_pinned_above_the_footer() {
    // The findings modal's key hint is part of the message text;
    // it must stay visible at every scroll position, pinned just
    // above the [Close] row, instead of scrolling away.
    let temp = TempDirectory::new();
    let repo = Repository::init(&temp.0).unwrap();
    let mut app = App::new(&repo, None, &LaunchOptions::default()).unwrap();
    let findings: Vec<reviewer::Finding> = (0..30)
        .map(|n| reviewer::Finding {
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
    app.review.status = crate::review::ReviewStatus::Finished;
    app.review.findings = findings;
    app.review.summary = "summary".to_owned();
    app.open_findings_modal();

    let backend = ratatui::backend::TestBackend::new(80, MIN_TERMINAL_HEIGHT);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    let hint_visible =
        |app: &mut App, terminal: &mut ratatui::Terminal<ratatui::backend::TestBackend>| {
            terminal.draw(|frame| super::draw(frame, app)).unwrap();
            let buffer = terminal.backend().buffer().clone();
            let text: String = buffer
                .content
                .iter()
                .map(|cell| cell.symbol().to_owned())
                .collect();
            text.contains("↑/↓ select")
        };

    // At the top, mid-scroll, and clamped past the end.
    assert!(hint_visible(&mut app, &mut terminal));
    app.modal.as_mut().unwrap().scroll = 20;
    assert!(hint_visible(&mut app, &mut terminal));
    app.modal.as_mut().unwrap().scroll = u16::MAX;
    assert!(hint_visible(&mut app, &mut terminal));

    // The hint row sits directly above the [Close] footer row:
    // the message area is one row shorter than before, and the
    // selection follow-scroll still keeps whole entries visible.
    app.modal.as_mut().unwrap().scroll = 0;
    terminal.draw(|frame| super::draw(frame, &mut app)).unwrap();
    for step in 0..29 {
        app.handle_key(KeyCode::Down, &repo).unwrap();
        assert!(
            hint_visible(&mut app, &mut terminal),
            "hint disappeared at step {step}"
        );
        let text = {
            let buffer = terminal.backend().buffer();
            buffer
                .content
                .iter()
                .map(|cell| cell.symbol().to_owned())
                .collect::<String>()
        };
        let selection = app.review.findings_selection;
        assert!(
            text.contains(&format!("> {}", selection + 1))
                && text.contains(&format!("file{selection}.rs")),
            "entry {selection} cut off at step {step}"
        );
    }
}
#[test]
fn modal_shows_scrollbar_for_long_messages() {
    let temp = TempDirectory::new();
    let repo = Repository::init(&temp.0).unwrap();
    let mut app = App::new(&repo, None, &LaunchOptions::default()).unwrap();
    app.modal = Some(super::Modal {
        title: "Long".to_owned(),
        message: (0..60)
            .map(|n| format!("line {n} of a long message"))
            .collect::<Vec<_>>()
            .join("\n"),
        scroll: 0,
        close_button: true,
        no_scroll: false,
        labels: Vec::new(),
        buttons: Vec::new(),
        button_selection: 0,
    });

    let backend = ratatui::backend::TestBackend::new(80, MIN_TERMINAL_HEIGHT);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| super::draw(frame, &mut app)).unwrap();
    let buffer = terminal.backend().buffer().clone();
    let text: String = buffer
        .content
        .iter()
        .map(|cell| cell.symbol().to_owned())
        .collect();
    assert!(text.contains('█'), "long modal must show a scrollbar thumb");
    // The modal spans x=14..66; its message-area right edge is
    // column 64, where the track renders.
    let modal_edge: String = (6..13)
        .map(|row| buffer.content[row as usize * 80 + 64].symbol().to_owned())
        .collect();
    assert!(
        modal_edge.starts_with('█'),
        "thumb must start at the top of the track: {modal_edge}"
    );
    assert!(
        modal_edge.contains('│'),
        "long modal must show a track: {modal_edge}"
    );

    // Scrolled to the end, the thumb reaches the bottom of the
    // track (clamped scroll, full-span scale).
    let mut modal = app.modal.take().unwrap();
    modal.scroll = u16::MAX;
    app.modal = Some(modal);
    terminal.draw(|frame| super::draw(frame, &mut app)).unwrap();
    let buffer = terminal.backend().buffer().clone();
    let modal_edge: String = (6..13)
        .map(|row| buffer.content[row as usize * 80 + 64].symbol().to_owned())
        .collect();
    assert!(
        modal_edge.ends_with('█'),
        "thumb must reach the bottom of the track: {modal_edge}"
    );

    // A no-scroll modal (review progress) never shows one.
    app.modal = Some(super::Modal {
        title: "Progress".to_owned(),
        message: (0..60)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n"),
        scroll: 0,
        close_button: true,
        no_scroll: true,
        labels: Vec::new(),
        buttons: Vec::new(),
        button_selection: 0,
    });
    terminal.draw(|frame| super::draw(frame, &mut app)).unwrap();
    let buffer = terminal.backend().buffer().clone();
    let text: String = buffer
        .content
        .iter()
        .map(|cell| cell.symbol().to_owned())
        .collect();
    assert!(!text.contains('█'), "no-scroll modal must not show a thumb");

    // A short modal shows neither.
    app.modal = Some(super::Modal {
        title: "Short".to_owned(),
        message: "fits".to_owned(),
        scroll: 0,
        close_button: true,
        no_scroll: false,
        labels: Vec::new(),
        buttons: Vec::new(),
        button_selection: 0,
    });
    terminal.draw(|frame| super::draw(frame, &mut app)).unwrap();
    let buffer = terminal.backend().buffer().clone();
    let text: String = buffer
        .content
        .iter()
        .map(|cell| cell.symbol().to_owned())
        .collect();
    assert!(!text.contains('█'), "short modal must not show a thumb");

    // Scrolling far past the end clamps so the last line stays
    // visible instead of a blank window.
    let modal = super::Modal {
        title: "Long".to_owned(),
        message: (0..60)
            .map(|n| format!("line {n} of a long message"))
            .collect::<Vec<_>>()
            .join("\n"),
        scroll: u16::MAX,
        close_button: true,
        no_scroll: false,
        labels: Vec::new(),
        buttons: Vec::new(),
        button_selection: 0,
    };
    app.modal = Some(modal);
    terminal.draw(|frame| super::draw(frame, &mut app)).unwrap();
    let buffer = terminal.backend().buffer().clone();
    let text: String = buffer
        .content
        .iter()
        .map(|cell| cell.symbol().to_owned())
        .collect();
    assert!(
        text.contains("line 59 of a long message"),
        "scrolled-to-end modal must still show the last line"
    );

    // Drawing repeatedly keeps the modal intact; the displayed
    // scroll never exceeds content - viewport, so no blank rows.
    let before = app.modal.as_ref().unwrap().scroll;
    terminal.draw(|frame| super::draw(frame, &mut app)).unwrap();
    assert_eq!(app.modal.as_ref().unwrap().scroll, before);
}

#[test]
fn status_line_segments_fit_80_columns() {
    // Compose a genuinely short case: path, PR, state, suffix.
    let segments = vec![
        "/tmp/repo".to_owned(),
        "PR 7 · o/r".to_owned(),
        "review done: 1 finding(s)".to_owned(),
        "h help".to_owned(),
        "q/Esc quit".to_owned(),
    ];
    let line = super::fit_status_line(segments);
    assert!(line.chars().count() <= 80, "{line}");
    assert!(line.starts_with("/tmp/repo · PR 7 · o/r"), "{line}");
    assert!(line.ends_with("h help · q/Esc quit"), "{line}");

    // A path + PR + state that overflow drops the repository
    // segment first; the fixed suffix survives when it still
    // fits.
    let segments = vec![
        "/Users/someone/Developer/code-reviewer/tui".to_owned(),
        "PR 42 · o/r".to_owned(),
        "review done: 1 finding(s), 0 question(s)".to_owned(),
        "h help".to_owned(),
        "q/Esc quit".to_owned(),
    ];
    let line = super::fit_status_line(segments);
    assert!(line.chars().count() <= 80, "{line}");
    assert!(line.starts_with("PR 42 · o/r"), "{line}");
    assert!(line.ends_with("h help · q/Esc quit"), "{line}");

    // A long repository segment is dropped before truncating.
    let segments = vec![
        "…ome/very/long/path/to/a/repository/deep/in/the/tree".to_owned(),
        "review failed: something went wrong while reviewing".to_owned(),
        "h help".to_owned(),
        "q/Esc quit".to_owned(),
    ];
    let line = super::fit_status_line(segments);
    assert!(line.chars().count() <= 80, "{line}");
    assert!(!line.contains("long/path"), "{line}");
    assert!(line.starts_with("review failed:"), "{line}");

    // Even without a droppable segment the line truncates with an
    // ellipsis.
    let segments = vec!["a".repeat(100), "h help".to_owned()];
    let line = super::fit_status_line(segments);
    assert_eq!(line.chars().count(), 80);
    assert!(line.ends_with('…'), "{line}");
}

#[test]
fn shorten_path_keeps_the_tail() {
    assert_eq!(super::shorten_path("/short/path", 32), "/short/path");
    let long = "/Users/someone/Developer/code-reviewer/tui";
    let shortened = super::shorten_path(long, 20);
    assert_eq!(shortened.chars().count(), 20);
    assert!(shortened.starts_with('…'));
    assert!(shortened.ends_with("reviewer/tui"), "{shortened}");

    // A leading `$HOME` becomes `~`; without HOME set the path is
    // kept as-is. Built from the live `$HOME` so the assertion
    // holds in any environment (the sandbox's temp HOME included).
    if let Some(home) = std::env::var_os("HOME") {
        let home = home.to_string_lossy();
        let under_home = format!("{}/Developer/tui", home);
        assert_eq!(super::shorten_path(&under_home, 32), "~/Developer/tui");
        assert_eq!(super::shorten_path(home.as_ref(), 32), "~");
    }
    let outside_home = "/opt/other/repository";
    assert_eq!(super::shorten_path(outside_home, 32), outside_home);
}

#[test]
fn pr_snapshot_maps_fields_and_sorts_review_threads() {
    let pr = PrData {
        owner: "owner".to_owned(),
        repository: "repo".to_owned(),
        number: 42,
        head_sha: "headsha".to_owned(),
        base_sha: "basesha".to_owned(),
        base_branch: Some("main".to_owned()),
        title: "Fix the login race".to_owned(),
        description: "Two sessions could drop the token.".to_owned(),
        author: "author".to_owned(),
        created_at: "2026-10-27".to_owned(),
        url: "https://github.com/owner/repo/pull/42".to_owned(),
        commits: vec![PrCommit {
            sha: "0123456789abcdef".to_owned(),
            message: "Serialize token refresh".to_owned(),
        }],
        files: vec![PrFile {
            filename: "src/login.rs".to_owned(),
            previous_filename: Some("src/auth.rs".to_owned()),
            status: "renamed".to_owned(),
            additions: 10,
            deletions: 4,
            patch: Some("@@ -1 +1 @@\n+fn f() {}".to_owned()),
        }],
        labels: vec![
            PrLabel {
                name: "bug".to_owned(),
                background: Color::Red,
                foreground: Color::White,
            },
            PrLabel {
                name: "ui".to_owned(),
                background: Color::Blue,
                foreground: Color::White,
            },
        ],
        comments: HashMap::new(),
        review_comments: HashMap::from([
            (
                "src/zeta.rs".to_owned(),
                vec![PrReviewComment {
                    id: 2,
                    in_reply_to_id: None,
                    line: Some(3),
                    side: CommentSide::Left,
                    body: "Consider the left side.".to_owned(),
                    author: "reviewer".to_owned(),
                    created_at: "2026-10-27T10:00:00Z".to_owned(),
                    url: "https://github.com/owner/repo/pull/1#discussion_r2".to_owned(),
                }],
            ),
            (
                "src/alpha.rs".to_owned(),
                vec![
                    PrReviewComment {
                        id: 10,
                        in_reply_to_id: None,
                        line: Some(1),
                        side: CommentSide::Right,
                        body: "Please clarify.".to_owned(),
                        author: "reviewer".to_owned(),
                        created_at: "2026-10-27T09:00:00Z".to_owned(),
                        url: "https://github.com/owner/repo/pull/1#discussion_r10".to_owned(),
                    },
                    PrReviewComment {
                        id: 11,
                        in_reply_to_id: Some(10),
                        line: Some(1),
                        side: CommentSide::Right,
                        body: "Updated.".to_owned(),
                        author: "author".to_owned(),
                        created_at: "2026-10-27T11:00:00Z".to_owned(),
                        url: "https://github.com/owner/repo/pull/1#discussion_r11".to_owned(),
                    },
                ],
            ),
        ]),
        review_comment_counts: HashMap::new(),
        client: reqwest::blocking::Client::new(),
        provider: provider::test_spec_github(),
        provider_token: None,
    };

    let snapshot = pr_snapshot(&pr);
    assert_eq!(snapshot.number, 42);
    assert_eq!(snapshot.title, "Fix the login race");
    assert_eq!(snapshot.description, "Two sessions could drop the token.");
    assert_eq!(snapshot.author, "author");
    assert_eq!(snapshot.created_at, "2026-10-27");
    assert_eq!(snapshot.url, "https://github.com/owner/repo/pull/42");
    assert_eq!(snapshot.base_sha, "basesha");
    assert_eq!(snapshot.head_sha, "headsha");
    assert_eq!(snapshot.base_branch.as_deref(), Some("main"));
    assert_eq!(snapshot.labels, vec!["bug".to_owned(), "ui".to_owned()]);
    assert_eq!(snapshot.commits.len(), 1);
    assert_eq!(snapshot.commits[0].sha, "0123456789abcdef");
    assert_eq!(snapshot.commits[0].message, "Serialize token refresh");
    assert_eq!(snapshot.files.len(), 1);
    assert_eq!(snapshot.files[0].filename, "src/login.rs");
    assert_eq!(
        snapshot.files[0].previous_filename.as_deref(),
        Some("src/auth.rs")
    );
    assert_eq!(snapshot.files[0].status, "renamed");
    assert_eq!(snapshot.files[0].additions, 10);
    assert_eq!(snapshot.files[0].deletions, 4);

    // Review threads flatten and sort by path; replies keep their
    // root's id; sides map to strings.
    let paths: Vec<&str> = snapshot
        .review_threads
        .iter()
        .map(|comment| comment.path.as_str())
        .collect();
    assert_eq!(paths, vec!["src/alpha.rs", "src/alpha.rs", "src/zeta.rs"]);
    let first = &snapshot.review_threads[0];
    assert_eq!(first.id, 10);
    assert_eq!(
        first.url,
        "https://github.com/owner/repo/pull/1#discussion_r10"
    );
    assert_eq!(first.in_reply_to, None);
    assert_eq!(first.side, "right");
    assert_eq!(first.line, Some(1));
    let reply = &snapshot.review_threads[1];
    assert_eq!(reply.in_reply_to, Some(10));
    let left = &snapshot.review_threads[2];
    assert_eq!(left.side, "left");

    // The snapshot serializes with every field the scripts need.
    let json = serde_json::to_string(&snapshot).unwrap();
    for expected in [
        "\"number\":42",
        "\"title\":\"Fix the login race\"",
        "\"description\":\"Two sessions could drop the token.\"",
        "\"side\":\"left\"",
        "\"in_reply_to\":10",
        "\"id\":10",
        "\"url\":\"https://github.com/owner/repo/pull/1#discussion_r10\"",
    ] {
        assert!(json.contains(expected), "missing {expected} in:\n{json}");
    }

    // An empty body maps to an empty description.
    let mut bare = pr;
    bare.description = String::new();
    assert_eq!(pr_snapshot(&bare).description, "");
}

/// A repository with one tracked file and one unstaged edit, plus an
/// `App` parked on that edit in the file/code panes.
fn worktree_app() -> (TempDirectory, Repository, App) {
    let temp = TempDirectory::new();
    let repo = Repository::init(&temp.0).unwrap();
    let signature = Signature::now("TUI Test", "tui@example.com").unwrap();
    fs::write(temp.0.join("tracked.txt"), "line 1\nline 2\nline 3\n").unwrap();
    let mut index = repo.index().unwrap();
    index.add_path(std::path::Path::new("tracked.txt")).unwrap();
    let tree_id = index.write_tree().unwrap();
    {
        let tree = repo.find_tree(tree_id).unwrap();
        repo.commit(
            Some("HEAD"),
            &signature,
            &signature,
            "Initial commit",
            &tree,
            &[],
        )
        .unwrap();
    }
    fs::write(
        temp.0.join("tracked.txt"),
        "line 1\nline 2 edited\nline 3\n",
    )
    .unwrap();

    let app = App::new(&repo, None, &LaunchOptions::default()).unwrap();
    assert_eq!(app.entries[0].label, "UNSTAGED");
    assert_eq!(app.selected_file, 0);
    assert_eq!(app.files[0].path, "tracked.txt");
    (temp, repo, app)
}

#[test]
fn worktree_poll_refreshes_the_displayed_file_contents() {
    let (temp, repo, mut app) = worktree_app();
    assert!(app.diff_rows.iter().any(|row| row.modified_changed));
    assert_eq!(
        app.diff_rows[1].modified_text, "line 2 edited",
        "the panes display the unstaged edit"
    );

    // An external editor rewrites the file. The first poll after the
    // interval picks it up and re-renders the code panes.
    fs::write(
        temp.0.join("tracked.txt"),
        "line 1\nline 2 externally\nline 3\n",
    )
    .unwrap();
    app.worktree_last_poll = std::time::Instant::now() - std::time::Duration::from_millis(300);
    app.poll_worktree(&repo);
    assert_eq!(app.diff_rows[1].modified_text, "line 2 externally");
    assert_eq!(app.selected, 0, "the entry selection is preserved");
    assert_eq!(app.selected_file, 0, "the file selection is preserved");

    // No further change: the next poll is a no-op (and cheap).
    let rows = app.diff_rows.len();
    app.worktree_last_poll = std::time::Instant::now() - std::time::Duration::from_millis(300);
    app.poll_worktree(&repo);
    assert_eq!(app.diff_rows.len(), rows);
    assert_eq!(app.diff_rows[1].modified_text, "line 2 externally");

    // Within the interval: nothing happens even if the tree changed.
    fs::write(temp.0.join("tracked.txt"), "line 1\nline 2 again\nline 3\n").unwrap();
    app.poll_worktree(&repo);
    assert_eq!(app.diff_rows[1].modified_text, "line 2 externally");
}

#[test]
fn worktree_poll_picks_up_new_and_staged_status_changes() {
    let (temp, repo, mut app) = worktree_app();

    // A new untracked file appears: the unstaged list and the file
    // pane grow, keeping the selection on the tracked file.
    fs::write(temp.0.join("new.txt"), "new\n").unwrap();
    app.worktree_last_poll = std::time::Instant::now() - std::time::Duration::from_millis(300);
    app.poll_worktree(&repo);
    assert_eq!(app.files.len(), 2);
    assert!(app.files.iter().any(|file| file.path == "new.txt"));
    assert_eq!(app.files[app.selected_file].path, "tracked.txt");

    // The selected file is deleted externally: the list keeps it as a
    // deletion change, and the modified pane now shows the file as
    // gone rather than stale content.
    fs::remove_file(temp.0.join("tracked.txt")).unwrap();
    app.worktree_last_poll = std::time::Instant::now() - std::time::Duration::from_millis(300);
    app.poll_worktree(&repo);
    let tracked = app
        .files
        .iter()
        .find(|file| file.path == "tracked.txt")
        .expect("a deletion is still a change: the file stays listed");
    assert_eq!(tracked.code, 'D');
    assert!(app.selected_file < app.files.len());
    assert_eq!(
        app.modified_note.as_deref(),
        Some("(file does not exist)"),
        "the pane must not keep the deleted file's content"
    );

    // Staging content externally: the poll rebuilds the entries (the
    // file moves from UNSTAGED to STAGED); with STAGED then selected,
    // a later re-stage of different content refreshes the panes from
    // the new index content even though the status lists are
    // unchanged (same path and code both times).
    let (temp2, repo2, mut app2) = worktree_app();
    let mut index = repo2.index().unwrap();
    index.add_path(std::path::Path::new("tracked.txt")).unwrap();
    index.write().unwrap();
    app2.worktree_last_poll = std::time::Instant::now() - std::time::Duration::from_millis(300);
    app2.poll_worktree(&repo2);
    app2.move_selection(1, &repo2).unwrap();
    assert_eq!(app2.entries[app2.selected].label, "STAGED");
    assert_eq!(app2.diff_rows[1].modified_text, "line 2 edited");

    fs::write(temp2.0.join("tracked.txt"), "line 1\nstaged edit\nline 3\n").unwrap();
    let mut index = repo2.index().unwrap();
    index.add_path(std::path::Path::new("tracked.txt")).unwrap();
    index.write().unwrap();
    app2.worktree_last_poll = std::time::Instant::now() - std::time::Duration::from_millis(300);
    app2.poll_worktree(&repo2);
    assert_eq!(app2.entries[app2.selected].label, "STAGED");
    assert_eq!(app2.files[app2.selected_file].path, "tracked.txt");
    assert_eq!(app2.diff_rows[1].modified_text, "staged edit");
}

#[test]
fn worktree_poll_is_inert_while_a_modal_is_open_or_in_pr_mode() {
    let (temp, repo, mut app) = worktree_app();

    // A modal is open: the poll must not redraw under it.
    app.modal = Some(super::Modal {
        title: "Test".to_owned(),
        message: "modal".to_owned(),
        scroll: 0,
        close_button: true,
        no_scroll: false,
        labels: Vec::new(),
        buttons: Vec::new(),
        button_selection: 0,
    });
    fs::write(
        temp.0.join("tracked.txt"),
        "line 1\nchanged under modal\nline 3\n",
    )
    .unwrap();
    app.worktree_last_poll = std::time::Instant::now() - std::time::Duration::from_millis(300);
    app.poll_worktree(&repo);
    assert_eq!(app.diff_rows[1].modified_text, "line 2 edited");

    // The modal closes: the next poll catches up.
    app.modal = None;
    app.poll_worktree(&repo);
    assert_eq!(app.diff_rows[1].modified_text, "changed under modal");

    // PR mode: the panes show remote data, never the working tree.
    let (temp2, repo2, mut pr_app) = worktree_app();
    pr_app.pr = Some(PrData {
        owner: "o".to_owned(),
        repository: "r".to_owned(),
        number: 7,
        head_sha: "h".to_owned(),
        base_sha: "b".to_owned(),
        base_branch: None,
        title: "T".to_owned(),
        description: String::new(),
        author: "a".to_owned(),
        created_at: "2026-01-01".to_owned(),
        url: "https://github.com/o/r/pull/7".to_owned(),
        commits: Vec::new(),
        files: Vec::new(),
        labels: Vec::new(),
        comments: HashMap::new(),
        review_comments: HashMap::new(),
        review_comment_counts: HashMap::new(),
        client: reqwest::blocking::Client::new(),
        provider: provider::test_spec_github(),
        provider_token: None,
    });
    fs::write(
        temp2.0.join("tracked.txt"),
        "line 1\npr mode edit\nline 3\n",
    )
    .unwrap();
    pr_app.worktree_last_poll = std::time::Instant::now() - std::time::Duration::from_millis(300);
    pr_app.poll_worktree(&repo2);
    assert_eq!(
        pr_app.diff_rows[1].modified_text, "line 2 edited",
        "PR mode must not refresh from the working tree"
    );
}

#[test]
fn forgejo_detail_json_deserializes() {
    let json = r#"{
            "head": {"sha": "abc123", "ref": "feature"},
            "base": {"sha": "def456", "ref": "main"},
            "labels": [{"name": "bug", "color": "0052cc"}],
            "title": "Fix the thing",
            "body": "description text",
            "user": {"login": "octocat"},
            "created_at": "2026-01-02T03:04:05Z",
            "html_url": "https://git.example.com/o/r/pulls/7",
            "draft": false
        }"#;
    let pull: FjPull = serde_json::from_str(json).unwrap();
    assert_eq!(pull.head.sha, "abc123");
    assert_eq!(pull.base.sha, "def456");
    assert_eq!(pull.base.ref_.as_deref(), Some("main"));
    assert_eq!(pull.labels.len(), 1);
    assert_eq!(pull.labels[0].color, "0052cc");
    assert_eq!(pull.user.as_ref().unwrap().login, "octocat");
    assert_eq!(
        pull.html_url.as_deref(),
        Some("https://git.example.com/o/r/pulls/7")
    );
}

#[test]
fn forgejo_issue_summary_keeps_pull_request_meta() {
    let json = r#"{
            "number": 15664,
            "title": "Bump xz",
            "state": "open",
            "updated_at": "2026-12-14T19:09:23+01:00",
            "labels": [{"name": "dependency-upgrade", "color": "0052cc"}],
            "user": {"login": "renovate"},
            "pull_request": {"merged": false, "draft": true, "html_url": "https://git.example.com/o/r/pulls/15664"}
        }"#;
    let issue: FjIssueSummary = serde_json::from_str(json).unwrap();
    assert_eq!(issue.number, 15664);
    assert_eq!(issue.pull_request.as_ref().unwrap().draft, Some(true));

    // A plain issue: no pull_request marker.
    let plain = r#"{
            "number": 1, "title": "t", "state": "open", "updated_at": "2026-12-14T19:09:23+01:00",
            "labels": [], "user": null
        }"#;
    let issue: FjIssueSummary = serde_json::from_str(plain).unwrap();
    assert!(issue.pull_request.is_none());
    assert!(issue.user.is_none());
}

#[test]
fn forgejo_reviews_and_comments_json_deserialize() {
    let json = r#"[{"id": 42, "commit_id": "deadbeef", "comments_count": 2, "state": "COMMENT"}]"#;
    let reviews: Vec<FjReview> = serde_json::from_str(json).unwrap();
    assert_eq!(reviews.len(), 1);
    assert_eq!(reviews[0].id, 42);
    assert_eq!(reviews[0].comments_count, 2);

    let json = r#"[{
            "id": 900,
            "pull_request_review_id": 42,
            "path": "src/lib.rs",
            "position": 107,
            "original_position": 88,
            "body": "nit",
            "user": {"login": "reviewer"},
            "created_at": "2026-12-14T20:00:00+01:00",
            "commit_id": "deadbeef",
            "original_commit_id": null
        }]"#;
    let comments: Vec<FjReviewComment> = serde_json::from_str(json).unwrap();
    assert_eq!(comments.len(), 1);
    assert_eq!(comments[0].position, 107);
    assert_eq!(comments[0].original_position, 88);
    assert_eq!(comments[0].commit_id.as_deref(), Some("deadbeef"));
}

#[test]
fn forgejo_comment_mapping_counts_and_positions() {
    let mut comments = HashMap::<String, Vec<PrCommentAnchor>>::new();
    let mut review_comments = HashMap::<String, Vec<PrReviewComment>>::new();
    let mut counts = HashMap::<String, usize>::new();
    let json = r#"[
            {"id": 1, "pull_request_review_id": 42, "path": "a.rs", "position": 107,
             "original_position": 0, "body": "right side", "user": {"login": "r"},
             "created_at": "2026-12-14T20:00:00Z", "commit_id": "headsha",
             "original_commit_id": null},
            {"id": 2, "pull_request_review_id": 42, "path": "b.rs", "position": 0,
             "original_position": 88, "body": "left side", "user": {"login": "r"},
             "created_at": "2026-12-14T20:01:00Z", "commit_id": null,
             "original_commit_id": "basesha"}
        ]"#;
    let list: Vec<FjReviewComment> = serde_json::from_str(json).unwrap();
    absorb_forgejo_review_comments(
        list,
        &mut comment_sinks(&mut comments, &mut review_comments, &mut counts),
        "https://git.example.com/o/r/pulls/7",
        &provider::ProviderKind::Forgejo,
    );
    assert_eq!(comments["a.rs"][0].line, 107);
    assert_eq!(comments["a.rs"][0].side, CommentSide::Right);
    assert_eq!(comments["b.rs"][0].line, 88);
    assert_eq!(comments["b.rs"][0].side, CommentSide::Left);
    assert_eq!(counts["headsha"], 1);
    assert_eq!(counts["basesha"], 1);
    assert_eq!(review_comments["a.rs"][0].in_reply_to_id, None);
}

#[test]
fn forgejo_file_status_is_normalized_at_mapping() {
    let files = vec![
        FjFile {
            filename: "a".to_owned(),
            previous_filename: None,
            status: "deleted".to_owned(),
            additions: 0,
            deletions: 3,
        },
        FjFile {
            filename: "b".to_owned(),
            previous_filename: None,
            status: "changed".to_owned(),
            additions: 1,
            deletions: 1,
        },
        FjFile {
            filename: "c".to_owned(),
            previous_filename: None,
            status: "renamed".to_owned(),
            additions: 0,
            deletions: 0,
        },
        FjFile {
            filename: "d".to_owned(),
            previous_filename: Some("d0".to_owned()),
            status: "added".to_owned(),
            additions: 5,
            deletions: 0,
        },
    ];
    let patches: std::collections::HashMap<String, Option<String>> = [
        ("a".to_owned(), Some("@@ -1,3 +0,0 @@\n-x\n".to_owned())),
        ("b".to_owned(), Some("@@ -1,1 +1,1 @@\n-y\n+z\n".to_owned())),
        ("c".to_owned(), None),
        ("d".to_owned(), Some("@@ -0,0 +1,5 @@\n+new\n".to_owned())),
    ]
    .into_iter()
    .collect();
    let files = forgejo_files(files, &patches);
    assert_eq!(files[0].status, "removed");
    assert_eq!(files[1].status, "modified");
    assert_eq!(files[2].status, "renamed");
    assert_eq!(files[2].patch, None);
    assert_eq!(files[3].previous_filename.as_deref(), Some("d0"));
    assert!(files[3].patch.as_deref().unwrap().starts_with("@@"));
}
