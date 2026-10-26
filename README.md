# code-reviewer

A small terminal UI for browsing a Git repository's current changes and commit history.

## Run

```sh
cargo run --bin code-reviewer -- <REPOSITORY_PATH>
cargo run --bin code-reviewer -- --help
```

`REPOSITORY_PATH` is required and may be absolute or relative to the current directory. Starting without a path prints usage. `-h` and `--help` display the available options.

The upper pane always starts with `UNSTAGED` and `STAGED`, followed by commits from newest to oldest. The lower pane shows the selected commit's full message, or a changed-file summary for either working-tree entry.

## Keys

- `Tab`: switch focus between panes
- `↑` / `↓`: move through commits, or scroll the message pane
- `←` / `→`: horizontal scroll in the message pane
- `Page Up` / `Page Down`: scroll the message pane by ten lines
- `Home` / `End`: select the first / last commit entry
- `q` or `Esc`: quit
