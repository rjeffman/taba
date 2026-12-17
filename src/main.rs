use std::{
    collections::HashMap,
    fs,
    io::{self, ErrorKind, Stdout},
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, TryRecvError},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use crossterm::{
    event::{
        self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind, KeyModifiers,
        MouseButton, MouseEvent, MouseEventKind,
    },
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use git2::{Delta, ErrorCode, Oid, Repository, Sort, Status, StatusOptions, Tree};
use ratatui::{
    Terminal,
    backend::CrosstermBackend,
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{
        Block, Borders, Clear, List, ListItem, ListState, Paragraph, Scrollbar,
        ScrollbarOrientation, ScrollbarState, Wrap,
    },
};
use serde::Deserialize;
use similar::{ChangeTag, TextDiff};
use syntect::{easy::HighlightLines, highlighting::ThemeSet, parsing::SyntaxSet};

mod cli;
mod provider;
mod review;
mod wrap;

#[derive(Clone, Copy)]
enum ChangeGroup {
    Unstaged,
    Staged,
}

#[derive(Clone, PartialEq)]
struct Change {
    code: char,
    path: String,
    repo_path: PathBuf,
    old_repo_path: Option<PathBuf>,
}

struct AlignedRow {
    original_number: Option<usize>,
    original_text: String,
    original_changed: bool,
    original_tokens: Vec<CodeToken>,
    original_has_comment: bool,
    modified_number: Option<usize>,
    modified_text: String,
    modified_changed: bool,
    modified_tokens: Vec<CodeToken>,
    modified_has_comment: bool,
}

#[derive(Clone)]
struct CodeToken {
    text: String,
    color: Color,
}

static SYNTAX_SET: LazyLock<SyntaxSet> = LazyLock::new(SyntaxSet::load_defaults_newlines);
static THEME_SET: LazyLock<ThemeSet> = LazyLock::new(ThemeSet::load_defaults);

#[derive(Clone)]
struct FileVersions {
    original: Option<Vec<u8>>,
    modified: Option<Vec<u8>>,
}

impl FileVersions {
    /// Content equality for change detection. `u8` slice equality
    /// compiles to a length check plus `memcmp`, so this is cheap
    /// even for large files; named for intent.
    fn same_content(&self, other: &Self) -> bool {
        self.original == other.original && self.modified == other.modified
    }
}

struct PatchLine {
    text: String,
    source_row: Option<usize>,
    commented: bool,
    /// A review finding/question (live or cached) cites a line in this
    /// hunk; drives the 🤖 marker in the patch pane.
    reviewed: bool,
}

enum EntryKind {
    Unstaged(Vec<Change>),
    Staged(Vec<Change>),
    Commit { id: String, message: String },
}

struct Entry {
    label: String,
    kind: EntryKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pane {
    Commits,
    Files,
    Patch,
    Code,
}

struct Modal {
    title: String,
    message: String,
    scroll: u16,
    close_button: bool,
    /// When true, the modal never scrolls (keyboard or mouse); used by
    /// the review progress modal.
    no_scroll: bool,
    labels: Vec<PrLabel>,
    /// Labeled action buttons rendered as a bottom row; each is
    /// clickable and maps to a `ModalAction`. Empty for plain modals.
    buttons: Vec<ModalButton>,
    /// Focused button index for keyboard selection.
    button_selection: usize,
}

/// One labeled button of a modal's action row.
pub(crate) struct ModalButton {
    label: String,
    action: ModalAction,
}

/// Actions a modal button can trigger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModalAction {
    /// Accept the re-run: start the review, replacing the cache.
    ConfirmRerun,
    /// Dismiss the modal without acting.
    Dismiss,
}

struct PullRequestSelector {
    owner: String,
    repository: String,
    label: String,
    items: Vec<PrSummary>,
    selected: usize,
}

/// Modal menu listing the configuration file's profiles plus the base
/// configuration; selecting one reloads `reviewer.toml` with it.
struct ProfileSelector {
    /// `(name, None)` entries for `[profiles.<name>]`, plus one
    /// `(None-label, Some(label))` base-configuration entry.
    entries: Vec<(String, Option<String>)>,
    selected: usize,
}

/// The `Ctrl+P` review-prompt window: a single-line text field where
/// the user types extra instructions for the reviewing agents.
/// `Enter` starts the review with the typed prompt; `Esc` closes it,
/// leaving the previous prompt unchanged.
struct PromptInput {
    /// Text typed so far (the next review's extra prompt).
    text: String,
    /// Cursor position as a char index into `text`.
    cursor: usize,
}

impl PromptInput {
    fn new(initial: &str) -> Self {
        Self {
            text: initial.to_owned(),
            cursor: initial.chars().count(),
        }
    }

    /// Insert a character at the cursor.
    fn insert(&mut self, character: char) {
        if self.text.chars().count() >= MAX_PROMPT_CHARS {
            return;
        }
        let byte = self.cursor_byte();
        self.text.insert(byte, character);
        self.cursor += 1;
    }

    /// Delete the character before the cursor, if any.
    fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let start = self.cursor_byte_before();
        let end = self.cursor_byte();
        self.text.replace_range(start..end, "");
        self.cursor -= 1;
    }

    /// Delete the character at the cursor, if any.
    fn delete(&mut self) {
        if self.cursor >= self.text.chars().count() {
            return;
        }
        let start = self.cursor_byte();
        let end = self
            .text
            .char_indices()
            .nth(self.cursor + 1)
            .map_or(self.text.len(), |(byte, _)| byte);
        self.text.replace_range(start..end, "");
    }

    /// Move the cursor one character left/right, clamped.
    fn move_cursor(&mut self, offset: isize) {
        let count = self.text.chars().count() as isize;
        self.cursor = (self.cursor as isize + offset).clamp(0, count.max(0)) as usize;
    }

    /// Move the cursor to the start or end of the text.
    fn move_cursor_home_end(&mut self, home: bool) {
        self.cursor = if home { 0 } else { self.text.chars().count() };
    }

    /// Byte offset of the cursor within `text`.
    fn cursor_byte(&self) -> usize {
        self.text
            .char_indices()
            .nth(self.cursor)
            .map_or(self.text.len(), |(byte, _)| byte)
    }

    /// Byte offset of the character before the cursor.
    fn cursor_byte_before(&self) -> usize {
        self.text
            .char_indices()
            .nth(self.cursor - 1)
            .map_or(0, |(byte, _)| byte)
    }
}

/// Hard cap of the extra prompt: keeps the window's input logic and the
/// request size predictable; agents receive the trimmed text.
const MAX_PROMPT_CHARS: usize = 4000;

/// TUI-side profile choice: the base configuration (explicitly, so a
/// file-level `profile` key does not reapply), a named profile, or
/// whatever the configuration decides on its own.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
enum ProfileChoice {
    #[default]
    Auto,
    Base,
    Named(String),
}

impl ProfileChoice {
    fn selection(&self) -> reviewer::ProfileSelection<'_> {
        match self {
            ProfileChoice::Auto => reviewer::ProfileSelection::Default,
            ProfileChoice::Base => reviewer::ProfileSelection::Base,
            ProfileChoice::Named(name) => reviewer::ProfileSelection::Named(name),
        }
    }

    /// The named profile to show as current, if any.
    fn name(&self) -> Option<&str> {
        match self {
            ProfileChoice::Auto | ProfileChoice::Base => None,
            ProfileChoice::Named(name) => Some(name),
        }
    }
}

/// Result of the initial `reviewer.toml` load in [`App::new`].
struct InitialConfig {
    /// TUI profile choice derived from the command line.
    choice: ProfileChoice,
    /// Profile names defined in the configuration file.
    available: Vec<String>,
}

impl InitialConfig {
    fn load(cli_profile: Option<String>, config: Option<&Path>) -> Self {
        let choice = match cli_profile {
            Some(name) => ProfileChoice::Named(name.clone()),
            None => ProfileChoice::Auto,
        };
        match reviewer::Config::load(config, choice.selection()) {
            Ok(config) => Self {
                choice,
                available: config.available_profiles,
            },
            Err(_) => {
                // A broken configuration must not stop the TUI: the
                // browser keeps working and the review reports the
                // error. Profiles cannot be selected without a file.
                Self {
                    choice,
                    available: Vec::new(),
                }
            }
        }
    }
}

/// Everything the TUI needs to know about how it was started: the
/// review target selected on the command line, the reviewer options
/// shared with headless mode, and the launch-time behaviors.
#[derive(Default)]
pub(crate) struct LaunchOptions {
    /// `--repo OWNER/REPO` with `--pr NUM` or `--label LABEL`, resolved
    /// with the provider to use.
    pub pr_spec: Option<PrLaunch>,
    /// `--review`: start the review right away (PR, patch, or current
    /// changes) instead of waiting for `Ctrl+R`.
    pub auto_review: bool,
    /// `--stats`: print review statistics to stderr after the TUI exits.
    pub stats: bool,
    /// `-p` / `--profile NAME`: reviewer.toml profile.
    pub profile: Option<String>,
    /// `-c` / `--config FILE`: explicit reviewer configuration file.
    pub config: Option<PathBuf>,
    /// `--base-url URL`: provider API base-URL override.
    pub base_url: Option<String>,
    /// `-a` / `--agents LIST`: specialist subset to run.
    pub agents: Option<Vec<String>>,
    /// `--patch FILE`: review this diff instead of the worktree.
    pub patch: Option<PathBuf>,
    /// `--report FILE`: review report to import at startup.
    pub import_report: Option<PathBuf>,
    /// `--prompt TEXT`: extra instructions for the reviewing agents;
    /// seeds the `Ctrl+P` window's prompt and the auto-started review.
    pub extra_prompt: Option<String>,
}

struct HighlightResult {
    generation: u64,
    original_tokens: Vec<Vec<CodeToken>>,
    modified_tokens: Vec<Vec<CodeToken>>,
}

#[derive(Clone)]
struct PrLabel {
    name: String,
    background: Color,
    foreground: Color,
}

/// Outcome of a pull-request refresh (`R`): the head SHAs before and
/// after the re-fetch, for status-line feedback.
struct PrRefresh {
    old_head: String,
    new_head: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CommentSide {
    Left,
    Right,
}

struct PrCommentAnchor {
    line: u32,
    side: CommentSide,
}

struct PrReviewComment {
    id: u64,
    in_reply_to_id: Option<u64>,
    line: Option<u32>,
    side: CommentSide,
    body: String,
    author: String,
    created_at: String,
    /// Permalink to the comment on the provider's web UI; always set
    /// (the API's `html_url` when present, else a constructed anchor).
    url: String,
}

struct PrData {
    owner: String,
    repository: String,
    /// The provider this pull request was fetched from.
    pub(crate) provider: provider::ProviderSpec,
    /// PR number on the provider; used to tag saved report file names.
    pub(crate) number: u64,
    head_sha: String,
    base_sha: String,
    /// The branch the PR targets (`base.ref`), when the provider reports it.
    base_branch: Option<String>,
    title: String,
    description: String,
    author: String,
    created_at: String,
    url: String,
    commits: Vec<PrCommit>,
    files: Vec<PrFile>,
    labels: Vec<PrLabel>,
    comments: HashMap<String, Vec<PrCommentAnchor>>,
    review_comments: HashMap<String, Vec<PrReviewComment>>,
    review_comment_counts: HashMap<String, usize>,
    client: reqwest::blocking::Client,
    /// Provider API token used for this fetch, replayed by the
    /// checkout materialization's `git fetch`. Never rendered.
    pub(crate) provider_token: Option<String>,
}

struct PrCommit {
    sha: String,
    message: String,
}

struct PrSummary {
    number: u64,
    title: String,
    state: String,
    draft: bool,
    author: String,
    updated_at: String,
    labels: Vec<PrLabel>,
}

struct PrFile {
    filename: String,
    previous_filename: Option<String>,
    status: String,
    additions: u32,
    deletions: u32,
    patch: Option<String>,
}

struct PrSpec {
    /// The provider to fetch from.
    pub(crate) provider: provider::ProviderSpec,
    owner: String,
    repository: String,
    number: u64,
}

#[derive(Clone)]
struct RepoSpec {
    owner: String,
    repository: String,
}

/// A pull-request launch target: the provider to talk to plus the
/// repo/number or label selector. `number` and `label` are mutually
/// exclusive (`--pr` vs `--label`); exactly one is set.
#[derive(Clone)]
pub(crate) struct PrLaunch {
    pub provider: provider::ProviderSpec,
    pub spec: RepoSpec,
    pub number: Option<u64>,
    pub label: Option<String>,
}

#[derive(Deserialize)]
struct GithubPullRequest {
    head: GithubBranch,
    base: GithubBranch,
    labels: Vec<GithubLabel>,
    title: String,
    body: Option<String>,
    user: Option<GithubUser>,
    created_at: Option<String>,
    html_url: Option<String>,
}

#[derive(Deserialize)]
struct GithubPullRequestSummary {
    number: u64,
    title: String,
    state: String,
    draft: Option<bool>,
    user: Option<GithubUser>,
    updated_at: String,
    labels: Vec<GithubLabel>,
    pull_request: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct GithubBranch {
    sha: String,
    r#ref: Option<String>,
}

#[derive(Deserialize)]
struct GithubLabel {
    name: String,
    color: String,
}

#[derive(Deserialize)]
struct GithubPullRequestCommit {
    sha: String,
    commit: GithubCommitData,
}

#[derive(Deserialize)]
struct GithubCommitData {
    message: String,
}

#[derive(Deserialize)]
struct GithubPullRequestFile {
    filename: String,
    previous_filename: Option<String>,
    status: String,
    additions: u32,
    deletions: u32,
    patch: Option<String>,
}

#[derive(Deserialize)]
struct GithubReviewComment {
    id: u64,
    in_reply_to_id: Option<u64>,
    path: String,
    line: Option<u32>,
    side: Option<String>,
    body: String,
    user: Option<GithubUser>,
    created_at: String,
    commit_id: Option<String>,
    original_commit_id: Option<String>,
    html_url: Option<String>,
}

#[derive(Deserialize)]
struct GithubUser {
    login: String,
}

#[derive(Deserialize)]
struct FjBranch {
    sha: String,
    #[serde(rename = "ref")]
    #[allow(dead_code)]
    ref_: Option<String>,
}

#[derive(Deserialize)]
struct FjLabel {
    name: String,
    color: String,
}

#[derive(Deserialize)]
struct FjUser {
    login: String,
}

#[derive(Deserialize)]
struct FjPull {
    head: FjBranch,
    base: FjBranch,
    #[serde(default)]
    labels: Vec<FjLabel>,
    title: String,
    body: Option<String>,
    user: Option<FjUser>,
    created_at: Option<String>,
    html_url: Option<String>,
    #[allow(dead_code)]
    draft: Option<bool>,
}

#[derive(Deserialize)]
struct FjPullRequestMeta {
    draft: Option<bool>,
    #[allow(dead_code)]
    html_url: Option<String>,
}

#[derive(Deserialize)]
struct FjIssueSummary {
    number: u64,
    title: String,
    state: String,
    updated_at: String,
    #[serde(default)]
    labels: Vec<FjLabel>,
    user: Option<FjUser>,
    pull_request: Option<FjPullRequestMeta>,
}

#[derive(Deserialize)]
struct FjFile {
    filename: String,
    previous_filename: Option<String>,
    status: String,
    additions: u32,
    deletions: u32,
    // Forgejo returns no patch text; it is synthesized from
    // pulls/{n}.diff.
}

#[derive(Deserialize)]
struct FjCommit {
    sha: String,
    commit: FjCommitData,
}

#[derive(Deserialize)]
struct FjCommitData {
    message: String,
}

#[derive(Deserialize)]
struct FjReview {
    id: u64,
    #[serde(default)]
    comments_count: u64,
    #[allow(dead_code)]
    state: Option<String>,
}

#[derive(Deserialize)]
struct FjReviewComment {
    id: u64,
    path: String,
    #[serde(default)]
    position: u64,
    #[serde(default)]
    original_position: u64,
    body: String,
    user: Option<FjUser>,
    created_at: String,
    commit_id: Option<String>,
    original_commit_id: Option<String>,
    html_url: Option<String>,
}

struct App {
    entries: Vec<Entry>,
    selected: usize,
    pr: Option<PrData>,
    files: Vec<Change>,
    selected_file: usize,
    patch_lines: Vec<PatchLine>,
    selected_patch: usize,
    modal: Option<Modal>,
    selector: Option<PullRequestSelector>,
    history_offset: usize,
    files_offset: usize,
    patch_offset: usize,
    last_commit_click: Option<(usize, u16, u16, Instant)>,
    last_code_click: Option<(usize, u16, u16, Instant)>,
    highlight_generation: u64,
    highlight_rx: Option<Receiver<HighlightResult>>,
    highlight_cancel: Option<Arc<AtomicBool>>,
    diff_rows: Vec<AlignedRow>,
    original_note: Option<String>,
    modified_note: Option<String>,
    active_pane: Pane,
    selected_code_row: usize,
    code_viewport_height: usize,
    diff_vertical: u16,
    diff_horizontal: u16,
    /// Soft line-break mode of the code panes (`w`).
    wrap_mode: wrap::WrapMode,
    /// Content width available to code lines in the panes; synced by
    /// `draw` like `code_viewport_height` and `0` before the first
    /// frame (wrapping then degenerates to one line per row).
    code_wrap_width: usize,
    /// Rendered-line layout of `diff_rows` under `wrap_mode`; `None`
    /// when stale (rows, tokens, mode, or width changed).
    code_layout: Option<wrap::CodeLayout>,
    review: review::ReviewState,
    /// The provider pull requests are fetched from (from the launch,
    /// or the built-in github default when none was requested).
    provider: provider::ProviderSpec,
    /// Reviewer configuration profile choice (`-p/--profile`, or the
    /// TUI profile selector).
    profile: ProfileChoice,
    /// Profile names available in `reviewer.toml` (empty when the file
    /// is missing or unreadable); drives the profile selector modal.
    available_profiles: Vec<String>,
    /// Open profile-selector modal (`P`).
    profile_selector: Option<ProfileSelector>,
    /// Open review-prompt window (`Ctrl+P`): extra instructions the
    /// user types for the reviewing agents.
    prompt_input: Option<PromptInput>,
    /// Explicit reviewer configuration file (`-c/--config`); `None`
    /// discovers `reviewer.toml`.
    config_path: Option<PathBuf>,
    /// Provider API base-URL override (`--base-url`).
    base_url: Option<String>,
    /// Specialist subset to run (`-a/--agents`); `None` runs all
    /// enabled agents.
    agents: Option<Vec<String>>,
    /// Diff file to review instead of the working tree (`--patch`).
    patch: Option<PathBuf>,
    /// `--review`: start the review right away, including after a
    /// pull request is picked in the `--label` selector.
    auto_review: bool,
    /// Screen rect of the PR header (URL line is clickable).
    pr_header_rect: Option<Rect>,
    /// Message-area geometry (width, height) of the last drawn modal;
    /// the findings-modal selection scrolling uses it to keep the
    /// selected entry inside the visible window.
    modal_viewport: (usize, usize),
    /// Whether mouse capture is enabled; when off, the terminal's native
    /// text selection works.
    mouse_capture: bool,
    /// What the code panes last displayed, so external file edits are
    /// detected and the panes refreshed (local mode only).
    displayed_versions: Option<FileVersions>,
    /// Instant of the last working-tree poll; spacing the polls keeps
    /// a large tree from being fingerprinted on every frame.
    worktree_last_poll: Instant,
    /// Absolute path of the reviewed repository's working tree (or the
    /// git dir for bare repositories); shown on the status line.
    repo_root: PathBuf,
}

#[derive(Clone, Copy)]
struct UiAreas {
    header: Rect,
    content: Rect,
    status: Rect,
    commits: Rect,
    files: Rect,
    patch: Rect,
    original: Rect,
    modified: Rect,
}

const MIN_PANE_HEIGHT: u16 = 7;
const MIN_TERMINAL_HEIGHT: u16 = MIN_PANE_HEIGHT * 3 + 1;

/// How often the TUI polls the working tree for external changes
/// (files edited, staged, or untracked by another program while the
/// TUI is open). The loop wakes at 100ms; two ticks space the polls
/// so a large tree is not fingerprinted on every frame.
const WORKTREE_POLL_INTERVAL: Duration = Duration::from_millis(200);

impl App {
    fn new(repo: &Repository, pr: Option<PrData>, launch: &LaunchOptions) -> Result<Self> {
        let initial = InitialConfig::load(launch.profile.clone(), launch.config.as_deref());
        let provider = launch
            .pr_spec
            .as_ref()
            .map(|launch| launch.provider.clone())
            .unwrap_or_else(provider::ProviderSpec::builtin_github);
        let (unstaged, staged) = load_worktree_changes(repo)?;
        let files = unstaged.clone();
        let mut entries = Vec::new();
        if pr.is_none() {
            entries.extend([
                Entry {
                    label: "UNSTAGED".to_owned(),
                    kind: EntryKind::Unstaged(unstaged),
                },
                Entry {
                    label: "STAGED".to_owned(),
                    kind: EntryKind::Staged(staged),
                },
            ]);
        }

        if let Some(pr_data) = &pr {
            for commit in &pr_data.commits {
                let message = sanitize_terminal_text(&commit.message);
                let summary = message.lines().next().unwrap_or("(no commit message)");
                let comment_count = pr_data
                    .review_comment_counts
                    .get(&commit.sha)
                    .copied()
                    .unwrap_or(0);
                let comment_count = if comment_count > 0 {
                    format!("  💬 {comment_count}")
                } else {
                    String::new()
                };
                entries.push(Entry {
                    label: format!("{}  {summary}{comment_count}", &commit.sha[..7]),
                    kind: EntryKind::Commit {
                        id: commit.sha.clone(),
                        message,
                    },
                });
            }
        } else if let Ok(head) = repo.head()
            && let Some(head_id) = head.target()
        {
            let mut revwalk = repo.revwalk().context("could not read commit history")?;
            revwalk.set_sorting(Sort::TIME)?;
            revwalk.push(head_id)?;

            for oid in revwalk {
                let oid = oid.context("could not read a commit from history")?;
                let commit = repo
                    .find_commit(oid)
                    .with_context(|| format!("could not read commit {oid}"))?;
                let message =
                    sanitize_terminal_text(commit.message().unwrap_or("(no commit message)"));
                let summary = sanitize_terminal_text(
                    commit
                        .summary()
                        .unwrap_or("(no commit message)")
                        .lines()
                        .next()
                        .unwrap_or("(no commit message)"),
                );
                let short_id = oid.to_string();

                entries.push(Entry {
                    label: format!("{}  {summary}", &short_id[..7]),
                    kind: EntryKind::Commit {
                        id: short_id,
                        message,
                    },
                });
            }
        }

        let mut app = Self {
            entries,
            selected: 0,
            pr,
            files,
            selected_file: 0,
            patch_lines: Vec::new(),
            selected_patch: 0,
            modal: None,
            selector: None,
            history_offset: 0,
            files_offset: 0,
            patch_offset: 0,
            last_commit_click: None,
            last_code_click: None,
            highlight_generation: 0,
            highlight_rx: None,
            highlight_cancel: None,
            diff_rows: Vec::new(),
            original_note: None,
            modified_note: None,
            active_pane: Pane::Files,
            selected_code_row: 0,
            code_viewport_height: 5,
            diff_vertical: 0,
            diff_horizontal: 0,
            wrap_mode: wrap::WrapMode::default(),
            code_wrap_width: 0,
            code_layout: None,
            profile: initial.choice,
            available_profiles: initial.available,
            profile_selector: None,
            prompt_input: None,
            config_path: launch.config.clone(),
            base_url: launch.base_url.clone(),
            agents: launch.agents.clone(),
            patch: launch.patch.clone(),
            auto_review: launch.auto_review,
            repo_root: repo
                .workdir()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| repo.path().to_path_buf()),
            review: review::ReviewState::default(),
            provider,
            displayed_versions: None,
            worktree_last_poll: Instant::now(),
            pr_header_rect: None,
            modal_viewport: (0, 0),
            mouse_capture: true,
        };
        app.review.extra_prompt = launch
            .extra_prompt
            .as_deref()
            .map_or_else(String::new, |prompt| prompt.trim().to_owned());
        app.refresh_comparison(repo)?;
        if app.patch.is_none() {
            // A patch review has its own target; only worktree and PR
            // reviews restore a cached result at startup.
            app.restore_cached_review(repo);
        }
        Ok(app)
    }

    fn open_selector(&mut self, repo: RepoSpec, label: String, items: Vec<PrSummary>) {
        self.selector = Some(PullRequestSelector {
            owner: repo.owner,
            repository: repo.repository,
            label,
            items,
            selected: 0,
        });
    }

    /// Open the profile selector modal. Entries are the base
    /// configuration followed by every profile defined in
    /// `reviewer.toml`; the current selection is preselected.
    fn open_profile_selector(&mut self) {
        if self.review.is_running() || self.selector.is_some() || self.prompt_input.is_some() {
            return;
        }
        let mut entries: Vec<(String, Option<String>)> =
            vec![("(base configuration)".to_owned(), None)];
        entries.extend(
            self.available_profiles
                .iter()
                .map(|name| (name.clone(), Some(name.clone()))),
        );
        let selected = match self.profile.name() {
            Some(name) => entries
                .iter()
                .position(|(_, profile)| profile.as_deref() == Some(name))
                .unwrap_or(0),
            None => 0,
        };
        self.profile_selector = Some(ProfileSelector { entries, selected });
    }

    /// Open the review-prompt window (`Ctrl+P`), pre-filled with the
    /// prompt of the last review started this session so it can be
    /// edited and re-run.
    fn open_prompt_input(&mut self) {
        if self.review.is_running() || self.selector.is_some() || self.profile_selector.is_some() {
            return;
        }
        let initial = self.review.extra_prompt.clone();
        self.prompt_input = Some(PromptInput::new(&initial));
    }

    /// Open the keyboard-shortcuts modal (`h`).
    fn open_help_modal(&mut self) {
        if self.review.is_running() || self.selector.is_some() {
            return;
        }
        self.modal = Some(Modal {
            title: "Keyboard shortcuts".to_owned(),
            message: keyboard_shortcuts_help(),
            scroll: 0,
            close_button: true,
            no_scroll: false,
            labels: Vec::new(),
            buttons: Vec::new(),
            button_selection: 0,
        });
    }

    fn move_profile_selection(&mut self, offset: isize) {
        if let Some(selector) = &mut self.profile_selector {
            selector.selected = (selector.selected as isize + offset)
                .clamp(0, selector.entries.len().saturating_sub(1) as isize)
                as usize;
        }
    }

    /// Apply the selected profile: the next review loads `reviewer.toml`
    /// with it. With no entry selected (empty list) the modal simply
    /// closes.
    fn confirm_profile_selection(&mut self) {
        let selector = self.profile_selector.take();
        if let Some(selector) = selector
            && let Some((_, profile)) = selector.entries.get(selector.selected)
        {
            self.profile = match profile {
                Some(name) => ProfileChoice::Named(name.clone()),
                None => ProfileChoice::Base,
            };
        }
    }

    fn move_selector(&mut self, offset: isize) {
        if let Some(selector) = &mut self.selector {
            selector.selected = (selector.selected as isize + offset)
                .clamp(0, selector.items.len().saturating_sub(1) as isize)
                as usize;
        }
    }

    fn select_pull_request(&mut self, repo: &Repository) -> Result<()> {
        let selector = self
            .selector
            .take()
            .context("pull-request selector is not open")?;
        let item = selector
            .items
            .get(selector.selected)
            .context("invalid pull-request selection")?;
        let pr = fetch_pr_data(
            &PrSpec {
                provider: self.provider.clone(),
                owner: selector.owner,
                repository: selector.repository,
                number: item.number,
            },
            self.provider.token().as_deref(),
        )?;
        self.pr = Some(pr);
        self.rebuild_entries(repo)?;
        self.restore_cached_review(repo);
        // `--review` with `--label`: the picked pull request is the
        // review target, so start it as soon as it is selected.
        if self.auto_review {
            self.start_review(repo);
        }
        Ok(())
    }

    /// Refresh the open pull request from the provider (`R`): re-fetch
    /// its data, rebuild the commit list, and restore the cached
    /// review for the (possibly new) head. The review prompt is
    /// untouched, so the next `Ctrl+R` re-runs with the same extra
    /// prompt. Returns the old and new head SHAs for status feedback.
    fn refresh_pr(&mut self, repo: &Repository) -> Result<PrRefresh> {
        let pr = self
            .pr
            .as_ref()
            .context("no pull request is open (PR mode only)")?;
        let spec = PrSpec {
            provider: pr.provider.clone(),
            owner: pr.owner.clone(),
            repository: pr.repository.clone(),
            number: pr.number,
        };
        let fresh = fetch_pr_data(&spec, pr.provider.token().as_deref())?;
        Ok(self.apply_pr_refresh(repo, fresh))
    }

    /// Install a freshly fetched pull request: rebuild the commit
    /// list and restore the cached review for the (possibly new)
    /// head. [`refresh_pr`] without the network fetch, so tests can
    /// drive the state update directly.
    fn apply_pr_refresh(&mut self, repo: &Repository, fresh: PrData) -> PrRefresh {
        let old_head = self
            .pr
            .as_ref()
            .map(|pr| pr.head_sha.clone())
            .unwrap_or_default();
        let new_head = fresh.head_sha.clone();
        self.pr = Some(fresh);
        self.rebuild_entries(repo).ok();
        self.restore_cached_review(repo);
        PrRefresh { old_head, new_head }
    }

    /// Result modal of a pull-request refresh: what head the PR moved
    /// from and to, and that the next `Ctrl+R` re-runs with the same
    /// prompt.
    fn open_pr_refresh_modal(&mut self, refresh: PrRefresh) {
        let short = |sha: &str| -> String { sha.chars().take(7).collect() };
        let message = if refresh.old_head == refresh.new_head {
            "The pull request is unchanged: its head is still the same \
             commit, so the next Ctrl+R reviews the same diff with the \
             same prompt."
                .to_owned()
        } else {
            format!(
                "The pull request moved from {} to {}.\n\nThe next Ctrl+R \
                 reviews the updated diff; the review prompt is unchanged.",
                short(&refresh.old_head),
                short(&refresh.new_head)
            )
        };
        self.modal = Some(Modal {
            title: format!(
                "Pull request refreshed · #{}",
                self.pr.as_ref().map_or(0, |pr| pr.number)
            ),
            message,
            scroll: 0,
            close_button: true,
            no_scroll: false,
            labels: Vec::new(),
            buttons: Vec::new(),
            button_selection: 0,
        });
    }

    fn rebuild_entries(&mut self, repo: &Repository) -> Result<()> {
        let (unstaged, staged) = load_worktree_changes(repo)?;
        let mut entries = Vec::new();
        if self.pr.is_none() {
            entries.extend([
                Entry {
                    label: "UNSTAGED".to_owned(),
                    kind: EntryKind::Unstaged(unstaged),
                },
                Entry {
                    label: "STAGED".to_owned(),
                    kind: EntryKind::Staged(staged),
                },
            ]);
        }
        if let Some(pr) = &self.pr {
            entries.extend(pr.commits.iter().map(|commit| Entry {
                label: format!(
                        "{}  {}",
                        &commit.sha[..7],
                        commit
                            .message
                            .lines()
                            .next()
                            .unwrap_or("(no commit message)")
                    ),
                kind: EntryKind::Commit {
                    id: commit.sha.clone(),
                    message: commit.message.clone(),
                },
            }));
        }
        self.entries = entries;
        self.selected = 0;
        self.refresh_files(repo)
    }

    fn selected_entry(&self) -> &Entry {
        &self.entries[self.selected]
    }

    fn message(&self) -> String {
        match &self.selected_entry().kind {
            EntryKind::Commit { message, .. } => message.clone(),
            EntryKind::Unstaged(changes) => change_details("UNSTAGED", changes),
            EntryKind::Staged(changes) => change_details("STAGED", changes),
        }
    }

    fn open_selected_modal(&mut self) {
        let title = match &self.selected_entry().kind {
            EntryKind::Commit { id, .. } => format!("Commit message · {}", &id[..7]),
            EntryKind::Unstaged(_) => "UNSTAGED changes".to_owned(),
            EntryKind::Staged(_) => "STAGED changes".to_owned(),
        };
        let labels = if matches!(&self.selected_entry().kind, EntryKind::Commit { .. }) {
            self.pr
                .as_ref()
                .map_or_else(Vec::new, |pr| pr.labels.clone())
        } else {
            Vec::new()
        };
        self.modal = Some(Modal {
            title,
            message: self.message(),
            scroll: 0,
            close_button: matches!(&self.selected_entry().kind, EntryKind::Commit { .. }),
            no_scroll: false,
            labels,
            buttons: Vec::new(),
            button_selection: 0,
        });
    }

    fn open_comment_modal_for_row(&mut self, row_index: usize) -> bool {
        if !matches!(&self.selected_entry().kind, EntryKind::Commit { .. }) {
            return false;
        }
        let Some(pr) = &self.pr else {
            return false;
        };
        let Some(path) = self
            .files
            .get(self.selected_file)
            .map(|file| file.path.clone())
        else {
            return false;
        };
        let Some(row) = self.diff_rows.get(row_index) else {
            return false;
        };
        let Some(comments) = pr.review_comments.get(&path) else {
            return false;
        };
        let Some((line, message)) = review_thread_for_row(comments, row) else {
            return false;
        };
        self.modal = Some(Modal {
            title: format!("Review comments · {path}:{line}"),
            message,
            scroll: 0,
            close_button: false,
            no_scroll: false,
            labels: Vec::new(),
            buttons: Vec::new(),
            button_selection: 0,
        });
        true
    }

    /// Whether a cached/live review entry marks this diff row (used for
    /// the robot marker's double-click target).
    fn review_entries_at_row(&self, row_index: usize) -> bool {
        let Some(path) = self
            .files
            .get(self.selected_file)
            .map(|file| file.path.clone())
        else {
            return false;
        };
        self.diff_rows
            .get(row_index)
            .and_then(|row| row.modified_number)
            .is_some_and(|line| !self.review.entries_at(&path, Some(line)).is_empty())
    }

    /// Open the review finding/question modal for the 🤖 marker on a
    /// diff row, mirroring the pull-request comment-thread modal.
    fn open_review_marker_modal_for_row(&mut self, row_index: usize) -> bool {
        let Some(path) = self
            .files
            .get(self.selected_file)
            .map(|file| file.path.clone())
        else {
            return false;
        };
        let Some(row) = self.diff_rows.get(row_index) else {
            return false;
        };
        let Some(line) = row.modified_number else {
            return false;
        };
        let entries = self.review.entries_at(&path, Some(line));
        if entries.is_empty() {
            return false;
        }
        let mut message = String::new();
        for (index, entry) in entries.iter().enumerate() {
            if index > 0 {
                message.push_str("\n\n");
            }
            match entry {
                review::Entry::Finding(finding) => {
                    message.push_str(&format!("🤖 [{}] {}\n", finding.severity, finding.title));
                    message.push_str(&format!("    {}\n", finding.problem));
                    message.push_str(&format!("    Impact: {}\n", finding.impact));
                    message.push_str(&format!("    Evidence: {}\n", finding.evidence));
                    if let Some(recommendation) = &finding.recommendation {
                        message.push_str(&format!("    Recommendation: {recommendation}\n"));
                    }
                    if let Some(verdict) = finding.comment_verdict {
                        message.push_str(&format!("    Verdict: {}\n", verdict.as_str()));
                    }
                    if let Some(url) = &finding.comment_url {
                        message.push_str(&format!("    Comment: {url}\n"));
                    }
                }
                review::Entry::Question(question) => {
                    message.push_str(&format!("🤖 [question] {}\n", question.title));
                    message.push_str(&format!("    {}\n", question.problem));
                    message.push_str(&format!("    Confidence: {}\n", question.confidence));
                    if let Some(rationale) = &question.rationale {
                        message.push_str(&format!("    Rationale: {rationale}\n"));
                    }
                    if let Some(verdict) = question.comment_verdict {
                        message.push_str(&format!("    Verdict: {}\n", verdict.as_str()));
                    }
                    if let Some(url) = &question.comment_url {
                        message.push_str(&format!("    Comment: {url}\n"));
                    }
                }
            }
        }
        self.modal = Some(Modal {
            title: format!("Review · {path}:{line}"),
            message,
            scroll: 0,
            close_button: false,
            no_scroll: false,
            labels: Vec::new(),
            buttons: Vec::new(),
            button_selection: 0,
        });
        true
    }

    /// The action of the modal button at screen coordinates (x, y), if
    /// any. Buttons render as one right-aligned row of `[ label ]`
    /// spans, so the click column is matched against each span's
    /// offset from the right edge.
    fn modal_button_at(&self, area: Rect, x: u16, y: u16) -> Option<ModalAction> {
        let modal = self.modal.as_ref()?;
        if modal.buttons.is_empty() {
            return None;
        }
        let row = inset_right(modal_button_rect(area)?, 2);
        if y != row.y {
            return None;
        }
        let total: usize = modal
            .buttons
            .iter()
            .map(|button| button.label.chars().count() + 4)
            .sum();
        if total > row.width as usize {
            return None;
        }
        let start = row.x as isize + row.width as isize - total as isize;
        let mut offset = start;
        for button in &modal.buttons {
            let width = button.label.chars().count() + 4;
            let end = offset + width as isize;
            if (x as isize) >= offset && (x as isize) < end {
                return Some(button.action);
            }
            offset = end;
        }
        None
    }

    /// Move the focused modal button; wraps around the row.
    fn move_modal_button_selection(&mut self, offset: isize) {
        let Some(modal) = self.modal.as_mut() else {
            return;
        };
        let count = modal.buttons.len();
        if count < 2 {
            return;
        }
        modal.button_selection =
            (modal.button_selection as isize + offset).rem_euclid(count as isize) as usize;
    }

    fn note_comparison_ready(&mut self) {
        if let Some((index, x, y, _)) = self.last_commit_click {
            self.last_commit_click = Some((index, x, y, Instant::now()));
        }
    }

    fn refresh_files(&mut self, repo: &Repository) -> Result<()> {
        self.files = match &self.selected_entry().kind {
            EntryKind::Unstaged(changes) | EntryKind::Staged(changes) => changes.clone(),
            EntryKind::Commit { id, .. } => match &self.pr {
                Some(pr) => pr.files.iter().map(pr_file_change).collect(),
                None => load_commit_files(repo, id, None)?,
            },
        };
        self.selected_file = 0;
        self.files_offset = 0;
        self.patch_offset = 0;
        self.selected_code_row = 0;
        self.diff_vertical = 0;
        self.diff_horizontal = 0;
        self.refresh_comparison(repo)
    }

    fn refresh_comparison(&mut self, repo: &Repository) -> Result<()> {
        let versions = self.file_versions(repo)?;
        // What the panes are about to display; the worktree poll
        // compares against this to detect external edits.
        self.displayed_versions = versions.clone();
        let Some(FileVersions { original, modified }) = versions else {
            self.diff_rows.clear();
            self.code_layout = None;
            self.original_note = Some("Select a changed file to review.".to_owned());
            self.modified_note = self.original_note.clone();
            self.patch_lines = vec![PatchLine {
                text: "No patch available for this file.".to_owned(),
                source_row: None,
                commented: false,
                reviewed: false,
            }];
            self.selected_patch = 0;
            self.patch_offset = 0;
            self.selected_code_row = 0;
            self.update_code_scroll();
            self.cancel_highlighting();
            self.note_comparison_ready();
            return Ok(());
        };

        let (original_text, original_note) = content_for_review(original);
        let (modified_text, modified_note) = content_for_review(modified);
        self.diff_rows = align_file_lines(&original_text, &modified_text);
        self.code_layout = None;
        let pr_comment_context = match (&self.pr, &self.selected_entry().kind) {
            (Some(pr), EntryKind::Commit { .. }) => Some(pr),
            _ => None,
        };
        if let Some(pr) = pr_comment_context
            && let Some(path) = self
                .files
                .get(self.selected_file)
                .map(|file| file.path.clone())
        {
            mark_pr_comments(&mut self.diff_rows, &path, &pr.head_sha, pr);
        }
        let binary = original_note
            .as_deref()
            .is_some_and(|note| note.starts_with("[binary file:"))
            || modified_note
                .as_deref()
                .is_some_and(|note| note.starts_with("[binary file:"));
        self.patch_lines = if binary {
            vec![PatchLine {
                text: "Binary file patch; line statistics unavailable.".to_owned(),
                source_row: None,
                commented: false,
                reviewed: false,
            }]
        } else {
            let path = self
                .files
                .get(self.selected_file)
                .map(|file| file.path.clone())
                .unwrap_or_default();
            build_patch_summary(&self.diff_rows, &path, &self.review)
        };
        if let Some(pr_file) = self.pr.as_ref().and_then(|pr| {
            self.files.get(self.selected_file).and_then(|selected| {
                pr.files
                    .iter()
                    .find(|file| sanitize_terminal_text(&file.filename) == selected.path)
            })
        }) {
            apply_pr_patch_summary(&mut self.patch_lines, pr_file, binary);
        }
        self.selected_patch = self
            .patch_lines
            .iter()
            .position(|line| line.source_row.is_some())
            .unwrap_or(0);
        self.patch_offset = 0;
        self.original_note = original_note;
        self.modified_note = modified_note;
        self.selected_code_row = self
            .diff_rows
            .iter()
            .position(|row| row.original_changed || row.modified_changed)
            .unwrap_or(0);
        self.update_code_scroll();
        if let Some(path) = self
            .files
            .get(self.selected_file)
            .map(|file| file.repo_path.clone())
        {
            self.start_highlighting(path);
        } else {
            self.cancel_highlighting();
        }
        self.note_comparison_ready();
        Ok(())
    }

    fn file_versions(&self, repo: &Repository) -> Result<Option<FileVersions>> {
        let Some(file) = self.files.get(self.selected_file) else {
            return Ok(None);
        };
        let path = &file.repo_path;

        let versions = match &self.selected_entry().kind {
            EntryKind::Commit { id, .. } => {
                if let Some(pr) = &self.pr {
                    let original_path = file
                        .old_repo_path
                        .as_deref()
                        .unwrap_or(path)
                        .to_string_lossy();
                    let modified_path = path.to_string_lossy();
                    FileVersions {
                        original: fetch_pr_file(pr, &pr.base_sha, &original_path)?,
                        modified: fetch_pr_file(pr, &pr.head_sha, &modified_path)?,
                    }
                } else {
                    let oid = Oid::from_str(id)?;
                    let commit = repo.find_commit(oid)?;
                    let tree = commit.tree()?;
                    let parent_tree = if commit.parent_count() > 0 {
                        Some(commit.parent(0)?.tree()?)
                    } else {
                        None
                    };
                    FileVersions {
                        original: tree_file_contents(
                            repo,
                            parent_tree.as_ref(),
                            file.old_repo_path.as_deref().unwrap_or(path),
                        )?,
                        modified: tree_file_contents(repo, Some(&tree), path)?,
                    }
                }
            }
            EntryKind::Staged(_) => {
                let head_tree = repo.head().ok().and_then(|head| head.peel_to_tree().ok());
                FileVersions {
                    original: tree_file_contents(repo, head_tree.as_ref(), path)?,
                    modified: index_file_contents(repo, path)?,
                }
            }
            EntryKind::Unstaged(_) => FileVersions {
                original: index_file_contents(repo, path)?,
                modified: worktree_file_contents(repo, path)?,
            },
        };
        Ok(Some(versions))
    }

    fn move_selection(&mut self, offset: isize, repo: &Repository) -> Result<()> {
        let next = (self.selected as isize)
            .saturating_add(offset)
            .clamp(0, self.entries.len().saturating_sub(1) as isize) as usize;
        if next != self.selected {
            self.selected = next;
            self.refresh_files(repo)?;
        }
        Ok(())
    }

    fn move_file_selection(&mut self, offset: isize, repo: &Repository) -> Result<()> {
        if self.files.is_empty() {
            self.selected_file = 0;
            return Ok(());
        }
        let next = (self.selected_file as isize)
            .saturating_add(offset)
            .clamp(0, self.files.len().saturating_sub(1) as isize) as usize;
        if next != self.selected_file {
            self.selected_file = next;
            self.diff_vertical = 0;
            self.diff_horizontal = 0;
            self.refresh_comparison(repo)?;
        }
        Ok(())
    }

    fn move_patch_selection(&mut self, offset: isize) {
        let selectable: Vec<usize> = self
            .patch_lines
            .iter()
            .enumerate()
            .filter_map(|(index, line)| line.source_row.map(|_| index))
            .collect();
        if selectable.is_empty() {
            return;
        }
        let current = selectable
            .iter()
            .position(|&index| index == self.selected_patch)
            .unwrap_or(0);
        let next = (current as isize)
            .saturating_add(offset)
            .clamp(0, selectable.len().saturating_sub(1) as isize) as usize;
        self.selected_patch = selectable[next];
        if let Some(source_row) = self.patch_lines[self.selected_patch].source_row {
            self.select_code_row(source_row, true);
        }
    }

    fn select_code_row(&mut self, row: usize, reset_horizontal: bool) {
        if self.diff_rows.is_empty() {
            self.selected_code_row = 0;
            self.diff_vertical = 0;
            return;
        }
        self.selected_code_row = row.min(self.diff_rows.len() - 1);
        if reset_horizontal {
            self.diff_horizontal = 0;
        }
        self.update_code_scroll();
    }

    fn move_code_selection(&mut self, offset: isize) {
        if self.diff_rows.is_empty() {
            return;
        }
        let next = (self.selected_code_row as isize)
            .saturating_add(offset)
            .clamp(0, self.diff_rows.len().saturating_sub(1) as isize) as usize;
        self.select_code_row(next, false);
    }

    fn select_code_row_from_mouse(&mut self, row: usize, row_in_view: usize) {
        if self.diff_rows.is_empty() {
            return;
        }
        self.selected_code_row = row.min(self.diff_rows.len() - 1);
        let near_top = row_in_view < 2;
        let near_bottom = self.code_viewport_height.saturating_sub(row_in_view) < 3;
        if near_top || near_bottom {
            self.update_code_scroll();
        }
    }

    fn update_code_scroll(&mut self) {
        self.ensure_code_layout();
        let Some(layout) = self.code_layout.as_ref() else {
            return;
        };
        let max_scroll = layout
            .total_lines
            .saturating_sub(self.code_viewport_height.max(1));
        // Keep roughly two rendered lines of context above the
        // selection; in no-break mode this is the row-based formula.
        let first_line = layout
            .row_starts
            .get(self.selected_code_row)
            .copied()
            .unwrap_or(0);
        let desired_scroll = first_line.saturating_sub(2).min(max_scroll);
        self.diff_vertical = desired_scroll.min(u16::MAX as usize) as u16;
    }

    /// Compute the rendered-line layout of the current rows if stale.
    fn ensure_code_layout(&mut self) {
        if self.code_layout.is_none() {
            self.code_layout = Some(wrap::layout_rows(
                &self.diff_rows,
                self.code_wrap_width,
                self.wrap_mode,
            ));
        }
    }

    /// Logical row occupying a rendered line index of the code panes.
    fn code_row_for_line(&mut self, line: usize) -> usize {
        self.ensure_code_layout();
        self.code_layout
            .as_ref()
            .map_or(0, |layout| layout.row_at(line))
    }

    fn cancel_highlighting(&mut self) {
        if let Some(cancel) = self.highlight_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.highlight_rx = None;
        self.highlight_generation = self.highlight_generation.wrapping_add(1);
    }

    fn start_highlighting(&mut self, path: PathBuf) {
        self.cancel_highlighting();
        let original: Vec<String> = self
            .diff_rows
            .iter()
            .filter(|row| row.original_number.is_some())
            .map(|row| row.original_text.clone())
            .collect();
        let modified: Vec<String> = self
            .diff_rows
            .iter()
            .filter(|row| row.modified_number.is_some())
            .map(|row| row.modified_text.clone())
            .collect();
        if original.is_empty() && modified.is_empty() {
            return;
        }

        let generation = self.highlight_generation;
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let (sender, receiver) = mpsc::channel();
        self.highlight_cancel = Some(cancel);
        self.highlight_rx = Some(receiver);
        thread::spawn(move || {
            let Some(original_tokens) = highlight_source_lines(&path, &original, &worker_cancel)
            else {
                return;
            };
            let Some(modified_tokens) = highlight_source_lines(&path, &modified, &worker_cancel)
            else {
                return;
            };
            let _ = sender.send(HighlightResult {
                generation,
                original_tokens,
                modified_tokens,
            });
        });
    }

    fn poll_highlighting(&mut self) {
        let Some(receiver) = self.highlight_rx.take() else {
            return;
        };
        match receiver.try_recv() {
            Ok(result) => {
                if result.generation == self.highlight_generation {
                    let mut original_tokens = result.original_tokens.into_iter();
                    let mut modified_tokens = result.modified_tokens.into_iter();
                    for row in &mut self.diff_rows {
                        if row.original_number.is_some() {
                            row.original_tokens = original_tokens.next().unwrap_or_default();
                        }
                        if row.modified_number.is_some() {
                            row.modified_tokens = modified_tokens.next().unwrap_or_default();
                        }
                    }
                    // Tokens can split lines differently than the plain
                    // text fallback; the layout must follow the tokens.
                    self.code_layout = None;
                }
                self.highlight_cancel = None;
            }
            Err(TryRecvError::Empty) => self.highlight_rx = Some(receiver),
            Err(TryRecvError::Disconnected) => self.highlight_cancel = None,
        }
    }

    /// Poll the working tree for external changes and refresh the
    /// panes when they affect what is displayed. Called from the TUI
    /// event loop: cheap (a status fingerprint plus a content
    /// comparison for one file), spaced by [`WORKTREE_POLL_INTERVAL`],
    /// and inert in PR mode (remote data), with a file list built from
    /// a `--patch` diff (not the working tree), while a review runs
    /// (the worker owns the tree), or while a modal/selector/prompt is
    /// open (an unexpected redraw under a dialog is jarring, and the
    /// next poll after it closes catches up).
    pub(crate) fn poll_worktree(&mut self, repo: &Repository) {
        if self.pr.is_some()
            || self.patch.is_some()
            || self.review.is_running()
            || self.modal.is_some()
            || self.selector.is_some()
            || self.profile_selector.is_some()
            || self.prompt_input.is_some()
        {
            return;
        }
        let now = Instant::now();
        if now.duration_since(self.worktree_last_poll) < WORKTREE_POLL_INTERVAL {
            return;
        }
        self.worktree_last_poll = now;
        if let Err(err) = self.check_worktree(repo) {
            // The status read failed (e.g. a concurrent git operation
            // holds the index lock): skip this poll, retry on the next.
            let _ = err;
        }
    }

    /// Refresh the panes when the working tree changed under them:
    /// always when the selected file's contents moved (the code panes
    /// display them), and when the change lists moved too (staged/
    /// unstaged status lists and the file pane). Selections are kept
    /// on the same path when it still exists, resetting only when the
    /// selected file disappeared.
    fn check_worktree(&mut self, repo: &Repository) -> Result<()> {
        let (unstaged, staged) = load_worktree_changes(repo)?;
        let statuses_moved = match &self.selected_entry().kind {
            EntryKind::Unstaged(current) => *current != unstaged,
            EntryKind::Staged(current) => *current != staged,
            EntryKind::Commit { .. } => false,
        };
        let Some(displayed) = self.displayed_versions.clone() else {
            return Ok(());
        };
        let contents_moved = self
            .file_versions(repo)?
            .is_some_and(|versions| !versions.same_content(&displayed));
        if !statuses_moved && !contents_moved {
            return Ok(());
        }

        // Keep the selected file and entry on the same path: external
        // edits must not yank the user's view to an unrelated file.
        let selected_path = self
            .files
            .get(self.selected_file)
            .map(|file| file.path.clone());
        let selected_label = self
            .entries
            .get(self.selected)
            .map(|entry| entry.label.clone());
        self.rebuild_entries(repo)?;
        if let Some(label) = selected_label
            && let Some(index) = self.entries.iter().position(|entry| entry.label == label)
        {
            self.selected = index;
        }
        self.refresh_files(repo)?;
        if let Some(path) = selected_path
            && let Some(index) = self.files.iter().position(|file| file.path == path)
        {
            self.selected_file = index;
            self.diff_vertical = 0;
            self.diff_horizontal = 0;
            self.refresh_comparison(repo)?;
        }
        Ok(())
    }

    fn handle_key(&mut self, code: KeyCode, repo: &Repository) -> Result<bool> {
        if let Some(prompt) = self.prompt_input.as_mut() {
            match code {
                KeyCode::Esc => self.prompt_input = None,
                KeyCode::Enter => {
                    let prompt = self.prompt_input.take().expect("prompt input open");
                    self.review.extra_prompt = prompt.text.trim().to_owned();
                    self.start_review(repo);
                }
                KeyCode::Backspace => prompt.backspace(),
                KeyCode::Delete => prompt.delete(),
                KeyCode::Left => prompt.move_cursor(-1),
                KeyCode::Right => prompt.move_cursor(1),
                KeyCode::Home => prompt.move_cursor_home_end(true),
                KeyCode::End => prompt.move_cursor_home_end(false),
                KeyCode::Char(character) => prompt.insert(character),
                _ => {}
            }
            return Ok(false);
        }
        if self.profile_selector.is_some() {
            match code {
                KeyCode::Esc => self.profile_selector = None,
                KeyCode::Up => self.move_profile_selection(-1),
                KeyCode::Down => self.move_profile_selection(1),
                KeyCode::PageUp => self.move_profile_selection(-10),
                KeyCode::PageDown => self.move_profile_selection(10),
                KeyCode::Home => self.move_profile_selection(isize::MIN),
                KeyCode::End => self.move_profile_selection(isize::MAX),
                KeyCode::Enter => self.confirm_profile_selection(),
                _ => {}
            }
            return Ok(false);
        }
        if self.selector.is_some() {
            match code {
                KeyCode::Esc => self.selector = None,
                KeyCode::Up => self.move_selector(-1),
                KeyCode::Down => self.move_selector(1),
                KeyCode::PageUp => self.move_selector(-10),
                KeyCode::PageDown => self.move_selector(10),
                KeyCode::Home => self.move_selector(isize::MIN),
                KeyCode::End => self.move_selector(isize::MAX),
                KeyCode::Enter => self.select_pull_request(repo)?,
                _ => {}
            }
            return Ok(false);
        }
        self.last_commit_click = None;
        self.last_code_click = None;
        if self.modal.is_some() {
            if self.confirm_rerun_modal_open() {
                match code {
                    KeyCode::Left | KeyCode::BackTab => self.move_modal_button_selection(-1),
                    KeyCode::Right | KeyCode::Tab => self.move_modal_button_selection(1),
                    KeyCode::Enter => {
                        let action = self
                            .modal
                            .as_ref()
                            .and_then(|modal| {
                                modal
                                    .buttons
                                    .get(modal.button_selection)
                                    .map(|button| button.action)
                            })
                            .unwrap_or(crate::ModalAction::ConfirmRerun);
                        self.modal = None;
                        if action == ModalAction::ConfirmRerun {
                            self.begin_review_confirmed(repo);
                        }
                    }
                    KeyCode::Esc => self.modal = None,
                    _ => {}
                }
                return Ok(false);
            }
            if self.review_comparison_modal_open() {
                match code {
                    KeyCode::Esc => self.modal = None,
                    KeyCode::Char('r') => self.open_findings_modal(),
                    KeyCode::Up => {
                        if let Some(modal) = &mut self.modal {
                            modal.scroll = modal.scroll.saturating_sub(1);
                        }
                    }
                    KeyCode::Down => {
                        if let Some(modal) = &mut self.modal {
                            modal.scroll = modal.scroll.saturating_add(1);
                        }
                    }
                    KeyCode::PageUp => {
                        if let Some(modal) = &mut self.modal {
                            modal.scroll = modal.scroll.saturating_sub(10);
                        }
                    }
                    KeyCode::PageDown => {
                        if let Some(modal) = &mut self.modal {
                            modal.scroll = modal.scroll.saturating_add(10);
                        }
                    }
                    _ => {}
                }
                return Ok(false);
            }
            if self.failure_modal_open() {
                match code {
                    KeyCode::Esc => self.modal = None,
                    KeyCode::Char('s') => {
                        if let Err(err) = self.save_review_diagnostics(repo)
                            && let Some(modal) = &mut self.modal
                        {
                            modal
                                .message
                                .push_str(&format!("\n\nCould not save diagnostics: {err:#}"));
                        }
                    }
                    KeyCode::Up => {
                        if let Some(modal) = &mut self.modal {
                            modal.scroll = modal.scroll.saturating_sub(1);
                        }
                    }
                    KeyCode::Down => {
                        if let Some(modal) = &mut self.modal {
                            modal.scroll = modal.scroll.saturating_add(1);
                        }
                    }
                    KeyCode::PageUp => {
                        if let Some(modal) = &mut self.modal {
                            modal.scroll = modal.scroll.saturating_sub(10);
                        }
                    }
                    KeyCode::PageDown => {
                        if let Some(modal) = &mut self.modal {
                            modal.scroll = modal.scroll.saturating_add(10);
                        }
                    }
                    _ => {}
                }
                return Ok(false);
            }
            if self.review_modal_open() {
                if self.review.detail_open {
                    match code {
                        KeyCode::Esc => {
                            self.close_review_detail();
                        }
                        KeyCode::Up => self.move_review_selection(-1),
                        KeyCode::Down => self.move_review_selection(1),
                        KeyCode::Enter => self.jump_to_review_finding(repo)?,
                        KeyCode::Char('s') => {
                            if let Err(err) = self.save_review_report(repo) {
                                self.review.fail_public(err.to_string());
                            }
                        }
                        KeyCode::PageUp => {
                            if let Some(modal) = &mut self.modal {
                                modal.scroll = modal.scroll.saturating_sub(10);
                            }
                        }
                        KeyCode::PageDown => {
                            if let Some(modal) = &mut self.modal {
                                modal.scroll = modal.scroll.saturating_add(10);
                            }
                        }
                        _ => {}
                    }
                    return Ok(false);
                }
                match code {
                    KeyCode::Esc => self.modal = None,
                    KeyCode::Up => self.move_review_selection(-1),
                    KeyCode::Down => self.move_review_selection(1),
                    KeyCode::Enter => self.open_review_detail(),
                    KeyCode::Char('s') => {
                        if let Err(err) = self.save_review_report(repo) {
                            self.review.fail_public(err.to_string());
                        }
                    }
                    KeyCode::PageUp => self.move_review_selection(-10),
                    KeyCode::PageDown => self.move_review_selection(10),
                    _ => {}
                }
                return Ok(false);
            }
            match code {
                KeyCode::Esc => self.modal = None,
                // `h` toggles the shortcuts modal closed again.
                KeyCode::Char('h') if help_modal_open(self) => self.modal = None,
                KeyCode::Up if !modal_no_scroll(self) => {
                    if let Some(modal) = &mut self.modal {
                        modal.scroll = modal.scroll.saturating_sub(1);
                    }
                }
                KeyCode::Down if !modal_no_scroll(self) => {
                    if let Some(modal) = &mut self.modal {
                        modal.scroll = modal.scroll.saturating_add(1);
                    }
                }
                KeyCode::PageUp if !modal_no_scroll(self) => {
                    if let Some(modal) = &mut self.modal {
                        modal.scroll = modal.scroll.saturating_sub(10);
                    }
                }
                KeyCode::PageDown if !modal_no_scroll(self) => {
                    if let Some(modal) = &mut self.modal {
                        modal.scroll = modal.scroll.saturating_add(10);
                    }
                }
                _ => {}
            }
            return Ok(false);
        }

        match code {
            KeyCode::Char('P') => self.open_profile_selector(),
            // `R` re-fetches the open pull request so a review can be
            // re-run against the updated PR; the review prompt stays.
            KeyCode::Char('R') if self.pr.is_some() && !self.review.is_running() => {
                match self.refresh_pr(repo) {
                    Ok(refresh) => self.open_pr_refresh_modal(refresh),
                    Err(err) => {
                        self.modal = Some(Modal {
                            title: "Pull request refresh failed".to_owned(),
                            message: format!("{err:#}"),
                            scroll: 0,
                            close_button: true,
                            no_scroll: false,
                            labels: Vec::new(),
                            buttons: Vec::new(),
                            button_selection: 0,
                        })
                    }
                }
            }
            KeyCode::Char('w') => {
                // Cycle the code panes' soft line-break mode; breaking
                // makes horizontal scrolling meaningless.
                self.wrap_mode = self.wrap_mode.next();
                self.diff_horizontal = 0;
                self.code_layout = None;
                self.update_code_scroll();
            }
            KeyCode::Char('h') => self.open_help_modal(),
            KeyCode::Char('r') if self.has_review_failure_diagnostics() => {
                self.open_review_failure_modal();
            }
            KeyCode::Char('r') if self.review.has_results() => {
                self.open_findings_modal();
            }
            KeyCode::Char('q') | KeyCode::Esc => return Ok(true),
            KeyCode::Tab => {
                self.active_pane = match self.active_pane {
                    Pane::Commits => Pane::Files,
                    Pane::Files => Pane::Patch,
                    Pane::Patch => Pane::Code,
                    Pane::Code => Pane::Commits,
                };
            }
            KeyCode::BackTab => {
                self.active_pane = match self.active_pane {
                    Pane::Commits => Pane::Code,
                    Pane::Files => Pane::Commits,
                    Pane::Patch => Pane::Files,
                    Pane::Code => Pane::Patch,
                };
            }
            KeyCode::Enter if self.active_pane == Pane::Commits => {
                self.open_selected_modal();
            }
            KeyCode::Enter if self.active_pane == Pane::Code => {
                if !self.open_comment_modal_for_row(self.selected_code_row) {
                    self.open_review_marker_modal_for_row(self.selected_code_row);
                }
            }
            KeyCode::Enter if self.active_pane == Pane::Patch => {
                if self
                    .patch_lines
                    .get(self.selected_patch)
                    .is_some_and(|line| line.source_row.is_some())
                {
                    self.move_patch_selection(0);
                    self.active_pane = Pane::Code;
                }
            }
            KeyCode::Up => match self.active_pane {
                Pane::Commits => self.move_selection(-1, repo)?,
                Pane::Files => self.move_file_selection(-1, repo)?,
                Pane::Patch => self.move_patch_selection(-1),
                Pane::Code => self.move_code_selection(-1),
            },
            KeyCode::Down => match self.active_pane {
                Pane::Commits => self.move_selection(1, repo)?,
                Pane::Files => self.move_file_selection(1, repo)?,
                Pane::Patch => self.move_patch_selection(1),
                Pane::Code => self.move_code_selection(1),
            },
            KeyCode::Left if self.active_pane == Pane::Code && !self.wrap_mode.breaks() => {
                self.diff_horizontal = self.diff_horizontal.saturating_sub(1);
            }
            KeyCode::Right if self.active_pane == Pane::Code && !self.wrap_mode.breaks() => {
                self.diff_horizontal = self.diff_horizontal.saturating_add(1);
            }
            KeyCode::PageUp if self.active_pane == Pane::Patch => {
                self.move_patch_selection(-5);
            }
            KeyCode::PageDown if self.active_pane == Pane::Patch => {
                self.move_patch_selection(5);
            }
            KeyCode::PageUp if self.active_pane == Pane::Code => {
                self.move_code_selection(-10);
            }
            KeyCode::PageDown if self.active_pane == Pane::Code => {
                self.move_code_selection(10);
            }
            KeyCode::Home if self.active_pane == Pane::Commits => {
                self.move_selection(isize::MIN, repo)?;
            }
            KeyCode::End if self.active_pane == Pane::Commits => {
                self.move_selection(isize::MAX, repo)?;
            }
            KeyCode::Home if self.active_pane == Pane::Files => {
                self.move_file_selection(isize::MIN, repo)?;
            }
            KeyCode::End if self.active_pane == Pane::Files => {
                self.move_file_selection(isize::MAX, repo)?;
            }
            KeyCode::Home if self.active_pane == Pane::Patch => {
                self.move_patch_selection(isize::MIN);
            }
            KeyCode::End if self.active_pane == Pane::Patch => {
                self.move_patch_selection(isize::MAX);
            }
            _ => {}
        }
        Ok(false)
    }

    fn handle_mouse(
        &mut self,
        mouse: MouseEvent,
        areas: &UiAreas,
        repo: &Repository,
    ) -> Result<()> {
        let x = mouse.column;
        let y = mouse.row;

        // Clicking the PR header's URL line opens the pull request in the
        // system browser.
        if mouse.kind == MouseEventKind::Down(MouseButton::Left)
            && let Some(rect) = self.pr_header_rect
            && y == rect.y + 2
            && x >= rect.x
            && x < rect.x + rect.width
            && let Some(pr) = &self.pr
        {
            open_in_browser(&pr.url);
            return Ok(());
        }

        let button_action =
            if self.modal.is_some() && mouse.kind == MouseEventKind::Down(MouseButton::Left) {
                self.modal_button_at(areas.content, x, y)
            } else {
                None
            };
        if let Some(modal) = &mut self.modal {
            if matches!(
                mouse.kind,
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
            ) && !modal.no_scroll
                && point_in(modal_rect(areas.content), x, y)
            {
                modal.scroll = match mouse.kind {
                    MouseEventKind::ScrollUp => modal.scroll.saturating_sub(1),
                    MouseEventKind::ScrollDown => modal.scroll.saturating_add(1),
                    _ => modal.scroll,
                };
            } else if button_action.is_some() {
                self.modal = None;
                if let Some(ModalAction::ConfirmRerun) = button_action {
                    self.begin_review_confirmed(repo);
                }
            } else if mouse.kind == MouseEventKind::Down(MouseButton::Left)
                && modal
                    .close_button
                    .then(|| modal_close_rect(areas.content))
                    .flatten()
                    .is_some_and(|button| point_in(button, x, y))
            {
                self.modal = None;
            }
            return Ok(());
        }

        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left)
                if point_in(areas.commits, x, y) => {}
            MouseEventKind::Moved => {}
            _ => self.last_commit_click = None,
        }
        let point_in_code = point_in(areas.original, x, y) || point_in(areas.modified, x, y);
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left)
                if point_in_code => {}
            MouseEventKind::Moved => {}
            _ => self.last_code_click = None,
        }

        match mouse.kind {
            MouseEventKind::ScrollUp if point_in(areas.commits, x, y) => {
                self.active_pane = Pane::Commits;
                self.move_selection(-1, repo)?;
            }
            MouseEventKind::ScrollDown if point_in(areas.commits, x, y) => {
                self.active_pane = Pane::Commits;
                self.move_selection(1, repo)?;
            }
            MouseEventKind::ScrollUp if point_in(areas.files, x, y) => {
                self.active_pane = Pane::Files;
                self.move_file_selection(-1, repo)?;
            }
            MouseEventKind::ScrollDown if point_in(areas.files, x, y) => {
                self.active_pane = Pane::Files;
                self.move_file_selection(1, repo)?;
            }
            MouseEventKind::ScrollUp if point_in(areas.patch, x, y) => {
                self.active_pane = Pane::Patch;
                self.move_patch_selection(-1);
            }
            MouseEventKind::ScrollDown if point_in(areas.patch, x, y) => {
                self.active_pane = Pane::Patch;
                self.move_patch_selection(1);
            }
            MouseEventKind::ScrollUp
                if point_in(areas.original, x, y) || point_in(areas.modified, x, y) =>
            {
                self.active_pane = Pane::Code;
                self.move_code_selection(-1);
            }
            MouseEventKind::ScrollDown
                if point_in(areas.original, x, y) || point_in(areas.modified, x, y) =>
            {
                self.active_pane = Pane::Code;
                self.move_code_selection(1);
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(index) =
                    list_item_at(areas.commits, x, y, self.history_offset, self.entries.len())
                {
                    let is_commit = matches!(&self.entries[index].kind, EntryKind::Commit { .. });
                    let now = Instant::now();
                    let double_click = is_commit
                        && self.last_commit_click.take().is_some_and(
                            |(previous, old_x, old_y, time)| {
                                previous == index
                                    && old_x == x
                                    && old_y == y
                                    && now.duration_since(time) <= Duration::from_millis(500)
                            },
                        );
                    if !is_commit || !double_click {
                        self.last_commit_click = is_commit.then_some((index, x, y, now));
                    }
                    self.active_pane = Pane::Commits;
                    self.move_selection(index as isize - self.selected as isize, repo)?;
                    if double_click {
                        self.open_selected_modal();
                    }
                } else if let Some(index) =
                    list_item_at(areas.files, x, y, self.files_offset, self.files.len())
                {
                    self.active_pane = Pane::Files;
                    if index != self.selected_file {
                        self.selected_file = index;
                        self.diff_vertical = 0;
                        self.diff_horizontal = 0;
                        self.refresh_comparison(repo)?;
                    }
                } else if let Some(index) =
                    list_item_at(areas.patch, x, y, self.patch_offset, self.patch_lines.len())
                {
                    self.active_pane = Pane::Patch;
                    if self.patch_lines[index].source_row.is_some() {
                        self.selected_patch = index;
                        self.move_patch_selection(0);
                    }
                } else if point_in(areas.original, x, y) || point_in(areas.modified, x, y) {
                    self.active_pane = Pane::Code;
                    let area = if point_in(areas.original, x, y) {
                        areas.original
                    } else {
                        areas.modified
                    };
                    if y > area.y && y < area.y.saturating_add(area.height).saturating_sub(1) {
                        let row_in_view = usize::from(y - area.y - 1);
                        // Wrapped rows occupy several rendered lines;
                        // map the clicked line back to its row.
                        let rendered_line = usize::from(self.diff_vertical) + row_in_view;
                        let row = self.code_row_for_line(rendered_line);
                        let now = Instant::now();
                        let previous_click = self.last_code_click.take();
                        let has_marker = |row: &Self, index: usize| {
                            row.diff_rows.get(index).is_some_and(|row| {
                                row.original_has_comment || row.modified_has_comment
                            }) || row.review_entries_at_row(index)
                        };
                        let double_click =
                            previous_click.filter(|(previous_row, old_x, old_y, time)| {
                                *old_x == x
                                    && *old_y == y
                                    && now.duration_since(*time) <= Duration::from_millis(500)
                                    && has_marker(self, *previous_row)
                            });
                        if let Some((previous_row, _, _, _)) = double_click {
                            self.select_code_row(previous_row, false);
                            if !self.open_comment_modal_for_row(previous_row) {
                                self.open_review_marker_modal_for_row(previous_row);
                            }
                        } else {
                            self.select_code_row_from_mouse(row, row_in_view);
                            let has_comment = has_marker(self, row);
                            self.last_code_click = has_comment.then_some((row, x, y, now));
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
}

impl Drop for App {
    fn drop(&mut self) {
        if let Some(cancel) = self.highlight_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
    }
}

fn point_in(area: Rect, x: u16, y: u16) -> bool {
    x >= area.x
        && x < area.x.saturating_add(area.width)
        && y >= area.y
        && y < area.y.saturating_add(area.height)
}

fn list_item_at(area: Rect, x: u16, y: u16, offset: usize, item_count: usize) -> Option<usize> {
    if area.width < 3 || area.height < 3 || x <= area.x || y <= area.y {
        return None;
    }
    let right = area.x.saturating_add(area.width).saturating_sub(1);
    let bottom = area.y.saturating_add(area.height).saturating_sub(1);
    if x >= right || y >= bottom {
        return None;
    }
    let index = offset + usize::from(y - area.y - 1);
    (index < item_count).then_some(index)
}

fn load_worktree_changes(repo: &Repository) -> Result<(Vec<Change>, Vec<Change>)> {
    let mut options = StatusOptions::new();
    options
        .include_untracked(true)
        .recurse_untracked_dirs(true)
        .include_ignored(false);
    let statuses = repo
        .statuses(Some(&mut options))
        .context("could not read working-tree status")?;

    let mut unstaged = Vec::new();
    let mut staged = Vec::new();
    for entry in statuses.iter() {
        let status = entry.status();
        let raw_path = entry.path().unwrap_or("<non-UTF-8 path>");
        let path = sanitize_terminal_text(raw_path);
        let repo_path = PathBuf::from(raw_path);
        let conflicted = status.contains(Status::CONFLICTED);

        if conflicted || has_index_change(status) {
            staged.push(Change {
                code: change_code(status, ChangeGroup::Staged),
                path: path.clone(),
                repo_path: repo_path.clone(),
                old_repo_path: None,
            });
        }
        if conflicted || has_worktree_change(status) {
            unstaged.push(Change {
                code: change_code(status, ChangeGroup::Unstaged),
                path,
                repo_path,
                old_repo_path: None,
            });
        }
    }

    unstaged.sort_by(|left, right| left.path.cmp(&right.path));
    staged.sort_by(|left, right| left.path.cmp(&right.path));
    Ok((unstaged, staged))
}

fn load_commit_files(
    repo: &Repository,
    id: &str,
    pr_base_sha: Option<&str>,
) -> Result<Vec<Change>> {
    let oid = Oid::from_str(id).with_context(|| format!("invalid commit id: {id}"))?;
    let commit = repo
        .find_commit(oid)
        .with_context(|| format!("could not read commit {id}"))?;
    let tree = commit.tree()?;
    let parent_tree = if let Some(base_sha) = pr_base_sha {
        let base_oid = Oid::from_str(base_sha)?;
        Some(
            repo.find_commit(base_oid)
                .with_context(|| {
                    format!("PR base commit {base_sha} is missing from the local repository")
                })?
                .tree()?,
        )
    } else if commit.parent_count() > 0 {
        Some(commit.parent(0)?.tree()?)
    } else {
        None
    };
    let mut diff = repo.diff_tree_to_tree(parent_tree.as_ref(), Some(&tree), None)?;
    diff.find_similar(None)?;

    let mut changes = Vec::with_capacity(diff.deltas().len());
    for delta in diff.deltas() {
        let old_repo_path = delta.old_file().path().map(Path::to_path_buf);
        let repo_path = match delta.status() {
            Delta::Deleted => delta.old_file().path(),
            _ => delta.new_file().path().or_else(|| delta.old_file().path()),
        }
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("<unknown path>"));
        let path = sanitize_terminal_text(&repo_path.to_string_lossy());
        let code = match delta.status() {
            Delta::Added | Delta::Untracked => 'A',
            Delta::Deleted => 'D',
            Delta::Modified => 'M',
            Delta::Renamed => 'R',
            Delta::Copied => 'C',
            Delta::Typechange => 'T',
            Delta::Conflicted => 'U',
            Delta::Unreadable => '!',
            Delta::Unmodified | Delta::Ignored => continue,
        };
        changes.push(Change {
            code,
            path,
            repo_path,
            old_repo_path,
        });
    }
    changes.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(changes)
}

fn pr_file_change(file: &PrFile) -> Change {
    let code = match file.status.as_str() {
        "added" => 'A',
        "removed" => 'D',
        "renamed" => 'R',
        "copied" => 'C',
        _ => 'M',
    };
    Change {
        code,
        path: sanitize_terminal_text(&file.filename),
        repo_path: PathBuf::from(&file.filename),
        old_repo_path: file.previous_filename.as_ref().map(PathBuf::from),
    }
}

fn fetch_pr_file(pr: &PrData, revision: &str, path: &str) -> Result<Option<Vec<u8>>> {
    let provider = &pr.provider;
    for segment in path.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            bail!("invalid path in pull request data");
        }
    }
    // Raw file URLs per provider:
    //   github.com:      https://raw.githubusercontent.com/{o}/{r}/{rev}/{path}
    //   Enterprise:      {url}/{o}/{r}/raw/{rev}/{path}
    //   forgejo:         {url}/{o}/{r}/raw/commit/{rev}/{path}
    let is_github_com =
        provider.kind == provider::ProviderKind::Github && provider.url == "https://github.com";
    let mut url = if is_github_com {
        reqwest::Url::parse("https://raw.githubusercontent.com/")?
    } else {
        reqwest::Url::parse(&format!("{}/", provider.url))?
    };
    {
        let mut segments = url
            .path_segments_mut()
            .map_err(|_| anyhow::anyhow!("could not build the pull request file URL"))?;
        segments.push(&pr.owner).push(&pr.repository);
        match provider.kind {
            provider::ProviderKind::Github => {
                if !is_github_com {
                    segments.push("raw");
                }
            }
            provider::ProviderKind::Forgejo => {
                segments.push("raw").push("commit");
            }
        }
        segments.push(revision);
        for segment in path.split('/') {
            segments.push(segment);
        }
    }
    let response = pr.client.get(url).send().with_context(|| {
        format!(
            "could not download pull request file contents from {}",
            provider.name
        )
    })?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let response = response.error_for_status().with_context(|| {
        format!(
            "{} could not provide pull request file contents",
            provider.name
        )
    })?;
    Ok(Some(response.bytes()?.to_vec()))
}

fn mark_pr_comments(rows: &mut [AlignedRow], path: &str, commit_id: &str, pr: &PrData) {
    if commit_id != pr.head_sha {
        return;
    }
    let Some(comments) = pr.comments.get(path) else {
        return;
    };
    for comment in comments {
        for row in rows.iter_mut() {
            match comment.side {
                CommentSide::Left if row.original_number == Some(comment.line as usize) => {
                    row.original_has_comment = true;
                }
                CommentSide::Right if row.modified_number == Some(comment.line as usize) => {
                    row.modified_has_comment = true;
                }
                _ => {}
            }
        }
    }
}

fn pr_file_has_comment(app: &App, file: &Change) -> bool {
    if !matches!(&app.selected_entry().kind, EntryKind::Commit { .. }) {
        return false;
    }
    app.pr
        .as_ref()
        .and_then(|pr| pr.review_comments.get(&file.path))
        .is_some_and(|comments| !comments.is_empty())
}

fn review_thread_for_row(comments: &[PrReviewComment], row: &AlignedRow) -> Option<(u32, String)> {
    let mut roots = HashMap::<u64, u32>::new();
    for comment in comments {
        let Some(line) = comment.line else {
            continue;
        };
        let attached = match comment.side {
            CommentSide::Left => row.original_number == Some(line as usize),
            CommentSide::Right => row.modified_number == Some(line as usize),
        };
        if attached {
            roots
                .entry(comment.in_reply_to_id.unwrap_or(comment.id))
                .or_insert(line);
        }
    }
    if roots.is_empty() {
        return None;
    }

    let mut root_ids: Vec<u64> = roots.keys().copied().collect();
    root_ids.sort_unstable();
    let line = *roots.values().min()?;
    let mut message = String::new();
    for root_id in root_ids {
        let mut thread: Vec<&PrReviewComment> = comments
            .iter()
            .filter(|comment| comment.id == root_id || comment.in_reply_to_id == Some(root_id))
            .collect();
        thread.sort_by(|left, right| left.created_at.cmp(&right.created_at));
        for comment in thread {
            if !message.is_empty() {
                message.push('\n');
            }
            let is_reply = comment.id != root_id;
            let comment_indent = if is_reply { "    " } else { "" };
            let body_indent = if is_reply { "        " } else { "    " };
            message.push_str(comment_indent);
            if is_reply {
                message.push_str("↳ ");
            }
            message.push_str(&format!("{} · {}\n", comment.author, comment.created_at));
            for body_line in comment.body.lines() {
                message.push_str(body_indent);
                message.push_str(body_line);
                message.push('\n');
            }
            message.push_str(comment_indent);
            message.push_str("------\n");
        }
    }
    Some((line, message))
}

fn parse_repo_spec(value: &str) -> Result<RepoSpec> {
    let (owner, repository) = value
        .split_once('/')
        .context("repository must use OWNER/REPO format")?;
    let valid_name = |name: &str| {
        !name.is_empty()
            && name
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || "-_".contains(character))
    };
    if !valid_name(owner) || !valid_name(repository) {
        bail!(
            "repository must use OWNER/REPO format: owner and repository may contain only letters, digits, '-' and '_'"
        );
    }
    Ok(RepoSpec {
        owner: owner.to_owned(),
        repository: repository.to_owned(),
    })
}

#[cfg(test)]
fn parse_pr_spec(
    provider: provider::ProviderSpec,
    owner: &RepoSpec,
    value: &str,
) -> Result<PrSpec> {
    let number = value
        .parse::<u64>()
        .context("PR number must be a positive integer")?;
    if number == 0 {
        bail!("PR number must be a positive integer");
    }
    Ok(PrSpec {
        provider,
        owner: owner.owner.clone(),
        repository: owner.repository.clone(),
        number,
    })
}

/// Provider API client: `taba` user agent, 20 s timeout, and the
/// provider-appropriate authorization header when a token is configured.
fn provider_client(
    provider: &provider::ProviderSpec,
    token: Option<&str>,
) -> Result<reqwest::blocking::Client> {
    let mut headers = reqwest::header::HeaderMap::new();
    if let Some(token) = token {
        // A malformed token must fail loudly, not silently deauthenticate
        // the request into rate-limited anonymous access.
        let value = reqwest::header::HeaderValue::from_str(&provider.auth_header(token))
            .with_context(|| {
                format!(
                    "could not build the {} Authorization header (invalid token)",
                    provider.name
                )
            })?;
        headers.insert(reqwest::header::AUTHORIZATION, value);
    }
    reqwest::blocking::Client::builder()
        .user_agent("taba")
        .default_headers(headers)
        .timeout(Duration::from_secs(20))
        .build()
        .with_context(|| format!("could not initialize the {} API client", provider.name))
}

/// Query parameter used for page sizes: GitHub `per_page`, Forgejo `limit`.
fn pagination_param(kind: &provider::ProviderKind) -> &'static str {
    match kind {
        provider::ProviderKind::Github => "per_page",
        provider::ProviderKind::Forgejo => "limit",
    }
}

/// Accept header for the provider's JSON API.
fn accept_header(kind: &provider::ProviderKind) -> &'static str {
    match kind {
        provider::ProviderKind::Github => "application/vnd.github+json",
        provider::ProviderKind::Forgejo => "application/json",
    }
}

/// Map a list of `(name, color)` label tuples into display-ready labels.
/// A `#` is prefixed to the color when absent (Forgejo reports colors
/// without one).
fn pr_labels(labels: impl IntoIterator<Item = (String, String)>) -> Vec<PrLabel> {
    labels
        .into_iter()
        .map(|(name, color)| {
            let name = sanitize_terminal_text(&name);
            let color = if color.starts_with('#') {
                color
            } else {
                format!("#{color}")
            };
            let background = parse_github_color(&color);
            PrLabel {
                name,
                background,
                foreground: label_foreground(background),
            }
        })
        .collect()
}

fn fetch_pull_requests_by_label(
    provider: &provider::ProviderSpec,
    repo: &RepoSpec,
    label: &str,
    token: Option<&str>,
) -> Result<Vec<PrSummary>> {
    match provider.kind {
        provider::ProviderKind::Github => {
            fetch_pull_requests_by_label_github(provider, repo, label, token)
        }
        provider::ProviderKind::Forgejo => {
            fetch_pull_requests_by_label_forgejo(provider, repo, label, token)
        }
    }
}

fn fetch_pull_requests_by_label_github(
    provider: &provider::ProviderSpec,
    repo: &RepoSpec,
    label: &str,
    token: Option<&str>,
) -> Result<Vec<PrSummary>> {
    let client = provider_client(provider, token)?;
    let mut results = Vec::new();
    let mut page = 1_u32;
    loop {
        let mut url = reqwest::Url::parse(&format!(
            "{}/repos/{}/{}/issues",
            provider.api_base, repo.owner, repo.repository
        ))?;
        url.query_pairs_mut()
            .append_pair("state", "open")
            .append_pair("labels", label)
            .append_pair("per_page", "100")
            .append_pair("page", &page.to_string());
        let issues: Vec<GithubPullRequestSummary> = provider_json(provider, &client, url.as_str())?;
        let count = issues.len();
        for issue in issues {
            if issue.pull_request.is_none()
                || !issue
                    .labels
                    .iter()
                    .any(|item| item.name.eq_ignore_ascii_case(label))
            {
                continue;
            }
            let labels = pr_labels(issue.labels.into_iter().map(|item| (item.name, item.color)));
            results.push(PrSummary {
                number: issue.number,
                title: sanitize_terminal_text(&issue.title),
                state: sanitize_terminal_text(&issue.state),
                draft: issue.draft.unwrap_or(false),
                author: sanitize_terminal_text(
                    &issue
                        .user
                        .map_or_else(|| "Unknown".to_owned(), |user| user.login),
                ),
                updated_at: sanitize_terminal_text(&issue.updated_at),
                labels,
            });
        }
        if count < 100 {
            break;
        }
        page = page.saturating_add(1);
    }
    Ok(results)
}

fn fetch_pull_requests_by_label_forgejo(
    provider: &provider::ProviderSpec,
    repo: &RepoSpec,
    label: &str,
    token: Option<&str>,
) -> Result<Vec<PrSummary>> {
    let client = provider_client(provider, token)?;
    let mut results = Vec::new();
    let mut page = 1_u32;
    loop {
        let mut url = reqwest::Url::parse(&format!(
            "{}/repos/{}/{}/issues",
            provider.api_base, repo.owner, repo.repository
        ))?;
        url.query_pairs_mut()
            .append_pair("state", "open")
            // Forgejo lists pull requests through the issues endpoint
            // only when `type=pulls` is given.
            .append_pair("type", "pulls")
            .append_pair("labels", label)
            .append_pair("limit", "100")
            .append_pair("page", &page.to_string());
        let issues: Vec<FjIssueSummary> = provider_json(provider, &client, url.as_str())?;
        let count = issues.len();
        for issue in issues {
            if issue.pull_request.is_none()
                || !issue
                    .labels
                    .iter()
                    .any(|item| item.name.eq_ignore_ascii_case(label))
            {
                continue;
            }
            let labels = pr_labels(issue.labels.into_iter().map(|item| (item.name, item.color)));
            results.push(PrSummary {
                number: issue.number,
                title: sanitize_terminal_text(&issue.title),
                state: sanitize_terminal_text(&issue.state),
                draft: issue
                    .pull_request
                    .and_then(|meta| meta.draft)
                    .unwrap_or(false),
                author: sanitize_terminal_text(
                    &issue
                        .user
                        .map_or_else(|| "Unknown".to_owned(), |user| user.login),
                ),
                updated_at: sanitize_terminal_text(&issue.updated_at),
                labels,
            });
        }
        if count < 100 {
            break;
        }
        page = page.saturating_add(1);
    }
    Ok(results)
}

fn fetch_pr_data(spec: &PrSpec, token: Option<&str>) -> Result<PrData> {
    match spec.provider.kind {
        provider::ProviderKind::Github => fetch_pr_data_github(spec, token),
        provider::ProviderKind::Forgejo => fetch_pr_data_forgejo(spec, token),
    }
}

fn fetch_pr_data_github(spec: &PrSpec, token: Option<&str>) -> Result<PrData> {
    let provider = &spec.provider;
    let client = provider_client(provider, token)?;
    let base_url = format!(
        "{}/repos/{}/{}/pulls/{}",
        provider.api_base, spec.owner, spec.repository, spec.number
    );
    let pull: GithubPullRequest =
        provider_json(provider, &client, &base_url).with_context(|| {
            format!(
                "could not download pull request data for {}/{}:{} (provider '{}')",
                spec.owner, spec.repository, spec.number, provider.name
            )
        })?;
    let mut github_commits: Vec<GithubPullRequestCommit> =
        provider_json_pages(provider, &client, &format!("{base_url}/commits"))
            .context("could not download pull request commits")?;
    github_commits.reverse();
    let commits = github_commits
        .into_iter()
        .map(|commit| PrCommit {
            sha: commit.sha,
            message: sanitize_terminal_text(&commit.commit.message),
        })
        .collect();
    let github_files: Vec<GithubPullRequestFile> =
        provider_json_pages(provider, &client, &format!("{base_url}/files"))
            .context("could not download pull request files and patches")?;
    let files = github_files
        .into_iter()
        .map(|file| PrFile {
            filename: file.filename,
            previous_filename: file.previous_filename,
            status: file.status,
            additions: file.additions,
            deletions: file.deletions,
            patch: file.patch,
        })
        .collect();

    let labels = pr_labels(
        pull.labels
            .into_iter()
            .map(|label| (label.name, label.color)),
    );

    // The PR's web URL, reused for the comment permalinks and the
    // snapshot's `url`.
    let provider_kind = provider.kind.clone();
    let pr_url = pull.html_url.clone().unwrap_or_else(|| {
        format!(
            "{}/{}/{}/pull/{}",
            provider.url, spec.owner, spec.repository, spec.number
        )
    });
    let mut comments = HashMap::<String, Vec<PrCommentAnchor>>::new();
    let mut review_comments = HashMap::<String, Vec<PrReviewComment>>::new();
    let mut review_comment_counts = HashMap::<String, usize>::new();
    let mut page = 1_u32;
    loop {
        let url = format!("{base_url}/comments?per_page=100&page={page}");
        let page_comments: Vec<GithubReviewComment> = provider_json(provider, &client, &url)
            .with_context(|| {
                format!(
                    "could not download review comments for {}/{}:{} (provider '{}')",
                    spec.owner, spec.repository, spec.number, provider.name
                )
            })?;
        let page_len = page_comments.len();
        for comment in page_comments {
            if let Some(commit_id) = comment
                .commit_id
                .as_ref()
                .or(comment.original_commit_id.as_ref())
            {
                *review_comment_counts.entry(commit_id.clone()).or_default() += 1;
            }
            let path = sanitize_terminal_text(&comment.path);
            let side = parse_comment_side(comment.side.as_deref(), CommentSide::Right);
            if let Some(line) = comment.line {
                comments
                    .entry(path.clone())
                    .or_default()
                    .push(PrCommentAnchor { line, side });
            }
            review_comments
                .entry(path)
                .or_default()
                .push(PrReviewComment {
                    id: comment.id,
                    in_reply_to_id: comment.in_reply_to_id,
                    line: comment.line,
                    side,
                    body: sanitize_terminal_text(&comment.body),
                    author: sanitize_terminal_text(
                        &comment
                            .user
                            .map_or_else(|| "Unknown reviewer".to_owned(), |user| user.login),
                    ),
                    created_at: sanitize_terminal_text(&comment.created_at),
                    url: sanitize_terminal_text(&comment.html_url.unwrap_or_else(|| {
                        provider::comment_fallback_url(&pr_url, comment.id, provider_kind.clone())
                    })),
                });
        }
        if page_len < 100 {
            break;
        }
        page = page.saturating_add(1);
    }

    Ok(PrData {
        owner: spec.owner.clone(),
        repository: spec.repository.clone(),
        provider: spec.provider.clone(),
        number: spec.number,
        head_sha: pull.head.sha,
        base_sha: pull.base.sha,
        base_branch: pull.base.r#ref.clone(),
        title: sanitize_terminal_text(&pull.title),
        description: sanitize_terminal_text(&pull.body.unwrap_or_default()),
        author: sanitize_terminal_text(
            &pull
                .user
                .map_or_else(|| "unknown".to_owned(), |user| user.login),
        ),
        created_at: pull
            .created_at
            .as_deref()
            .and_then(|date| date.get(..10))
            .unwrap_or("unknown")
            .to_owned(),
        url: pr_url,
        commits,
        files,
        labels,
        comments,
        review_comments,
        review_comment_counts,
        client,
        provider_token: token.map(str::to_owned),
    })
}

fn fetch_pr_data_forgejo(spec: &PrSpec, token: Option<&str>) -> Result<PrData> {
    let provider = &spec.provider;
    let client = provider_client(provider, token)?;
    let base_url = format!(
        "{}/repos/{}/{}/pulls/{}",
        provider.api_base, spec.owner, spec.repository, spec.number
    );
    let pull: FjPull = provider_json(provider, &client, &base_url).with_context(|| {
        format!(
            "could not download pull request data for {}/{}:{} (provider '{}')",
            spec.owner, spec.repository, spec.number, provider.name
        )
    })?;
    let mut fj_commits: Vec<FjCommit> =
        provider_json_pages(provider, &client, &format!("{base_url}/commits"))
            .context("could not download pull request commits")?;
    // Forgejo lists commits newest-first, like GitHub: reverse to
    // oldest-first.
    fj_commits.reverse();
    let commits = fj_commits
        .into_iter()
        .map(|commit| PrCommit {
            sha: commit.sha,
            message: sanitize_terminal_text(&commit.commit.message),
        })
        .collect();
    let fj_files: Vec<FjFile> =
        provider_json_pages(provider, &client, &format!("{base_url}/files"))
            .context("could not download pull request files")?;
    // Forgejo's `/files` payload carries no patch text; fetch the
    // pull-request diff once and split it per file. On failure the
    // whole fetch fails: no half-loaded state.
    let diff_url = format!(
        "{}/{}/{}/pulls/{}.diff",
        provider.url, spec.owner, spec.repository, spec.number
    );
    let diff_text = fetch_text(&client, &diff_url).with_context(|| {
        format!(
            "could not download the pull request diff from {}",
            provider.url
        )
    })?;
    let patches: std::collections::HashMap<String, Option<String>> =
        crate::provider::split_diff_patches(&diff_text)
            .into_iter()
            .collect();
    let files = forgejo_files(fj_files, &patches);

    let parts = ForgejoPullParts {
        head_sha: pull.head.sha,
        base_sha: pull.base.sha,
        base_branch: pull.base.ref_,
        title: pull.title,
        body: pull.body,
        user_login: pull.user.map(|user| user.login),
        created_at: pull.created_at,
        html_url: pull.html_url,
    };
    let labels = pr_labels(
        pull.labels
            .into_iter()
            .map(|label| (label.name, label.color)),
    );

    // The PR's web URL, reused for the comment permalinks and the
    // snapshot's `url`.
    let pr_url = parts.html_url.clone().unwrap_or_else(|| {
        format!(
            "{}/{}/{}/pulls/{}",
            provider.url, spec.owner, spec.repository, spec.number
        )
    });
    // Review comments: Forgejo has no flat pull-request comments
    // endpoint; comments live on individual reviews. List the reviews,
    // then fetch the comments of every review that carries any.
    let comment_maps = fetch_forgejo_review_comments(provider, &client, &base_url, spec, &pr_url)?;

    Ok(forgejo_pr_data(
        ForgejoFetched {
            parts,
            commits,
            files,
            labels,
            comment_maps,
            pr_url,
        },
        client,
        spec,
        token,
    ))
}

/// Review-comment maps assembled during a PR fetch: anchors per
/// path, full threads per path, and per-commit comment counts.
struct CommentMaps {
    anchors: HashMap<String, Vec<PrCommentAnchor>>,
    review_comments: HashMap<String, Vec<PrReviewComment>>,
    review_comment_counts: HashMap<String, usize>,
}

fn fetch_forgejo_review_comments(
    provider: &provider::ProviderSpec,
    client: &reqwest::blocking::Client,
    base_url: &str,
    spec: &PrSpec,
    pr_url: &str,
) -> Result<CommentMaps> {
    let mut comments = HashMap::<String, Vec<PrCommentAnchor>>::new();
    let mut review_comments = HashMap::<String, Vec<PrReviewComment>>::new();
    let mut review_comment_counts = HashMap::<String, usize>::new();
    let reviews: Vec<FjReview> =
        provider_json_pages(provider, client, &format!("{base_url}/reviews"))
            .context("could not download pull request reviews")?;
    for review in reviews {
        if review.comments_count == 0 {
            continue;
        }
        let url = format!("{base_url}/reviews/{}/comments", review.id);
        let review_comment_list: Vec<FjReviewComment> = provider_json(provider, client, &url)
            .with_context(|| {
                format!(
                    "could not download comments for review {} of {}/{}:{} (provider '{}')",
                    review.id, spec.owner, spec.repository, spec.number, provider.name
                )
            })?;
        absorb_forgejo_review_comments(
            review_comment_list,
            &mut comment_sinks(
                &mut comments,
                &mut review_comments,
                &mut review_comment_counts,
            ),
            pr_url,
            &provider.kind,
        );
    }
    Ok(CommentMaps {
        anchors: comments,
        review_comments,
        review_comment_counts,
    })
}

/// Everything the fetch layer assembled for one Forgejo PR.
struct ForgejoFetched {
    parts: ForgejoPullParts,
    commits: Vec<PrCommit>,
    files: Vec<PrFile>,
    labels: Vec<PrLabel>,
    comment_maps: CommentMaps,
    /// The pull request's web URL: the snapshot's `url` and the base
    /// for comment permalinks.
    pr_url: String,
}

/// Assemble the Forgejo [`PrData`]; the only provider-specific part
/// left here is the fallback URL (`/pulls/{n}` vs GitHub's `/pull/{n}`).
struct ForgejoPullParts {
    head_sha: String,
    base_sha: String,
    base_branch: Option<String>,
    title: String,
    body: Option<String>,
    user_login: Option<String>,
    created_at: Option<String>,
    html_url: Option<String>,
}

fn forgejo_pr_data(
    fetched: ForgejoFetched,
    client: reqwest::blocking::Client,
    spec: &PrSpec,
    token: Option<&str>,
) -> PrData {
    let ForgejoFetched {
        parts: pull,
        commits,
        files,
        labels,
        comment_maps,
        pr_url,
    } = fetched;
    PrData {
        owner: spec.owner.clone(),
        repository: spec.repository.clone(),
        provider: spec.provider.clone(),
        number: spec.number,
        head_sha: pull.head_sha,
        base_sha: pull.base_sha,
        base_branch: pull.base_branch,
        title: sanitize_terminal_text(&pull.title),
        description: sanitize_terminal_text(&pull.body.unwrap_or_default()),
        author: sanitize_terminal_text(&pull.user_login.unwrap_or_else(|| "unknown".to_owned())),
        created_at: pull
            .created_at
            .as_deref()
            .and_then(|date| date.get(..10))
            .unwrap_or("unknown")
            .to_owned(),
        url: pr_url,
        commits,
        files,
        labels,
        comments: comment_maps.anchors,
        review_comments: comment_maps.review_comments,
        review_comment_counts: comment_maps.review_comment_counts,
        client,
        provider_token: token.map(str::to_owned),
    }
}

struct CommentSinks<'a> {
    comments: &'a mut HashMap<String, Vec<PrCommentAnchor>>,
    review_comments: &'a mut HashMap<String, Vec<PrReviewComment>>,
    review_comment_counts: &'a mut HashMap<String, usize>,
}

fn comment_sinks<'a>(
    comments: &'a mut HashMap<String, Vec<PrCommentAnchor>>,
    review_comments: &'a mut HashMap<String, Vec<PrReviewComment>>,
    review_comment_counts: &'a mut HashMap<String, usize>,
) -> CommentSinks<'a> {
    CommentSinks {
        comments,
        review_comments,
        review_comment_counts,
    }
}

fn absorb_forgejo_review_comments(
    list: Vec<FjReviewComment>,
    sinks: &mut CommentSinks<'_>,
    pr_url: &str,
    kind: &provider::ProviderKind,
) {
    for comment in list {
        if let Some(commit_id) = comment
            .commit_id
            .as_ref()
            .or(comment.original_commit_id.as_ref())
        {
            *sinks
                .review_comment_counts
                .entry(commit_id.clone())
                .or_default() += 1;
        }
        let path = sanitize_terminal_text(&comment.path);
        let (line, side) =
            crate::provider::forgejo_comment_position(comment.position, comment.original_position);
        if let Some(line) = line {
            sinks
                .comments
                .entry(path.clone())
                .or_default()
                .push(PrCommentAnchor { line, side });
        }
        sinks
            .review_comments
            .entry(path)
            .or_default()
            .push(PrReviewComment {
                id: comment.id,
                // Forgejo does not expose in_reply_to; every comment
                // is a thread root.
                in_reply_to_id: None,
                line,
                side,
                body: sanitize_terminal_text(&comment.body),
                author: sanitize_terminal_text(
                    &comment
                        .user
                        .map_or_else(|| "Unknown reviewer".to_owned(), |user| user.login),
                ),
                created_at: sanitize_terminal_text(&comment.created_at),
                url: sanitize_terminal_text(&comment.html_url.unwrap_or_else(|| {
                    provider::comment_fallback_url(pr_url, comment.id, kind.clone())
                })),
            });
    }
}

fn forgejo_files(
    files: Vec<FjFile>,
    patches: &std::collections::HashMap<String, Option<String>>,
) -> Vec<PrFile> {
    files
        .into_iter()
        .map(|file| {
            let patch = patches.get(&file.filename).cloned().flatten();
            PrFile {
                filename: file.filename,
                previous_filename: file.previous_filename,
                status: crate::provider::forgejo_status(&file.status),
                additions: file.additions,
                deletions: file.deletions,
                patch,
            }
        })
        .collect()
}

/// Map fetched PR data to the reviewer's [`reviewer::PrSnapshot`].
/// All text was sanitized at fetch time; no truncation here — the
/// claims renderer owns the caps. Review threads are flattened and
/// sorted by `(path, id)` so the serialized JSON is deterministic and
/// the comment-evaluation agent's ids and links are stable.
pub(crate) fn pr_snapshot(pr: &PrData) -> reviewer::PrSnapshot {
    let mut review_threads: Vec<reviewer::PrReviewComment> = pr
        .review_comments
        .iter()
        .flat_map(|(path, comments)| {
            comments.iter().map(|comment| reviewer::PrReviewComment {
                id: comment.id,
                path: path.clone(),
                line: comment.line,
                side: match comment.side {
                    CommentSide::Left => "left".to_owned(),
                    CommentSide::Right => "right".to_owned(),
                },
                body: comment.body.clone(),
                author: comment.author.clone(),
                created_at: comment.created_at.clone(),
                in_reply_to: comment.in_reply_to_id,
                url: comment.url.clone(),
            })
        })
        .collect();
    review_threads.sort_by(|a, b| a.path.cmp(&b.path).then(a.id.cmp(&b.id)));
    reviewer::PrSnapshot {
        number: pr.number,
        title: pr.title.clone(),
        description: pr.description.clone(),
        author: pr.author.clone(),
        created_at: pr.created_at.clone(),
        url: pr.url.clone(),
        base_sha: pr.base_sha.clone(),
        head_sha: pr.head_sha.clone(),
        base_branch: pr.base_branch.clone(),
        labels: pr.labels.iter().map(|label| label.name.clone()).collect(),
        commits: pr
            .commits
            .iter()
            .map(|commit| reviewer::PrCommit {
                sha: commit.sha.clone(),
                message: commit.message.clone(),
            })
            .collect(),
        files: pr
            .files
            .iter()
            .map(|file| reviewer::PrFileSummary {
                filename: file.filename.clone(),
                previous_filename: file.previous_filename.clone(),
                status: file.status.clone(),
                additions: file.additions,
                deletions: file.deletions,
            })
            .collect(),
        review_threads,
    }
}

fn provider_json_pages<T: serde::de::DeserializeOwned>(
    provider: &provider::ProviderSpec,
    client: &reqwest::blocking::Client,
    endpoint: &str,
) -> Result<Vec<T>> {
    let mut results = Vec::new();
    let mut page = 1_u32;
    let param = pagination_param(&provider.kind);
    loop {
        let url = format!("{endpoint}?{param}=100&page={page}");
        let mut batch: Vec<T> = provider_json(provider, client, &url)?;
        let batch_len = batch.len();
        results.append(&mut batch);
        if batch_len < 100 {
            break;
        }
        page = page.saturating_add(1);
    }
    Ok(results)
}

fn provider_json<T: serde::de::DeserializeOwned>(
    provider: &provider::ProviderSpec,
    client: &reqwest::blocking::Client,
    url: &str,
) -> Result<T> {
    let response = client
        .get(url)
        .header(reqwest::header::ACCEPT, accept_header(&provider.kind))
        .send()
        .with_context(|| format!("request failed for {url}"))?
        .error_for_status()
        .with_context(|| format!("{} API returned an error for {url}", provider.name))?;
    response
        .json()
        .with_context(|| format!("could not parse {} API response from {url}", provider.name))
}

/// Fetch a plain text document (used for the Forgejo pull-request diff).
fn fetch_text(client: &reqwest::blocking::Client, url: &str) -> Result<String> {
    let response = client
        .get(url)
        .send()
        .with_context(|| format!("request failed for {url}"))?
        .error_for_status()
        .with_context(|| format!("could not download {url}"))?;
    response
        .text()
        .with_context(|| format!("could not read response from {url}"))
}

fn parse_comment_side(side: Option<&str>, fallback: CommentSide) -> CommentSide {
    match side {
        Some("LEFT") => CommentSide::Left,
        Some("RIGHT") => CommentSide::Right,
        _ => fallback,
    }
}

fn parse_github_color(value: &str) -> Color {
    let value = value.trim_start_matches('#');
    if value.len() != 6 || !value.is_ascii() {
        return Color::Rgb(96, 96, 96);
    }
    let component = |range| u8::from_str_radix(&value[range], 16).ok();
    match (component(0..2), component(2..4), component(4..6)) {
        (Some(red), Some(green), Some(blue)) => Color::Rgb(red, green, blue),
        _ => Color::Rgb(96, 96, 96),
    }
}

fn label_foreground(background: Color) -> Color {
    let Color::Rgb(red, green, blue) = background else {
        return Color::White;
    };
    let brightness = (u32::from(red) * 299 + u32::from(green) * 587 + u32::from(blue) * 114) / 1000;
    if brightness > 145 {
        Color::Black
    } else {
        Color::White
    }
}

fn tree_file_contents(
    repo: &Repository,
    tree: Option<&Tree<'_>>,
    path: &Path,
) -> Result<Option<Vec<u8>>> {
    let Some(tree) = tree else {
        return Ok(None);
    };
    match tree.get_path(path) {
        Ok(entry) => Ok(Some(repo.find_blob(entry.id())?.content().to_vec())),
        Err(error) if error.code() == ErrorCode::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn index_file_contents(repo: &Repository, path: &Path) -> Result<Option<Vec<u8>>> {
    let index = repo.index()?;
    let Some(entry) = index.get_path(path, 0) else {
        return Ok(None);
    };
    Ok(Some(repo.find_blob(entry.id)?.content().to_vec()))
}

fn worktree_file_contents(repo: &Repository, path: &Path) -> Result<Option<Vec<u8>>> {
    let Some(workdir) = repo.workdir() else {
        return Ok(None);
    };
    match fs::read(workdir.join(path)) {
        Ok(contents) => Ok(Some(contents)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("could not read {}", path.display())),
    }
}

fn content_for_review(contents: Option<Vec<u8>>) -> (Vec<String>, Option<String>) {
    let Some(contents) = contents else {
        return (Vec::new(), Some("(file does not exist)".to_owned()));
    };
    if contents.contains(&0) {
        return (
            Vec::new(),
            Some(format!("[binary file: {} bytes]", contents.len())),
        );
    }
    match String::from_utf8(contents) {
        Ok(text) => {
            let lines: Vec<String> = text.lines().map(sanitize_terminal_text).collect();
            let note = lines.is_empty().then(|| "(empty file)".to_owned());
            (lines, note)
        }
        Err(error) => (
            Vec::new(),
            Some(format!("[binary file: {} bytes]", error.as_bytes().len())),
        ),
    }
}

struct NumberedLine {
    number: usize,
    text: String,
}

fn align_file_lines(original: &[String], modified: &[String]) -> Vec<AlignedRow> {
    let original_refs: Vec<&str> = original.iter().map(String::as_str).collect();
    let modified_refs: Vec<&str> = modified.iter().map(String::as_str).collect();
    let diff = TextDiff::from_slices(&original_refs, &modified_refs);
    let mut rows = Vec::new();
    let mut deleted = Vec::new();
    let mut inserted = Vec::new();
    let (mut original_number, mut modified_number) = (1, 1);

    for change in diff.iter_all_changes() {
        let text = change.value().to_string();
        match change.tag() {
            ChangeTag::Equal => {
                append_changed_rows(&mut rows, &mut deleted, &mut inserted);
                rows.push(AlignedRow {
                    original_number: Some(original_number),
                    original_text: text.clone(),
                    original_changed: false,
                    original_tokens: Vec::new(),
                    original_has_comment: false,
                    modified_number: Some(modified_number),
                    modified_text: text,
                    modified_changed: false,
                    modified_tokens: Vec::new(),
                    modified_has_comment: false,
                });
                original_number += 1;
                modified_number += 1;
            }
            ChangeTag::Delete => {
                deleted.push(NumberedLine {
                    number: original_number,
                    text,
                });
                original_number += 1;
            }
            ChangeTag::Insert => {
                inserted.push(NumberedLine {
                    number: modified_number,
                    text,
                });
                modified_number += 1;
            }
        }
    }
    append_changed_rows(&mut rows, &mut deleted, &mut inserted);
    rows
}

fn highlight_source_lines(
    path: &Path,
    lines: &[String],
    cancel: &AtomicBool,
) -> Option<Vec<Vec<CodeToken>>> {
    let syntax_set = &*SYNTAX_SET;
    let syntax = syntax_set
        .find_syntax_for_file(path)
        .ok()
        .flatten()
        .unwrap_or_else(|| syntax_set.find_syntax_plain_text());
    let themes = &*THEME_SET;
    let theme = themes
        .themes
        .get("base16-ocean.dark")
        .or_else(|| themes.themes.values().next())
        .expect("syntect has at least one default theme");
    let mut highlighter = HighlightLines::new(syntax, theme);

    let mut result = Vec::with_capacity(lines.len());
    for line in lines {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let source = format!("{line}\n");
        let tokens = match highlighter.highlight_line(&source, syntax_set) {
            Ok(regions) => regions
                .into_iter()
                .filter_map(|(style, text)| {
                    let text = text.strip_suffix('\n').unwrap_or(text);
                    (!text.is_empty()).then(|| CodeToken {
                        text: text.to_owned(),
                        color: Color::Rgb(
                            style.foreground.r,
                            style.foreground.g,
                            style.foreground.b,
                        ),
                    })
                })
                .collect(),
            Err(_) => vec![CodeToken {
                text: line.clone(),
                color: Color::White,
            }],
        };
        result.push(tokens);
    }
    Some(result)
}

fn append_changed_rows(
    rows: &mut Vec<AlignedRow>,
    deleted: &mut Vec<NumberedLine>,
    inserted: &mut Vec<NumberedLine>,
) {
    for index in 0..deleted.len().max(inserted.len()) {
        let original = deleted.get(index);
        let modified = inserted.get(index);
        rows.push(AlignedRow {
            original_number: original.map(|line| line.number),
            original_text: original.map_or_else(String::new, |line| line.text.clone()),
            original_changed: original.is_some(),
            original_tokens: Vec::new(),
            original_has_comment: false,
            modified_number: modified.map(|line| line.number),
            modified_text: modified.map_or_else(String::new, |line| line.text.clone()),
            modified_changed: modified.is_some(),
            modified_tokens: Vec::new(),
            modified_has_comment: false,
        });
    }
    deleted.clear();
    inserted.clear();
}

fn build_patch_summary(
    rows: &[AlignedRow],
    path: &str,
    review: &review::ReviewState,
) -> Vec<PatchLine> {
    let additions = rows.iter().filter(|row| row.modified_changed).count();
    let deletions = rows.iter().filter(|row| row.original_changed).count();
    let changed_rows: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter_map(|(index, row)| (row.original_changed || row.modified_changed).then_some(index))
        .collect();

    let mut hunks = Vec::new();
    if let Some(&first) = changed_rows.first() {
        let (mut start, mut last) = (first, first);
        for &index in changed_rows.iter().skip(1) {
            if index.saturating_sub(last) > 6 {
                hunks.push((start, last));
                start = index;
            }
            last = index;
        }
        hunks.push((start, last));
    }

    let mut summary = vec![PatchLine {
        text: format!(
            "Stats: +{additions} / -{deletions} lines · {} hunk{}",
            hunks.len(),
            if hunks.len() == 1 { "" } else { "s" }
        ),
        source_row: None,
        commented: false,
        reviewed: false,
    }];

    for (first, last) in hunks {
        let window_start = first.saturating_sub(3);
        let window_end = last.saturating_add(4).min(rows.len());
        let window = &rows[window_start..window_end];
        let old_numbers: Vec<usize> = window
            .iter()
            .filter_map(|row| row.original_number)
            .collect();
        let new_numbers: Vec<usize> = window
            .iter()
            .filter_map(|row| row.modified_number)
            .collect();
        let old_range = hunk_range(old_numbers.first().copied().unwrap_or(0), old_numbers.len());
        let new_range = hunk_range(new_numbers.first().copied().unwrap_or(0), new_numbers.len());
        let commented = window
            .iter()
            .any(|row| row.original_has_comment || row.modified_has_comment);
        let reviewed = window.iter().any(|row| {
            row.modified_number
                .is_some_and(|line| !review.entries_at(path, Some(line)).is_empty())
        });
        summary.push(PatchLine {
            text: format!("@@ -{old_range} +{new_range} @@"),
            source_row: Some(first),
            commented,
            reviewed,
        });
    }

    if changed_rows.is_empty() {
        summary.push(PatchLine {
            text: "No line changes.".to_owned(),
            source_row: None,
            commented: false,
            reviewed: false,
        });
    }
    summary
}

fn apply_pr_patch_summary(lines: &mut [PatchLine], file: &PrFile, binary: bool) {
    let generated_hunks = lines
        .iter()
        .filter(|line| line.source_row.is_some())
        .count();
    let api_hunks: Vec<String> = file
        .patch
        .as_deref()
        .into_iter()
        .flat_map(str::lines)
        .filter(|line| line.starts_with("@@"))
        .map(|line| {
            let end = line[2..].find("@@").map_or(line.len(), |end| end + 4);
            sanitize_terminal_text(&line[..end])
        })
        .collect();
    let use_api_hunks = !binary && file.patch.is_some() && api_hunks.len() == generated_hunks;
    let hunk_count = if use_api_hunks {
        api_hunks.len()
    } else {
        generated_hunks
    };
    if let Some(stats) = lines.first_mut() {
        stats.text = format!(
            "Stats: +{} / -{} lines · {} hunk{}{}",
            file.additions,
            file.deletions,
            hunk_count,
            if hunk_count == 1 { "" } else { "s" },
            if binary { " · binary file" } else { "" }
        );
    }

    if use_api_hunks {
        for (line, api_hunk) in lines
            .iter_mut()
            .filter(|line| line.source_row.is_some())
            .zip(api_hunks)
        {
            line.text = api_hunk;
        }
    }
}

fn hunk_range(start: usize, count: usize) -> String {
    match count {
        0 => format!("{start},0"),
        1 => start.to_string(),
        _ => format!("{start},{count}"),
    }
}

fn has_index_change(status: Status) -> bool {
    status.intersects(
        Status::INDEX_NEW
            | Status::INDEX_MODIFIED
            | Status::INDEX_DELETED
            | Status::INDEX_RENAMED
            | Status::INDEX_TYPECHANGE,
    )
}

fn has_worktree_change(status: Status) -> bool {
    status.intersects(
        Status::WT_NEW
            | Status::WT_MODIFIED
            | Status::WT_DELETED
            | Status::WT_RENAMED
            | Status::WT_TYPECHANGE
            | Status::WT_UNREADABLE,
    )
}

fn change_code(status: Status, group: ChangeGroup) -> char {
    if status.contains(Status::CONFLICTED) {
        return 'U';
    }

    let changes = match group {
        ChangeGroup::Staged => [
            (Status::INDEX_NEW, 'A'),
            (Status::INDEX_MODIFIED, 'M'),
            (Status::INDEX_DELETED, 'D'),
            (Status::INDEX_RENAMED, 'R'),
            (Status::INDEX_TYPECHANGE, 'T'),
        ],
        ChangeGroup::Unstaged => [
            (Status::WT_NEW, '?'),
            (Status::WT_MODIFIED, 'M'),
            (Status::WT_DELETED, 'D'),
            (Status::WT_RENAMED, 'R'),
            (Status::WT_TYPECHANGE, 'T'),
        ],
    };
    changes
        .into_iter()
        .find_map(|(flag, code)| status.contains(flag).then_some(code))
        .unwrap_or('!')
}

fn change_details(title: &str, changes: &[Change]) -> String {
    if changes.is_empty() {
        let group = title.to_lowercase();
        return format!("{title} is not a commit.\n\nNo {group} changes.");
    }

    let files = if changes.len() == 1 { "file" } else { "files" };
    let mut details = format!(
        "{title} is not a commit.\n\n{} {files} changed:\n\n",
        changes.len()
    );
    for change in changes {
        details.push_str(&format!("{}  {}\n", change.code, change.path));
    }
    details
}

fn sanitize_terminal_text(text: &str) -> String {
    text.chars()
        .map(|character| {
            if character == '\n' || !character.is_control() {
                character.to_string()
            } else {
                format!("\\u{{{:04x}}}", character as u32)
            }
        })
        .collect()
}

fn ui_areas(area: Rect, header_height: u16) -> UiAreas {
    let regions = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(header_height),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(area);
    let heights = allocate_pane_heights(regions[1].height);
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(heights[0]),
            Constraint::Length(heights[1]),
            Constraint::Length(heights[2]),
        ])
        .split(regions[1]);
    let file_patch = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(rows[1]);
    let code = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(rows[2]);

    UiAreas {
        header: regions[0],
        content: regions[1],
        status: regions[2],
        commits: rows[0],
        files: file_patch[0],
        patch: file_patch[1],
        original: code[0],
        modified: code[1],
    }
}

fn allocate_pane_heights(total: u16) -> [u16; 3] {
    const MIN: usize = MIN_PANE_HEIGHT as usize;
    let total = usize::from(total);
    if total < MIN * 3 {
        return [0; 3];
    }

    let weights = [12.0_f64, 23.0, 65.0];
    let mut heights = [0_usize; 3];
    let mut active = [true; 3];
    let mut remaining = total as f64;

    loop {
        let weight_sum: f64 = weights
            .iter()
            .zip(active)
            .filter_map(|(weight, enabled)| enabled.then_some(*weight))
            .sum();
        let below_minimum = (0..3)
            .find(|&index| active[index] && remaining * weights[index] / weight_sum < MIN as f64);
        if let Some(index) = below_minimum {
            heights[index] = MIN;
            active[index] = false;
            remaining -= MIN as f64;
            continue;
        }

        let mut fractions = Vec::new();
        for index in 0..3 {
            if active[index] {
                let exact = remaining * weights[index] / weight_sum;
                heights[index] = exact.floor() as usize;
                fractions.push((index, exact.fract()));
            }
        }
        let unassigned = total - heights.iter().sum::<usize>();
        fractions.sort_by(|left, right| right.1.total_cmp(&left.1));
        for (index, _) in fractions.into_iter().take(unassigned) {
            heights[index] += 1;
        }
        break;
    }

    heights.map(|height| height as u16)
}

/// Open a URL with the platform browser. Best effort: failures are
/// ignored (the URL is still visible in the header for manual use).
fn open_in_browser(url: &str) {
    let program = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(target_os = "windows") {
        "cmd"
    } else {
        "xdg-open"
    };
    let result = if cfg!(target_os = "windows") {
        std::process::Command::new(program)
            .args(["/c", "start", ""])
            .arg(url)
            .spawn()
    } else {
        std::process::Command::new(program).arg(url).spawn()
    };
    if let Err(err) = result {
        eprintln!("could not open browser for {url}: {err}");
    }
}

fn modal_no_scroll(app: &App) -> bool {
    app.modal.as_ref().is_some_and(|modal| modal.no_scroll)
}

/// The shortcuts listed by the `h` help modal. Sections follow the
/// README's Keys list; mouse capture and PR selection are modes the
/// modal opens on top of, so they are noted instead of listed.
fn keyboard_shortcuts_help() -> String {
    [
        "Navigation",
        "  Tab / Shift+Tab      cycle pane focus forward / backward",
        "  ↑/↓                  move through lists; code pane: move the selected line",
        "  ←/→                  horizontal scroll (code panes, no-break mode only)",
        "  Page Up/Page Down    five hunks in the patch summary; ten lines in panes and modals",
        "  Home/End             first/last item of the active list",
        "",
        "Commits, files, and code",
        "  Enter                commit list: open details · patch summary: jump to hunk",
        "                       source pane: open the line's review-comment thread",
        "  w                    toggle soft line-break mode (break on space / no-break)",
        "",
        "Review",
        "  Ctrl+R               start (or cancel) an AI review of the full change set",
        "  Ctrl+P               type an extra prompt for the review, then start it",
        "  r                    reopen the findings modal or failure diagnostics",
        "  s                    in the findings modal: save the Markdown report",
        "  Enter                in the findings list: open the entry's detail view",
        "  R                    PR mode: re-fetch the pull request, then Ctrl+R re-runs",
        "",
        "Configuration and mode",
        "  P                    open the configuration-profile selector",
        "  m                    toggle mouse capture (off: native text selection works)",
        "  h                    toggle this shortcuts modal",
        "",
        "q quits · Esc dismisses the modal, or quits when no modal is open",
    ]
    .join("\n")
}

/// Whether the keyboard-shortcuts modal is open.
fn help_modal_open(app: &App) -> bool {
    app.modal
        .as_ref()
        .is_some_and(|modal| modal.title == "Keyboard shortcuts")
}

fn modal_rect(area: Rect) -> Rect {
    let width = (area.width.saturating_mul(65) / 100).max(1).min(area.width);
    let height = (area.height.saturating_mul(50) / 100)
        .max(1)
        .min(area.height);
    Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    }
}

fn modal_close_rect(area: Rect) -> Option<Rect> {
    let inner = Block::default()
        .borders(Borders::ALL)
        .inner(modal_rect(area));
    if inner.width < 7 || inner.height < 1 {
        return None;
    }
    let button_row = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(inner)[1];
    let button_row = inset_right(button_row, 2);
    Some(Rect {
        x: button_row.x + button_row.width.saturating_sub(7),
        y: button_row.y,
        width: 7.min(button_row.width),
        height: 1,
    })
}

/// A rect with its right edge moved in by `columns`, clamped so the
/// result stays non-empty. Modal footers use this to keep their
/// buttons clear of the frame's right border.
fn inset_right(area: Rect, columns: u16) -> Rect {
    let width = area.width.saturating_sub(columns).max(1);
    Rect { width, ..area }
}

/// Screen rect of a modal's action-button footer row (all buttons
/// share the centered line), when the modal has buttons.
fn modal_button_rect(area: Rect) -> Option<Rect> {
    let inner = Block::default()
        .borders(Borders::ALL)
        .inner(modal_rect(area));
    if inner.width < 1 || inner.height < 1 {
        return None;
    }
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(inner);
    Some(rows[1])
}

fn draw(frame: &mut ratatui::Frame<'_>, app: &mut App) {
    let header_height = pr_header_height(app);
    if frame.area().height < MIN_TERMINAL_HEIGHT + header_height {
        let area = frame.area();
        let warning = Paragraph::new(format!(
            "Resize terminal to at least {} lines to show all panes.",
            MIN_TERMINAL_HEIGHT + header_height
        ))
        .alignment(Alignment::Center)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title("Terminal too small"),
        );
        frame.render_widget(Clear, area);
        frame.render_widget(warning, area);
        return;
    }
    let areas = ui_areas(frame.area(), header_height);
    let viewport_height = usize::from(areas.original.height.saturating_sub(2)).max(1);
    if app.code_viewport_height != viewport_height {
        app.code_viewport_height = viewport_height;
        app.update_code_scroll();
    }
    let wrap_width =
        usize::from(areas.original.width.saturating_sub(2)).saturating_sub(wrap::GUTTER_WIDTH);
    if app.code_wrap_width != wrap_width {
        app.code_wrap_width = wrap_width;
        app.code_layout = None;
        app.update_code_scroll();
    }
    app.ensure_code_layout();

    if header_height > 0 {
        draw_pr_header(frame, app, areas.header);
    }
    draw_history(frame, app, areas.commits);
    draw_file_list(frame, app, areas.files);
    draw_patch(frame, app, areas.patch);
    draw_code_pane(frame, app, areas.original, true);
    draw_code_pane(frame, app, areas.modified, false);
    let mut prompt_cursor = None;
    if let Some(prompt) = &app.prompt_input {
        prompt_cursor = Some(draw_prompt_input(frame, prompt, areas.content));
    } else if let Some(selector) = &app.profile_selector {
        draw_profile_selector(frame, selector, app.profile.name(), areas.content);
    } else if let Some(selector) = &app.selector {
        draw_selector(frame, selector, areas.content);
    } else if let Some(modal) = &app.modal {
        app.modal_viewport = draw_modal(frame, modal, areas.content);
    }
    if let Some(cursor) = prompt_cursor {
        frame.set_cursor_position(cursor);
    }
    draw_status_line(frame, app, areas.status);
}

/// Height of the pull-request header pane: a bordered pane with three
/// content lines; none outside PR mode.
fn pr_header_height(app: &App) -> u16 {
    if app.pr.is_some() { 6 } else { 0 }
}

/// Pull-request information pane above the other panes: the same frame
/// as regular panes, but with a light gray border and title ("AI
/// Assisted Review") because it is never focusable — there is nothing
/// to choose in it. Content: PR title, author / creation date / labels,
/// and the pull-request URL. Bright text colors, no background fill.
fn draw_pr_header(frame: &mut ratatui::Frame<'_>, app: &mut App, area: Rect) {
    let Some(pr) = &app.pr else { return };
    let labels = if pr.labels.is_empty() {
        "none".to_owned()
    } else {
        pr.labels
            .iter()
            .map(|label| label.name.clone())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let gray = Style::default().fg(Color::Gray);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(gray)
        .title(Span::styled(" AI Assisted Review ", gray));
    let inner = block.inner(area);
    let lines = vec![
        Line::from(vec![
            Span::styled("PR: ", Style::default().fg(Color::Gray)),
            Span::styled(
                pr.title.clone(),
                Style::default()
                    .fg(Color::LightYellow)
                    .add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::styled(
            format!("{} · {} · labels: {}", pr.author, pr.created_at, labels),
            Style::default().fg(Color::LightCyan),
        ),
        Line::styled(
            pr.url.to_string(),
            Style::default()
                .fg(Color::LightBlue)
                .add_modifier(Modifier::UNDERLINED),
        ),
        Line::styled(
            format!(
                "{} commit(s) · {} file(s) changed · +{} / -{} line(s)",
                pr.commits.len(),
                pr.files.len(),
                pr.files.iter().map(|f| f.additions).sum::<u32>(),
                pr.files.iter().map(|f| f.deletions).sum::<u32>(),
            ),
            Style::default().fg(Color::LightCyan),
        ),
    ];
    frame.render_widget(Paragraph::new(lines).block(block), area);
    app.pr_header_rect = Some(inner);
}

fn draw_status_line(frame: &mut ratatui::Frame<'_>, app: &App, area: Rect) {
    // One short line: what is reviewed (repository, PR when in PR
    // mode), how the review is doing, and the two keys every screen
    // shares. Per-pane and per-modal key hints live in the `h` help
    // modal instead of this line.
    let segments: Vec<String> = build_status_segments(app);
    let line = fit_status_line(segments);

    let style = if matches!(app.review.status, review::ReviewStatus::Failed(_)) {
        Style::default().fg(Color::LightYellow).bg(Color::LightRed)
    } else {
        Style::default().fg(Color::White).bg(Color::DarkGray)
    };
    if app.highlight_rx.is_some() {
        let indicator = "[ Rendering... ]";
        let indicator_width = area.width.min(indicator.len() as u16);
        let regions = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Length(area.width.saturating_sub(indicator_width)),
                Constraint::Length(indicator_width),
            ])
            .split(area);
        frame.render_widget(Paragraph::new(line).style(style), regions[0]);
        frame.render_widget(
            Paragraph::new(indicator)
                .alignment(Alignment::Right)
                .style(style),
            regions[1],
        );
    } else {
        frame.render_widget(Paragraph::new(line).style(style), area);
    }
}

/// The status line's segments: repository path (shortened), PR
/// number/repo when in PR mode, the compact review state, and the
/// fixed help/quit suffix.
fn build_status_segments(app: &App) -> Vec<String> {
    let mut segments = vec![shorten_path(&app.repo_root.display().to_string(), 32)];
    if let Some(pr) = &app.pr {
        segments.push(format!("PR {} · {}/{}", pr.number, pr.owner, pr.repository));
    }
    if let Some(review_status) = app.review.status_line() {
        segments.push(review_status);
    }
    segments.push("h help".to_owned());
    segments.push("q/Esc quit".to_owned());
    segments
}

/// Join the segments into at most 80 columns: drop the repository
/// segment first (the PR segment names the target too), then
/// hard-truncate with an ellipsis.
fn fit_status_line(segments: Vec<String>) -> String {
    const MAX: usize = 80;
    let line = segments.join(" · ");
    if line.chars().count() <= MAX {
        return line;
    }
    let line = if segments.len() > 2 {
        segments[1..].join(" · ")
    } else {
        line
    };
    if line.chars().count() <= MAX {
        return line;
    }
    let mut text: String = line.chars().take(MAX - 1).collect();
    text.push('…');
    text
}

/// Shorten a path for the status line: a leading `$HOME` becomes `~`,
/// then keep the tail (the most specific part) and mark any further
/// cut with an ellipsis.
fn shorten_path(path: &str, max_chars: usize) -> String {
    // The home directory renders as `~` (its literal tail would only
    // obscure the interesting part of the path).
    let path = std::env::var_os("HOME").map_or_else(
        || path.to_owned(),
        |home| match path.strip_prefix(home.to_string_lossy().as_ref()) {
            Some("") => "~".to_owned(),
            Some(rest) => format!("~{rest}"),
            None => path.to_owned(),
        },
    );
    let path = path.as_str();
    let count = path.chars().count();
    if count <= max_chars {
        return path.to_owned();
    }
    let tail: String = path
        .chars()
        .skip(count.saturating_sub(max_chars - 1))
        .collect();
    format!("…{tail}")
}

/// Draw an unclickable vertical scrollbar on the right edge of a
/// pane's inner area when the content overflows the viewport: a thin
/// track with a thumb marking the visible window. `position` is the
/// first visible line, `content` the total line count, `viewport` the
/// visible line count. Nothing is drawn when everything fits.
fn render_pane_scrollbar(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    position: usize,
    content: usize,
    viewport: usize,
    active: bool,
) {
    if content <= viewport || viewport == 0 {
        return;
    }
    let color = if active { Color::Cyan } else { Color::DarkGray };
    let track_style = Style::default().fg(Color::DarkGray);
    let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
        .thumb_symbol("█")
        .track_symbol(Some("│"))
        .begin_symbol(None)
        .end_symbol(None)
        .thumb_style(Style::default().fg(color))
        .track_style(track_style);
    // Scale the widget so the thumb spans the full track: its
    // position maps to `position / (content_length - 1 + viewport)`
    // of the track, so `content_length` must be the scrollable span
    // (`content - viewport`) plus one — then `position = 0` puts the
    // thumb at the first cell and the maximum scroll (`content -
    // viewport`) at the last. Passing `content - 1` instead leaves
    // the thumb short of the bottom at the end of the scroll.
    let max_scroll = content - viewport;
    let mut state = ScrollbarState::new(max_scroll + 1)
        .position(position.min(max_scroll))
        .viewport_content_length(viewport);
    frame.render_stateful_widget(scrollbar, area, &mut state);
}

fn draw_history(frame: &mut ratatui::Frame<'_>, app: &mut App, area: Rect) {
    let active = app.active_pane == Pane::Commits;
    let border_color = if active { Color::Cyan } else { Color::DarkGray };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border_color))
        .title(" Commits ");

    let items: Vec<ListItem<'_>> = app
        .entries
        .iter()
        .map(|entry| ListItem::new(Line::from(entry.label.as_str())))
        .collect();
    let list = List::new(items)
        .block(block)
        .highlight_symbol("› ")
        .highlight_style(
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        );
    let mut state = ListState::default()
        .with_offset(app.history_offset)
        .with_selected(Some(app.selected));
    frame.render_stateful_widget(list, area, &mut state);
    app.history_offset = state.offset();
    let inner = Rect {
        x: area.x + 1,
        y: area.y + 1,
        width: area.width.saturating_sub(2),
        height: area.height.saturating_sub(2),
    };
    render_pane_scrollbar(
        frame,
        inner,
        app.history_offset,
        app.entries.len(),
        usize::from(inner.height),
        active,
    );
}

fn draw_code_pane(frame: &mut ratatui::Frame<'_>, app: &App, area: Rect, original: bool) {
    let active = app.active_pane == Pane::Code;
    let border_color = if active { Color::Cyan } else { Color::DarkGray };
    let note = if original {
        app.original_note.as_deref()
    } else {
        app.modified_note.as_deref()
    };
    let title = if original { "Original" } else { "Modified" };
    let path = app
        .files
        .get(app.selected_file)
        .map_or("(no file selected)", |file| file.path.as_str());
    let note_suffix = note.map_or_else(String::new, |note| format!(" · {note}"));
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border_color))
        .title(format!(" {title} · {path}{note_suffix} "));

    let lines: Vec<Line<'static>> = if app.diff_rows.is_empty() {
        let text = note.unwrap_or("(empty file)");
        if app.wrap_mode.breaks() && app.code_wrap_width > 0 {
            wrap::wrap_tokens(
                &[CodeToken {
                    text: text.to_owned(),
                    color: Color::White,
                }],
                app.code_wrap_width,
                app.wrap_mode,
            )
            .into_iter()
            .map(|segment| {
                Line::from(
                    segment
                        .iter()
                        .map(|token| {
                            Span::styled(token.text.clone(), Style::default().fg(token.color))
                        })
                        .collect::<Vec<_>>(),
                )
            })
            .collect()
        } else {
            vec![Line::from(text.to_owned())]
        }
    } else {
        let inner_width = usize::from(area.width.saturating_sub(2));
        app.diff_rows
            .iter()
            .enumerate()
            .flat_map(|(row_index, row)| {
                let (number, text, tokens, changed) = if original {
                    (
                        row.original_number,
                        row.original_text.as_str(),
                        &row.original_tokens,
                        row.original_changed,
                    )
                } else {
                    (
                        row.modified_number,
                        row.modified_text.as_str(),
                        &row.modified_tokens,
                        row.modified_changed,
                    )
                };
                let number = number.map_or_else(|| "     ".to_owned(), |n| format!("{n:>5}"));
                let selected = row_index == app.selected_code_row;
                let background = if selected {
                    Color::Rgb(48, 48, 48)
                } else {
                    match (original, changed) {
                        (true, true) => Color::Rgb(64, 0, 0),
                        (false, true) => Color::Rgb(0, 64, 0),
                        (_, false) => Color::Reset,
                    }
                };
                let has_comment = if original {
                    row.original_has_comment
                } else {
                    row.modified_has_comment
                };
                // Review findings cite new-file lines: mark them on the
                // modified side, colored by severity.
                let finding_severity = if !original {
                    app.review.finding_severity(path, row.modified_number)
                } else {
                    None
                };
                // Cached review results mark their lines with a robot;
                // clicking (or Enter) opens the review entry.
                let has_review_entries =
                    !original && !app.review.entries_at(path, row.modified_number).is_empty();

                let mut segments = wrap::wrap_tokens(
                    &wrap::row_content(tokens, text),
                    app.code_wrap_width,
                    app.wrap_mode,
                );
                // Markers belong to the logical end of the line, and
                // both panes pad to the taller side of the row so the
                // sides stay aligned under the shared vertical scroll.
                let marker_segment = segments.len().saturating_sub(1);
                let row_height = app.code_layout.as_ref().map_or(segments.len(), |layout| {
                    layout.row_height(row_index).max(segments.len())
                });
                while segments.len() < row_height {
                    segments.push(Vec::new());
                }

                let gutter_style = Style::default().fg(Color::DarkGray).bg(background);
                let mut row_lines = Vec::with_capacity(row_height);
                for (segment_index, segment) in segments.into_iter().enumerate() {
                    let mut spans = vec![
                        Span::styled(
                            if segment_index == 0 {
                                number.clone()
                            } else {
                                "     ".to_owned()
                            },
                            gutter_style,
                        ),
                        Span::styled(" │ ", gutter_style),
                    ];
                    spans.extend(segment.iter().map(|token| {
                        Span::styled(
                            token.text.clone(),
                            Style::default().fg(token.color).bg(background),
                        )
                    }));
                    if segment_index == marker_segment {
                        if has_comment {
                            spans.push(Span::styled(
                                " 💬",
                                Style::default().fg(Color::Yellow).bg(background),
                            ));
                        }
                        if let Some(severity) = finding_severity {
                            spans.push(Span::styled(
                                " ⚠",
                                Style::default()
                                    .fg(review::severity_color(severity))
                                    .bg(background),
                            ));
                        }
                        if has_review_entries {
                            spans.push(Span::styled(
                                " 🤖",
                                Style::default().fg(Color::Cyan).bg(background),
                            ));
                        }
                    }
                    if selected {
                        spans.push(Span::styled(
                            " ".repeat(inner_width + usize::from(app.diff_horizontal)),
                            Style::default().bg(background),
                        ));
                    }
                    row_lines.push(Line::from(spans).style(Style::default().bg(background)));
                }
                row_lines
            })
            .collect()
    };
    let inner = Rect {
        x: area.x + 1,
        y: area.y + 1,
        width: area.width.saturating_sub(2),
        height: area.height.saturating_sub(2),
    };
    let total_lines = app
        .code_layout
        .as_ref()
        .map_or(app.diff_rows.len(), |layout| layout.total_lines);
    // The scrollbar owns the inner right column when the code
    // overflows; the text renders one column narrower (inside the
    // same border) so the bar never covers a character. The block
    // stays on the full area so the border does not move.
    let has_scrollbar = total_lines > app.code_viewport_height;
    let scroll = (
        app.diff_vertical,
        if app.wrap_mode.breaks() {
            0
        } else {
            app.diff_horizontal
        },
    );
    if has_scrollbar {
        let border = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(border_color));
        frame.render_widget(border, area);
        let code = Paragraph::new(lines).scroll(scroll);
        frame.render_widget(
            code,
            Rect {
                width: inner.width.saturating_sub(1),
                ..inner
            },
        );
    } else {
        let code = Paragraph::new(lines).block(block).scroll(scroll);
        frame.render_widget(code, area);
    }
    render_pane_scrollbar(
        frame,
        inner,
        usize::from(app.diff_vertical),
        total_lines,
        app.code_viewport_height,
        active,
    );
}

fn draw_selector(frame: &mut ratatui::Frame<'_>, selector: &PullRequestSelector, area: Rect) {
    let popup = modal_rect(area);
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan))
        .title(format!(" Pull requests · label: {} ", selector.label));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    let items = selector
        .items
        .iter()
        .map(|item| {
            let draft = if item.draft { " · draft" } else { "" };
            let labels = item
                .labels
                .iter()
                .map(|label| label.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let labels = if labels.is_empty() {
                "no labels".to_owned()
            } else {
                labels
            };
            ListItem::new(vec![
                Line::from(vec![
                    Span::styled(
                        format!("#{}", item.number),
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::raw("  "),
                    Span::styled(
                        item.title.clone(),
                        Style::default()
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD),
                    ),
                ]),
                Line::from(vec![
                    Span::raw("    "),
                    Span::styled(
                        item.author.clone(),
                        Style::default()
                            .fg(Color::LightCyan)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!(
                            " · {} · updated {}{} · labels: {}",
                            item.state, item.updated_at, draft, labels
                        ),
                        Style::default().fg(Color::Gray),
                    ),
                ]),
            ])
        })
        .collect::<Vec<_>>();
    let list = List::new(items).highlight_symbol("› ").highlight_style(
        Style::default()
            .fg(Color::Black)
            .bg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    );
    let mut state = ListState::default().with_selected(Some(selector.selected));
    frame.render_stateful_widget(list, inner, &mut state);
}

fn draw_profile_selector(
    frame: &mut ratatui::Frame<'_>,
    selector: &ProfileSelector,
    current: Option<&str>,
    area: Rect,
) {
    let popup = modal_rect(area);
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan))
        .title(" Configuration profile ");
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    let items = selector
        .entries
        .iter()
        .map(|(label, profile)| {
            let is_current = match (current, profile.as_deref()) {
                (Some(current), Some(profile)) => current == profile,
                (None, None) => true,
                _ => false,
            };
            let marker = if is_current { " ● " } else { "   " };
            Line::from(Span::styled(
                format!("{marker}{label}"),
                Style::default().fg(if is_current {
                    Color::Cyan
                } else {
                    Color::White
                }),
            ))
        })
        .collect::<Vec<_>>();
    let list = List::new(items).highlight_symbol("› ").highlight_style(
        Style::default()
            .fg(Color::Black)
            .bg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    );
    let mut state = ListState::default().with_selected(Some(selector.selected));
    frame.render_stateful_widget(list, inner, &mut state);
}

/// The `Ctrl+P` review-prompt window: a bordered box with a
/// single-line text field. The text scrolls horizontally to keep the
/// cursor visible; a footer line lists the window's keys. Returns the
/// terminal cell the text cursor blinks at, for `set_cursor_position`.
fn draw_prompt_input(frame: &mut ratatui::Frame<'_>, prompt: &PromptInput, area: Rect) -> Rect {
    let popup = modal_rect(area);
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan))
        .title(" Review prompt ");
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // explanation
            Constraint::Length(1), // blank
            Constraint::Length(1), // text field
            Constraint::Length(1), // blank
            Constraint::Length(1), // footer
            Constraint::Min(0),
        ])
        .split(inner);

    let explanation = Paragraph::new(
        "Extra instructions for the reviewing agents; empty reviews with \
         the standard prompts only.",
    )
    .style(Style::default().fg(Color::Gray));
    frame.render_widget(explanation, rows[0]);

    // Text field: a highlighted single-line strip, horizontally
    // scrolled so the cursor stays visible.
    let field = rows[2];
    frame.render_widget(Paragraph::new(" ".repeat(usize::from(field.width))), field);
    let visible_width = usize::from(field.width);
    let chars: Vec<char> = prompt.text.chars().collect();
    let (view_start, cursor_column) = prompt_view(&chars, prompt.cursor, visible_width);
    let visible: String = chars[view_start.min(chars.len())
        ..(view_start + visible_width.min(chars.len() - view_start.min(chars.len())))
            .max(view_start.min(chars.len()))]
        .iter()
        .collect();
    frame.render_widget(
        Paragraph::new(visible).style(
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
        field,
    );

    let footer =
        Paragraph::new("Enter start review · Esc cancel").style(Style::default().fg(Color::Gray));
    frame.render_widget(footer, rows[4]);

    Rect {
        x: field.x + cursor_column.min(field.width.saturating_sub(1)),
        y: field.y,
        width: 1,
        height: 1,
    }
}

/// Horizontal view of the text field: the first column to show and the
/// cursor's column within the field, keeping the cursor inside
/// `visible_width` columns.
fn prompt_view(chars: &[char], cursor: usize, visible_width: usize) -> (usize, u16) {
    let width = visible_width.max(1);
    let start = cursor.saturating_sub(width - 1).min(cursor);
    // A cursor at the very end needs room for the blinking block.
    let start = if cursor == chars.len() && cursor >= width {
        cursor + 1 - width
    } else {
        start
    };
    (start, (cursor - start) as u16)
}

fn draw_modal(frame: &mut ratatui::Frame<'_>, modal: &Modal, area: Rect) -> (usize, usize) {
    let popup = modal_rect(area);
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .borders(Borders::ALL)
        .style(Style::default().fg(Color::White).bg(MODAL_BACKGROUND))
        .border_style(Style::default().fg(Color::White))
        .title(format!(" {} ", modal.title));
    frame.render_widget(block.clone(), popup);
    let inner = block.inner(popup);
    let (body_lines, help_line) = modal_lines_split(modal);
    // Vertical layout: the scrollable message body, then the close
    // and buttons footer, then the pinned help line at the very
    // bottom (when the message carries one).
    let has_footer = modal.close_button || !modal.buttons.is_empty();
    let mut constraints = Vec::new();
    constraints.push(Constraint::Min(1));
    if has_footer {
        constraints.push(Constraint::Length(1));
    }
    if help_line.is_some() {
        constraints.push(Constraint::Length(1));
    }
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(inner);
    let message_area = rows[0];
    let mut region = 1;
    let footer_area = has_footer.then(|| {
        let area = rows[region];
        region += 1;
        area
    });
    let help_area = help_line.is_some().then(|| rows[region]);
    // The scrollbar owns the message area's last column when the
    // content overflows; text wraps one column narrower so the bar
    // never covers a character.
    let overflows = !modal.no_scroll
        && wrapped_line_count(&body_lines, usize::from(message_area.width))
            > usize::from(message_area.height);
    let text_width = if overflows {
        usize::from(message_area.width.saturating_sub(1))
    } else {
        usize::from(message_area.width)
    };
    // Clamp the scroll so the last content line stays visible:
    // scrolling past `content - viewport` would render a blank
    // window (keys only add to `scroll`, nothing bounds it).
    let content_lines = if modal.no_scroll {
        0
    } else {
        wrapped_line_count(&body_lines, text_width)
    };
    let max_scroll = content_lines.saturating_sub(usize::from(message_area.height));
    let scroll = (modal.scroll as usize).min(max_scroll) as u16;
    let text_area = Rect {
        width: text_width as u16,
        ..message_area
    };
    let message = Paragraph::new(body_lines)
        .style(Style::default().fg(Color::White).bg(MODAL_BACKGROUND))
        .wrap(Wrap { trim: false })
        .scroll((scroll, 0));
    frame.render_widget(message, text_area);
    if let (Some(help), Some(help_area)) = (&help_line, help_area) {
        let hint = Paragraph::new(help.as_str())
            .style(Style::default().fg(Color::White).bg(Color::DarkGray));
        frame.render_widget(hint, help_area);
    }
    // Overflow indicator: a scrollbar when the wrapped message is
    // taller than its area. `no_scroll` modals (review progress)
    // never scroll, so they never show one.
    if overflows {
        render_pane_scrollbar(
            frame,
            message_area,
            usize::from(scroll),
            content_lines,
            usize::from(message_area.height),
            false,
        );
    }
    if let Some(footer) = footer_area {
        if !modal.buttons.is_empty() {
            let line = Line::from(
                modal
                    .buttons
                    .iter()
                    .enumerate()
                    .map(|(index, button)| {
                        let focused = index == modal.button_selection;
                        Span::styled(
                            format!("[ {} ]", button.label),
                            Style::default()
                                .fg(if focused {
                                    Color::LightYellow
                                } else {
                                    Color::White
                                })
                                .bg(if focused {
                                    Color::Cyan
                                } else {
                                    MODAL_BACKGROUND
                                })
                                .add_modifier(Modifier::BOLD),
                        )
                    })
                    .collect::<Vec<_>>(),
            );
            // Two columns of breathing room from the modal's right
            // border so the buttons do not touch it.
            let padded = inset_right(footer, 2);
            let buttons = Paragraph::new(line)
                .alignment(Alignment::Right)
                .style(Style::default().bg(MODAL_BACKGROUND));
            frame.render_widget(buttons, padded);
        } else if modal.close_button {
            let padded = inset_right(footer, 2);
            let close = Paragraph::new("[Close]")
                .alignment(Alignment::Right)
                .style(Style::default().fg(Color::White).bg(MODAL_BACKGROUND));
            frame.render_widget(close, padded);
        }
    }
    (text_width, usize::from(message_area.height))
}

/// Modal background: light blue with bright white, non-bold text.
const MODAL_BACKGROUND: Color = Color::LightBlue;

/// The modal's body lines with the labels badge prepended.
fn modal_body_lines(modal: &Modal, body: &str) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    if !modal.labels.is_empty() {
        let mut badges: Vec<Span<'static>> = vec![Span::raw("Result: ")];
        badges.extend(
            modal
                .labels
                .iter()
                .map(|label| {
                    Span::styled(
                        format!(" {} ", label.name),
                        Style::default().fg(label.foreground).bg(label.background),
                    )
                })
                .collect::<Vec<_>>(),
        );
        lines.push(Line::from(badges));
        lines.push(Line::from(""));
    }
    lines.extend(body.lines().map(|line| Line::from(line.to_owned())));
    lines
}

/// The modal's message split into `(body, help)`: modals whose
/// message ends with a key-hint line (the findings list, failure
/// diagnostics) pin that line above the modal's own footer instead
/// of letting it scroll away with the text. The blank separator
/// before the hint is dropped too.
fn modal_lines_split(modal: &Modal) -> (Vec<Line<'static>>, Option<String>) {
    let is_help_line = |line: &str| line.starts_with("↑/↓ select") || line.starts_with("Esc close");
    let mut message_lines: Vec<&str> = modal.message.lines().collect();
    let mut help = None;
    if let Some(&last) = message_lines.last()
        && is_help_line(last)
    {
        help = Some(last.to_owned());
        message_lines.pop();
        if message_lines.last().is_some_and(|line| line.is_empty()) {
            message_lines.pop();
        }
    }
    (modal_body_lines(modal, &message_lines.join("\n")), help)
}

/// Number of rendered lines of modal text at `width`: each source
/// line wraps greedily on spaces (matching `Paragraph`'s
/// `Wrap { trim: false }`); empty lines count as one line.
fn wrapped_line_count(lines: &[Line<'static>], width: usize) -> usize {
    lines
        .iter()
        .map(|line| {
            let text: String = line
                .spans
                .iter()
                .flat_map(|span| span.content.chars())
                .collect();
            wrapped_line_count_str(&text, width)
        })
        .sum()
}

/// [`wrapped_line_count`] for one plain text line. Mirrors the
/// `Paragraph` `Wrap { trim: false }` rules: a word that would reach
/// the width (separator included) starts on a fresh line, a word
/// longer than the width hard-fills whole lines and its remainder
/// continues as an ordinary word, and an empty line counts as one.
pub(crate) fn wrapped_line_count_str(text: &str, width: usize) -> usize {
    if width == 0 {
        return 1;
    }
    let mut count = 1;
    let mut current = 0;
    for word in text.split(' ') {
        let word_width = unicode_width::UnicodeWidthStr::width(word);
        // A word that would reach the width flushes the line first
        // (ratatui flushes on `line + separator + word >= width`).
        if current > 0 && word_width < width && current + 1 + word_width >= width {
            count += 1;
            current = 0;
        }
        let mut remaining = word_width;
        while remaining > 0 {
            let separator = usize::from(current > 0);
            if current + separator >= width {
                count += 1;
                current = 0;
                continue;
            }
            let fits = (width - current - separator).min(remaining);
            current += separator + fits;
            remaining -= fits;
            if remaining > 0 {
                count += 1;
                current = 0;
            }
        }
    }
    count
}

fn draw_file_list(frame: &mut ratatui::Frame<'_>, app: &mut App, area: Rect) {
    let active = app.active_pane == Pane::Files;
    let border_color = if active { Color::Cyan } else { Color::DarkGray };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border_color))
        .title(format!(" Files changed ({}) ", app.files.len()));

    let items: Vec<ListItem<'_>> = if app.files.is_empty() {
        vec![ListItem::new("(no changed files)")]
    } else {
        app.files
            .iter()
            .map(|change| {
                let comment_marker = if pr_file_has_comment(app, change) {
                    " 💬"
                } else {
                    ""
                };
                let review_marker = if app.review.file_has_entries(&change.path) {
                    " 🤖"
                } else {
                    ""
                };
                ListItem::new(format!(
                    "{}  {}{comment_marker}{review_marker}",
                    change.code, change.path
                ))
            })
            .collect()
    };
    let list = List::new(items)
        .block(block)
        .highlight_symbol("› ")
        .highlight_style(
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        );
    let mut state = ListState::default().with_offset(app.files_offset);
    if !app.files.is_empty() {
        state.select(Some(app.selected_file));
    }
    frame.render_stateful_widget(list, area, &mut state);
    app.files_offset = state.offset();
    let inner = Rect {
        x: area.x + 1,
        y: area.y + 1,
        width: area.width.saturating_sub(2),
        height: area.height.saturating_sub(2),
    };
    let content = if app.files.is_empty() {
        0
    } else {
        app.files.len()
    };
    render_pane_scrollbar(
        frame,
        inner,
        app.files_offset,
        content,
        usize::from(inner.height),
        active,
    );
}

fn draw_patch(frame: &mut ratatui::Frame<'_>, app: &mut App, area: Rect) {
    let active = app.active_pane == Pane::Patch;
    let border_color = if active { Color::Cyan } else { Color::DarkGray };
    let path = app
        .files
        .get(app.selected_file)
        .map_or("(no file selected)", |file| file.path.as_str());
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border_color))
        .title(format!(" Patch · {path} "));
    let items: Vec<ListItem<'_>> = app
        .patch_lines
        .iter()
        .map(|line| {
            if line.commented {
                ListItem::new(Line::from(vec![
                    Span::raw(line.text.as_str()),
                    Span::styled(" 💬", Style::default().fg(Color::Yellow)),
                ]))
            } else if line.reviewed {
                ListItem::new(Line::from(vec![
                    Span::raw(line.text.as_str()),
                    Span::styled(" 🤖", Style::default().fg(Color::Cyan)),
                ]))
            } else {
                ListItem::new(line.text.as_str())
            }
        })
        .collect();
    let list = List::new(items)
        .block(block)
        .highlight_symbol("› ")
        .highlight_style(
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        );
    let mut state = ListState::default().with_offset(app.patch_offset);
    if app
        .patch_lines
        .get(app.selected_patch)
        .is_some_and(|line| line.source_row.is_some())
    {
        state.select(Some(app.selected_patch));
    }
    frame.render_stateful_widget(list, area, &mut state);
    app.patch_offset = state.offset();
    let inner = Rect {
        x: area.x + 1,
        y: area.y + 1,
        width: area.width.saturating_sub(2),
        height: area.height.saturating_sub(2),
    };
    render_pane_scrollbar(
        frame,
        inner,
        app.patch_offset,
        app.patch_lines.len(),
        usize::from(inner.height),
        active,
    );
}

struct TerminalSession;

impl Drop for TerminalSession {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let mut stdout = io::stdout();
        let _ = execute!(
            stdout,
            DisableMouseCapture,
            LeaveAlternateScreen,
            crossterm::cursor::Show
        );
    }
}

fn run(repo: &Repository, launch: &LaunchOptions) -> Result<()> {
    let (_, height) = crossterm::terminal::size().context("could not determine terminal size")?;
    if height < MIN_TERMINAL_HEIGHT {
        bail!(
            "terminal is too small ({height} rows); taba needs at least {MIN_TERMINAL_HEIGHT} rows"
        );
    }

    let mut app = App::new(repo, None, launch)?;
    if let Some(path) = &launch.import_report {
        app.import_report(path)?;
    }
    match launch.pr_spec.clone() {
        Some(PrLaunch {
            provider,
            spec,
            number: Some(number),
            ..
        }) => {
            let pr_spec = PrSpec {
                provider: provider.clone(),
                owner: spec.owner,
                repository: spec.repository,
                number,
            };
            app.pr = Some(fetch_pr_data(&pr_spec, provider.token().as_deref())?);
            app.rebuild_entries(repo)?;
            app.restore_cached_review(repo);
        }
        Some(PrLaunch {
            provider,
            spec,
            label: Some(label),
            ..
        }) => {
            let items = fetch_pull_requests_by_label(
                &provider,
                &spec,
                &label,
                provider.token().as_deref(),
            )?;
            if !items.is_empty() {
                app.open_selector(spec, label, items);
            }
        }
        _ => {}
    }
    // `--review` starts the review right away for every target except
    // `--label`, where the pull request is picked in the selector
    // first (the review then starts on selection).
    if launch.auto_review
        && !matches!(
            launch.pr_spec.as_ref(),
            Some(PrLaunch { label: Some(_), .. }) // --label: waits for the selector
        )
    {
        app.start_review(repo);
    }

    enable_raw_mode().context("could not enable raw terminal mode")?;
    let _session = TerminalSession;
    let mut stdout: Stdout = io::stdout();
    execute!(
        stdout,
        EnterAlternateScreen,
        crossterm::cursor::Hide,
        EnableMouseCapture
    )
    .context("could not enter alternate screen")?;

    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend).context("could not initialize terminal")?;
    loop {
        app.poll_highlighting();
        app.poll_review();
        app.poll_worktree(repo);
        terminal.draw(|frame| draw(frame, &mut app))?;

        if event::poll(Duration::from_millis(100))? {
            match event::read()? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    if key.code == KeyCode::Char('c')
                        && key.modifiers.contains(KeyModifiers::CONTROL)
                    {
                        break;
                    }
                    if key.code == KeyCode::Char('r')
                        && key.modifiers.contains(KeyModifiers::CONTROL)
                        && app.selector.is_none()
                        && app.prompt_input.is_none()
                    {
                        app.toggle_review(repo);
                        continue;
                    }
                    // Ctrl+P opens the review-prompt window: the user
                    // types extra instructions for the reviewing agents,
                    // then Enter starts the review with them.
                    if key.code == KeyCode::Char('p')
                        && key.modifiers.contains(KeyModifiers::CONTROL)
                        && app.selector.is_none()
                    {
                        app.open_prompt_input();
                        continue;
                    }
                    // `P` opens the profile selector from anywhere,
                    // including while other modals are open.
                    if key.code == KeyCode::Char('P')
                        && app.selector.is_none()
                        && app.profile_selector.is_none()
                        && app.prompt_input.is_none()
                    {
                        app.open_profile_selector();
                        continue;
                    }
                    // `m` toggles mouse capture: with capture off, the
                    // terminal's native text selection (drag to select,
                    // copy) works over the whole screen.
                    if key.code == KeyCode::Char('m') && app.selector.is_none() {
                        app.mouse_capture = !app.mouse_capture;
                        let mut stdout = io::stdout();
                        if app.mouse_capture {
                            let _ = execute!(stdout, EnableMouseCapture);
                        } else {
                            let _ = execute!(stdout, DisableMouseCapture);
                        }
                        continue;
                    }
                    let code = if key.code == KeyCode::Tab
                        && key.modifiers.contains(KeyModifiers::SHIFT)
                    {
                        KeyCode::BackTab
                    } else {
                        key.code
                    };
                    if app.handle_key(code, repo)? {
                        break;
                    }
                }
                Event::Mouse(mouse) => {
                    let size = terminal.size()?;
                    if size.height >= MIN_TERMINAL_HEIGHT {
                        let areas = ui_areas(
                            Rect::new(0, 0, size.width, size.height),
                            pr_header_height(&app),
                        );
                        app.handle_mouse(mouse, &areas, repo)?;
                    }
                }
                _ => {}
            }
        }
    }
    drop(_session);
    if launch.stats
        && let Some(stats) = app.review.stats.take()
    {
        eprintln!("{}", stats.render());
    }
    Ok(())
}

fn main() -> Result<()> {
    cli::dispatch()
}

#[cfg(test)]
mod tests;
