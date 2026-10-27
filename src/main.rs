use std::{
    env, fs,
    io::{self, ErrorKind, Stdout},
    path::{Path, PathBuf},
    sync::LazyLock,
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
    widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap},
};
use similar::{ChangeTag, TextDiff};
use syntect::{easy::HighlightLines, highlighting::ThemeSet, parsing::SyntaxSet};

#[derive(Clone, Copy)]
enum ChangeGroup {
    Unstaged,
    Staged,
}

#[derive(Clone)]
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
    modified_number: Option<usize>,
    modified_text: String,
    modified_changed: bool,
    modified_tokens: Vec<CodeToken>,
}

#[derive(Clone)]
struct CodeToken {
    text: String,
    color: Color,
}

static SYNTAX_SET: LazyLock<SyntaxSet> = LazyLock::new(SyntaxSet::load_defaults_newlines);
static THEME_SET: LazyLock<ThemeSet> = LazyLock::new(ThemeSet::load_defaults);

struct FileVersions {
    original: Option<Vec<u8>>,
    modified: Option<Vec<u8>>,
}

struct PatchLine {
    text: String,
    source_row: Option<usize>,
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
    rendering: bool,
    close_button: bool,
}

struct App {
    entries: Vec<Entry>,
    selected: usize,
    files: Vec<Change>,
    selected_file: usize,
    patch_lines: Vec<PatchLine>,
    selected_patch: usize,
    modal: Option<Modal>,
    comparison_pending: bool,
    history_offset: usize,
    files_offset: usize,
    patch_offset: usize,
    last_commit_click: Option<(usize, u16, u16, Instant)>,
    diff_rows: Vec<AlignedRow>,
    original_note: Option<String>,
    modified_note: Option<String>,
    active_pane: Pane,
    selected_code_row: usize,
    code_viewport_height: usize,
    diff_vertical: u16,
    diff_horizontal: u16,
}

#[derive(Clone, Copy)]
struct UiAreas {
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

impl App {
    fn new(repo: &Repository) -> Result<Self> {
        let (unstaged, staged) = load_worktree_changes(repo)?;
        let files = unstaged.clone();
        let mut entries = vec![
            Entry {
                label: "UNSTAGED".to_owned(),
                kind: EntryKind::Unstaged(unstaged),
            },
            Entry {
                label: "STAGED".to_owned(),
                kind: EntryKind::Staged(staged),
            },
        ];

        if let Ok(head) = repo.head()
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
            files,
            selected_file: 0,
            patch_lines: Vec::new(),
            selected_patch: 0,
            modal: None,
            comparison_pending: false,
            history_offset: 0,
            files_offset: 0,
            patch_offset: 0,
            last_commit_click: None,
            diff_rows: Vec::new(),
            original_note: None,
            modified_note: None,
            active_pane: Pane::Files,
            selected_code_row: 0,
            code_viewport_height: 5,
            diff_vertical: 0,
            diff_horizontal: 0,
        };
        app.refresh_comparison(repo)?;
        Ok(app)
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
        self.modal = Some(Modal {
            title,
            message: self.message(),
            scroll: 0,
            rendering: false,
            close_button: matches!(&self.selected_entry().kind, EntryKind::Commit { .. }),
        });
    }

    fn schedule_comparison_render(&mut self) {
        self.comparison_pending = true;
        self.modal = Some(Modal {
            title: "Rendering".to_owned(),
            message: "Rendering".to_owned(),
            scroll: 0,
            rendering: true,
            close_button: false,
        });
    }

    fn finish_comparison_render(&mut self) {
        self.comparison_pending = false;
        if self.modal.as_ref().is_some_and(|modal| modal.rendering) {
            self.modal = None;
        }
        if let Some((index, x, y, _)) = self.last_commit_click {
            self.last_commit_click = Some((index, x, y, Instant::now()));
        }
    }

    fn refresh_files(&mut self, repo: &Repository) -> Result<()> {
        self.files = match &self.selected_entry().kind {
            EntryKind::Unstaged(changes) | EntryKind::Staged(changes) => changes.clone(),
            EntryKind::Commit { id, .. } => load_commit_files(repo, id)?,
        };
        self.selected_file = 0;
        self.files_offset = 0;
        self.patch_offset = 0;
        self.selected_code_row = 0;
        self.diff_vertical = 0;
        self.diff_horizontal = 0;
        self.schedule_comparison_render();
        Ok(())
    }

    fn refresh_comparison(&mut self, repo: &Repository) -> Result<()> {
        let versions = self.file_versions(repo)?;
        let Some(FileVersions { original, modified }) = versions else {
            self.diff_rows.clear();
            self.original_note = Some("Select a changed file to review.".to_owned());
            self.modified_note = self.original_note.clone();
            self.patch_lines = vec![PatchLine {
                text: "No patch available for this file.".to_owned(),
                source_row: None,
            }];
            self.selected_patch = 0;
            self.patch_offset = 0;
            self.selected_code_row = 0;
            self.update_code_scroll();
            self.finish_comparison_render();
            return Ok(());
        };

        let (original_text, original_note) = content_for_review(original);
        let (modified_text, modified_note) = content_for_review(modified);
        self.diff_rows = align_file_lines(&original_text, &modified_text);
        if let Some(path) = self
            .files
            .get(self.selected_file)
            .map(|file| file.repo_path.clone())
        {
            highlight_aligned_rows(&mut self.diff_rows, &path);
        }
        self.patch_lines = if original_note
            .as_deref()
            .is_some_and(|note| note.starts_with("[binary file:"))
            || modified_note
                .as_deref()
                .is_some_and(|note| note.starts_with("[binary file:"))
        {
            vec![PatchLine {
                text: "Binary file patch; line statistics unavailable.".to_owned(),
                source_row: None,
            }]
        } else {
            build_patch_summary(&self.diff_rows)
        };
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
        self.finish_comparison_render();
        Ok(())
    }

    fn file_versions(&self, repo: &Repository) -> Result<Option<FileVersions>> {
        let Some(file) = self.files.get(self.selected_file) else {
            return Ok(None);
        };
        let path = &file.repo_path;

        let versions = match &self.selected_entry().kind {
            EntryKind::Commit { id, .. } => {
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

    fn move_file_selection(&mut self, offset: isize) {
        if self.files.is_empty() {
            self.selected_file = 0;
            return;
        }
        let next = (self.selected_file as isize)
            .saturating_add(offset)
            .clamp(0, self.files.len().saturating_sub(1) as isize) as usize;
        if next != self.selected_file {
            self.selected_file = next;
            self.diff_vertical = 0;
            self.diff_horizontal = 0;
            self.schedule_comparison_render();
        }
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
        let max_scroll = self
            .diff_rows
            .len()
            .saturating_sub(self.code_viewport_height.max(1));
        let desired_scroll = self.selected_code_row.saturating_sub(2).min(max_scroll);
        self.diff_vertical = desired_scroll.min(u16::MAX as usize) as u16;
    }

    fn handle_key(&mut self, code: KeyCode, repo: &Repository) -> Result<bool> {
        if self.modal.is_some() {
            if self.modal.as_ref().is_some_and(|modal| modal.rendering) {
                return Ok(false);
            }
            match code {
                KeyCode::Esc => self.modal = None,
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

        match code {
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
                Pane::Files => self.move_file_selection(-1),
                Pane::Patch => self.move_patch_selection(-1),
                Pane::Code => self.move_code_selection(-1),
            },
            KeyCode::Down => match self.active_pane {
                Pane::Commits => self.move_selection(1, repo)?,
                Pane::Files => self.move_file_selection(1),
                Pane::Patch => self.move_patch_selection(1),
                Pane::Code => self.move_code_selection(1),
            },
            KeyCode::Left if self.active_pane == Pane::Code => {
                self.diff_horizontal = self.diff_horizontal.saturating_sub(1);
            }
            KeyCode::Right if self.active_pane == Pane::Code => {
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
                self.move_file_selection(isize::MIN);
            }
            KeyCode::End if self.active_pane == Pane::Files => {
                self.move_file_selection(isize::MAX);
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

        if let Some(modal) = &mut self.modal {
            if modal.rendering {
                return Ok(());
            }
            if matches!(
                mouse.kind,
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
            ) && point_in(modal_rect(areas.content), x, y)
            {
                modal.scroll = match mouse.kind {
                    MouseEventKind::ScrollUp => modal.scroll.saturating_sub(1),
                    MouseEventKind::ScrollDown => modal.scroll.saturating_add(1),
                    _ => modal.scroll,
                };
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
                self.move_file_selection(-1);
            }
            MouseEventKind::ScrollDown if point_in(areas.files, x, y) => {
                self.active_pane = Pane::Files;
                self.move_file_selection(1);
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
                        self.schedule_comparison_render();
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
                        let row = usize::from(self.diff_vertical) + row_in_view;
                        self.select_code_row_from_mouse(row, row_in_view);
                    }
                }
            }
            _ => {}
        }
        Ok(())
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

fn load_commit_files(repo: &Repository, id: &str) -> Result<Vec<Change>> {
    let oid = Oid::from_str(id).with_context(|| format!("invalid commit id: {id}"))?;
    let commit = repo
        .find_commit(oid)
        .with_context(|| format!("could not read commit {id}"))?;
    let tree = commit.tree()?;
    let parent_tree = if commit.parent_count() > 0 {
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
                    modified_number: Some(modified_number),
                    modified_text: text,
                    modified_changed: false,
                    modified_tokens: Vec::new(),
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

fn highlight_aligned_rows(rows: &mut [AlignedRow], path: &Path) {
    let original_lines: Vec<String> = rows
        .iter()
        .filter(|row| row.original_number.is_some())
        .map(|row| row.original_text.clone())
        .collect();
    let modified_lines: Vec<String> = rows
        .iter()
        .filter(|row| row.modified_number.is_some())
        .map(|row| row.modified_text.clone())
        .collect();
    let original_tokens = highlight_source_lines(path, &original_lines);
    let modified_tokens = highlight_source_lines(path, &modified_lines);

    let (mut original_index, mut modified_index) = (0, 0);
    for row in rows {
        if row.original_number.is_some() {
            row.original_tokens = original_tokens[original_index].clone();
            original_index += 1;
        }
        if row.modified_number.is_some() {
            row.modified_tokens = modified_tokens[modified_index].clone();
            modified_index += 1;
        }
    }
}

fn highlight_source_lines(path: &Path, lines: &[String]) -> Vec<Vec<CodeToken>> {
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

    lines
        .iter()
        .map(|line| {
            let source = format!("{line}\n");
            match highlighter.highlight_line(&source, syntax_set) {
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
            }
        })
        .collect()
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
            modified_number: modified.map(|line| line.number),
            modified_text: modified.map_or_else(String::new, |line| line.text.clone()),
            modified_changed: modified.is_some(),
            modified_tokens: Vec::new(),
        });
    }
    deleted.clear();
    inserted.clear();
}

fn build_patch_summary(rows: &[AlignedRow]) -> Vec<PatchLine> {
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
        summary.push(PatchLine {
            text: format!("@@ -{old_range} +{new_range} @@"),
            source_row: Some(first),
        });
    }

    if changed_rows.is_empty() {
        summary.push(PatchLine {
            text: "No line changes.".to_owned(),
            source_row: None,
        });
    }
    summary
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

fn ui_areas(area: Rect) -> UiAreas {
    let regions = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(area);
    let heights = allocate_pane_heights(regions[0].height);
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(heights[0]),
            Constraint::Length(heights[1]),
            Constraint::Length(heights[2]),
        ])
        .split(regions[0]);
    let file_patch = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(rows[1]);
    let code = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(rows[2]);

    UiAreas {
        content: regions[0],
        status: regions[1],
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
    Some(Rect {
        x: button_row.x + button_row.width.saturating_sub(7),
        y: button_row.y,
        width: 7.min(button_row.width),
        height: 1,
    })
}

fn draw(frame: &mut ratatui::Frame<'_>, app: &mut App) {
    if frame.area().height < MIN_TERMINAL_HEIGHT {
        let area = frame.area();
        let warning = Paragraph::new(format!(
            "Resize terminal to at least {MIN_TERMINAL_HEIGHT} lines to show all panes."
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
    let areas = ui_areas(frame.area());
    let viewport_height = usize::from(areas.original.height.saturating_sub(2)).max(1);
    if app.code_viewport_height != viewport_height {
        app.code_viewport_height = viewport_height;
        app.update_code_scroll();
    }

    draw_history(frame, app, areas.commits);
    draw_file_list(frame, app, areas.files);
    draw_patch(frame, app, areas.patch);
    draw_code_pane(frame, app, areas.original, true);
    draw_code_pane(frame, app, areas.modified, false);
    if let Some(modal) = &app.modal {
        draw_modal(frame, modal, areas.content);
    }
    draw_status_line(frame, app, areas.status);
}

fn draw_status_line(frame: &mut ratatui::Frame<'_>, app: &App, area: Rect) {
    let text = if let Some(modal) = &app.modal {
        if modal.rendering {
            "Rendering syntax highlighting..."
        } else {
            "↑/↓ scroll · Page Up/Down page · Esc dismiss · Ctrl+C quit"
        }
    } else {
        match app.active_pane {
            Pane::Commits => {
                "↑/↓ select commit · Enter show details · Tab next · Shift+Tab previous · q/Esc quit"
            }
            Pane::Files => {
                "↑/↓ select file · Home/End first/last · Tab next · Shift+Tab previous · q/Esc quit"
            }
            Pane::Patch => {
                "↑/↓ select hunk and jump · Page Up/Down ±5 hunks · Enter review · Tab next · Shift+Tab previous · q/Esc quit"
            }
            Pane::Code => {
                "↑/↓ move line · click to select · wheel moves both views · ←/→ horizontal · Page Up/Down page · Tab next · Shift+Tab previous · q/Esc quit"
            }
        }
    };
    let status = Paragraph::new(text).style(Style::default().fg(Color::White).bg(Color::DarkGray));
    frame.render_widget(status, area);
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
        vec![Line::from(note.unwrap_or("(empty file)").to_owned())]
    } else {
        app.diff_rows
            .iter()
            .enumerate()
            .map(|(row_index, row)| {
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
                let mut spans = vec![
                    Span::styled(number, Style::default().fg(Color::DarkGray).bg(background)),
                    Span::styled(" │ ", Style::default().fg(Color::DarkGray).bg(background)),
                ];
                if tokens.is_empty() && !text.is_empty() {
                    spans.push(Span::styled(
                        text.to_owned(),
                        Style::default().fg(Color::White).bg(background),
                    ));
                } else {
                    spans.extend(tokens.iter().map(|token| {
                        Span::styled(
                            token.text.clone(),
                            Style::default().fg(token.color).bg(background),
                        )
                    }));
                }
                if selected {
                    spans.push(Span::styled(
                        " ".repeat(
                            usize::from(area.width.saturating_sub(2))
                                + usize::from(app.diff_horizontal),
                        ),
                        Style::default().bg(background),
                    ));
                }
                Line::from(spans).style(Style::default().bg(background))
            })
            .collect()
    };
    let code = Paragraph::new(lines)
        .block(block)
        .scroll((app.diff_vertical, app.diff_horizontal));
    frame.render_widget(code, area);
}

fn draw_modal(frame: &mut ratatui::Frame<'_>, modal: &Modal, area: Rect) {
    let popup = modal_rect(area);
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .borders(Borders::ALL)
        .style(Style::default().fg(Color::White).bg(Color::Rgb(20, 20, 20)))
        .border_style(Style::default().fg(Color::Cyan))
        .title(format!(" {} ", modal.title));
    frame.render_widget(block.clone(), popup);
    let inner = block.inner(popup);
    let (message_area, close_area) = if modal.close_button {
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(1), Constraint::Length(1)])
            .split(inner);
        (rows[0], Some(rows[1]))
    } else {
        (inner, None)
    };
    let message = Paragraph::new(modal.message.as_str())
        .style(Style::default().fg(Color::White).bg(Color::Rgb(20, 20, 20)))
        .wrap(Wrap { trim: false })
        .scroll((modal.scroll, 0));
    frame.render_widget(message, message_area);
    if let Some(close_area) = close_area {
        let close = Paragraph::new("[Close]")
            .alignment(Alignment::Right)
            .style(Style::default().fg(Color::White).bg(Color::Rgb(20, 20, 20)));
        frame.render_widget(close, close_area);
    }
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
            .map(|change| ListItem::new(format!("{}  {}", change.code, change.path)))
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
        .map(|line| ListItem::new(line.text.as_str()))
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

fn run(repo: &Repository) -> Result<()> {
    let (_, height) = crossterm::terminal::size().context("could not determine terminal size")?;
    if height < MIN_TERMINAL_HEIGHT {
        bail!(
            "terminal is too small ({height} rows); code-reviewer needs at least {MIN_TERMINAL_HEIGHT} rows"
        );
    }

    let mut app = App::new(repo)?;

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
        terminal.draw(|frame| draw(frame, &mut app))?;
        if app.comparison_pending {
            app.refresh_comparison(repo)?;
            continue;
        }

        if event::poll(Duration::from_millis(100))? {
            match event::read()? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    if key.code == KeyCode::Char('c')
                        && key.modifiers.contains(KeyModifiers::CONTROL)
                    {
                        break;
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
                        let areas = ui_areas(Rect::new(0, 0, size.width, size.height));
                        app.handle_mouse(mouse, &areas, repo)?;
                    }
                }
                _ => {}
            }
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    let mut args = env::args_os().skip(1);
    let Some(first_arg) = args.next() else {
        print_usage_and_exit();
    };

    if matches!(first_arg.to_str(), Some("-h" | "--help")) {
        print!(
            r#"Usage: code-reviewer <REPOSITORY_PATH>
       code-reviewer [-h | --help]
Browse a Git repository's commits and working-tree changes.

Arguments:
  <REPOSITORY_PATH>  Repository directory (absolute or relative)

Options:
  -h, --help         Print this help screen
  --                 End options; useful for paths starting with '-'
"#
        );
        return Ok(());
    }

    let repo_arg = if first_arg.to_str() == Some("--") {
        let Some(repo_arg) = args.next() else {
            print_usage_and_exit();
        };
        repo_arg
    } else {
        if first_arg.to_string_lossy().starts_with('-') {
            bail!(
                "unknown option: {}\nRun 'code-reviewer --help' for available options.",
                first_arg.to_string_lossy()
            );
        }
        first_arg
    };
    let repo_path = PathBuf::from(repo_arg);
    if args.next().is_some() {
        bail!("expected exactly one repository path\nRun 'code-reviewer --help' for details.");
    }
    if !repo_path.is_dir() {
        bail!(
            "repository path is not a directory: {}",
            repo_path.display()
        );
    }

    let repo = Repository::discover(&repo_path)
        .with_context(|| format!("no Git repository found at {}", repo_path.display()))?;
    run(&repo)
}

fn print_usage_and_exit() -> ! {
    eprintln!("Usage: code-reviewer <REPOSITORY_PATH>");
    eprintln!("       code-reviewer [-h | --help]");
    std::process::exit(2);
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::PathBuf,
        time::{SystemTime, UNIX_EPOCH},
    };

    use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use git2::{Repository, Signature};

    use super::{
        App, EntryKind, MIN_TERMINAL_HEIGHT, Pane, Rect, modal_close_rect, sanitize_terminal_text,
        ui_areas,
    };

    struct TempDirectory(PathBuf);

    impl TempDirectory {
        fn new() -> Self {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path =
                std::env::temp_dir().join(format!("code-reviewer-{}-{unique}", std::process::id()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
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
    fn panes_keep_five_content_rows_at_supported_terminal_heights() {
        for height in MIN_TERMINAL_HEIGHT..80 {
            let areas = ui_areas(Rect::new(0, 0, 120, height));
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

        let mut app = App::new(&repo).unwrap();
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
        assert!(app.modal.as_ref().unwrap().rendering);
        app.refresh_comparison(&repo).unwrap();
        assert!(app.modal.is_none());
        assert!(app.message().contains("staged.txt"));
        assert_eq!(app.files.len(), 1);
        assert_eq!(app.files[0].path, "staged.txt");
        app.move_selection(1, &repo).unwrap();
        app.refresh_comparison(&repo).unwrap();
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
        app.refresh_comparison(&repo).unwrap();
        assert!(app.message().contains("Initial commit"));
        assert!(app.message().contains("Commit body"));
        assert_eq!(app.files.len(), 1);
        assert_eq!(app.files[0].path, "tracked.txt");
        assert_eq!(app.files[0].code, 'A');

        let areas = ui_areas(Rect::new(0, 0, 120, 120));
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
        app.refresh_comparison(&repo).unwrap();
        let file_click = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: areas.files.x + 1,
            row: areas.files.y + 2,
            modifiers: KeyModifiers::NONE,
        };
        app.handle_mouse(file_click, &areas, &repo).unwrap();
        assert_eq!(app.selected_file, 1);
        assert!(app.modal.as_ref().unwrap().rendering);
        app.refresh_comparison(&repo).unwrap();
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
        app.refresh_comparison(&repo).unwrap();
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
    }
}
