use std::{
    env,
    io::{self, Stdout},
    path::PathBuf,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use git2::{Repository, Sort, Status, StatusOptions};
use ratatui::{
    Terminal,
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::Line,
    widgets::{Block, Borders, List, ListItem, ListState, Paragraph},
};

#[derive(Clone, Copy)]
enum ChangeGroup {
    Unstaged,
    Staged,
}

struct Change {
    code: char,
    path: String,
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pane {
    Commits,
    Message,
}

struct App {
    entries: Vec<Entry>,
    selected: usize,
    active_pane: Pane,
    message_vertical: u16,
    message_horizontal: u16,
}

impl App {
    fn new(repo: &Repository) -> Result<Self> {
        let (unstaged, staged) = load_worktree_changes(repo)?;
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

        Ok(Self {
            entries,
            selected: 0,
            active_pane: Pane::Commits,
            message_vertical: 0,
            message_horizontal: 0,
        })
    }

    fn selected_entry(&self) -> &Entry {
        &self.entries[self.selected]
    }

    fn message(&self) -> String {
        match &self.selected_entry().kind {
            EntryKind::Commit { id, message } => {
                format!("Commit {id}\n\n{message}")
            }
            EntryKind::Unstaged(changes) => change_details("UNSTAGED", changes),
            EntryKind::Staged(changes) => change_details("STAGED", changes),
        }
    }

    fn move_selection(&mut self, offset: isize) {
        let next = (self.selected as isize)
            .saturating_add(offset)
            .clamp(0, self.entries.len().saturating_sub(1) as isize) as usize;
        if next != self.selected {
            self.selected = next;
            self.message_vertical = 0;
            self.message_horizontal = 0;
        }
    }

    fn handle_key(&mut self, code: KeyCode) -> bool {
        match code {
            KeyCode::Char('q') | KeyCode::Esc => return true,
            KeyCode::Tab => {
                self.active_pane = match self.active_pane {
                    Pane::Commits => Pane::Message,
                    Pane::Message => Pane::Commits,
                };
            }
            KeyCode::Up => match self.active_pane {
                Pane::Commits => self.move_selection(-1),
                Pane::Message => self.message_vertical = self.message_vertical.saturating_sub(1),
            },
            KeyCode::Down => match self.active_pane {
                Pane::Commits => self.move_selection(1),
                Pane::Message => self.message_vertical = self.message_vertical.saturating_add(1),
            },
            KeyCode::Left if self.active_pane == Pane::Message => {
                self.message_horizontal = self.message_horizontal.saturating_sub(1);
            }
            KeyCode::Right if self.active_pane == Pane::Message => {
                self.message_horizontal = self.message_horizontal.saturating_add(1);
            }
            KeyCode::PageUp if self.active_pane == Pane::Message => {
                self.message_vertical = self.message_vertical.saturating_sub(10);
            }
            KeyCode::PageDown if self.active_pane == Pane::Message => {
                self.message_vertical = self.message_vertical.saturating_add(10);
            }
            KeyCode::Home if self.active_pane == Pane::Commits => self.move_selection(isize::MIN),
            KeyCode::End if self.active_pane == Pane::Commits => self.move_selection(isize::MAX),
            _ => {}
        }
        false
    }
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
        let path = sanitize_terminal_text(entry.path().unwrap_or("<non-UTF-8 path>"));
        let conflicted = status.contains(Status::CONFLICTED);

        if conflicted || has_index_change(status) {
            staged.push(Change {
                code: change_code(status, ChangeGroup::Staged),
                path: path.clone(),
            });
        }
        if conflicted || has_worktree_change(status) {
            unstaged.push(Change {
                code: change_code(status, ChangeGroup::Unstaged),
                path,
            });
        }
    }

    unstaged.sort_by(|left, right| left.path.cmp(&right.path));
    staged.sort_by(|left, right| left.path.cmp(&right.path));
    Ok((unstaged, staged))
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

fn draw(frame: &mut ratatui::Frame<'_>, app: &App) {
    let areas = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(58), Constraint::Percentage(42)])
        .split(frame.area());

    draw_history(frame, app, areas[0]);
    draw_message(frame, app, areas[1]);
}

fn draw_history(frame: &mut ratatui::Frame<'_>, app: &App, area: Rect) {
    let active = app.active_pane == Pane::Commits;
    let border_color = if active { Color::Cyan } else { Color::DarkGray };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border_color))
        .title(" Commits — ↑/↓ select · Tab switch · q quit ");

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
    let mut state = ListState::default();
    state.select(Some(app.selected));
    frame.render_stateful_widget(list, area, &mut state);
}

fn draw_message(frame: &mut ratatui::Frame<'_>, app: &App, area: Rect) {
    let active = app.active_pane == Pane::Message;
    let border_color = if active { Color::Cyan } else { Color::DarkGray };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border_color))
        .title(" Commit message — arrows scroll · Tab switch ");
    let message = Paragraph::new(app.message())
        .block(block)
        .scroll((app.message_vertical, app.message_horizontal));
    frame.render_widget(message, area);
}

struct TerminalSession;

impl Drop for TerminalSession {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let mut stdout = io::stdout();
        let _ = execute!(stdout, LeaveAlternateScreen, crossterm::cursor::Show);
    }
}

fn run(repo: &Repository) -> Result<()> {
    let mut app = App::new(repo)?;

    enable_raw_mode().context("could not enable raw terminal mode")?;
    let _session = TerminalSession;
    let mut stdout: Stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, crossterm::cursor::Hide)
        .context("could not enter alternate screen")?;

    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend).context("could not initialize terminal")?;
    loop {
        terminal.draw(|frame| draw(frame, &app))?;

        if event::poll(Duration::from_millis(100))?
            && let Event::Key(key) = event::read()?
            && key.kind != KeyEventKind::Release
        {
            if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
                break;
            }
            if app.handle_key(key.code) {
                break;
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

    use git2::{Repository, Signature};

    use super::{App, EntryKind, sanitize_terminal_text};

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
    fn worktree_entries_precede_history_and_selection_updates_details() {
        let temp = TempDirectory::new();
        let repo = Repository::init(&temp.0).unwrap();

        fs::write(temp.0.join("tracked.txt"), "before\n").unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(std::path::Path::new("tracked.txt")).unwrap();
        index.write().unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        let signature = Signature::now("TUI Test", "tui@example.com").unwrap();
        repo.commit(
            Some("HEAD"),
            &signature,
            &signature,
            "Initial commit\n\nCommit body",
            &tree,
            &[],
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
        assert_eq!(app.entries.len(), 3);

        let EntryKind::Unstaged(changes) = &app.entries[0].kind else {
            panic!("first entry should represent unstaged changes");
        };
        assert_eq!(changes.len(), 2);
        assert!(app.message().contains("tracked.txt"));
        assert!(app.message().contains("untracked.txt"));

        app.move_selection(1);
        assert!(app.message().contains("staged.txt"));
        app.move_selection(1);
        assert!(app.message().contains("Initial commit"));
        assert!(app.message().contains("Commit body"));
    }
}
