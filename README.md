# code-reviewer

A small terminal UI for browsing a Git repository's current changes and commit history.

## Run

```sh
cargo run --bin code-reviewer -- <REPOSITORY_PATH>
cargo run --bin code-reviewer -- --repo OWNER/REPO --pr NUM <REPOSITORY_PATH>
cargo run --bin code-reviewer -- --repo OWNER/REPO --label LABEL <REPOSITORY_PATH>
cargo run --bin code-reviewer -- --help
```

`REPOSITORY_PATH` is required and may be absolute or relative to the current directory. Starting without a path prints usage. `-h` and `--help` display the available options.

`--repo OWNER/REPO --pr NUM` loads public pull-request commits, files, patches, labels, review comments, and base/head file contents from GitHub without authentication or external commands. In PR mode a bordered information pane titled "AI Assisted Review" sits above the other panes (light gray frame and title, never focusable) showing the PR title, author, creation date, labels, and URL in bright text colors; the URL line is clickable. `--repo OWNER/REPO --label LABEL` displays a selector of open pull requests with a case-insensitive matching label; selecting one starts PR review, while cancelling starts regular repository review. Adding `--review` to a `--pr` run starts an AI code review of the pull request as soon as its data is loaded. In PR mode the commit list shows PR commits instead of local history, with each commit's review-comment count; `UNSTAGED` and `STAGED` still reflect the local repository. Files, lines, and hunks with comments are marked with `💬`. Labels appear as colored badges in commit-message modals. Press `Enter` or double-click a marked source line to open its review-comment thread.

The top pane always starts with `UNSTAGED` and `STAGED`, followed by local commits or PR commits from newest to oldest. The next row places the changed-file list beside a patch summary for the selected file. The patch summary shows hunk line ranges and added/deleted line counts, without patch contents. Below it, `Original` and `Modified` panes show the selected file side by side with syntax highlighting and synchronized scrolling. On commit or file selection, source text appears immediately and syntax highlighting updates in the background. Changed lines have dark red/green backgrounds. Press `Enter` in the commit list to show the selected commit message in a centered, scrollable modal; press `Esc` to dismiss it. Contextual navigation hints appear in the terminal's bottom status line.

The terminal must be at least 22 lines high to keep five content rows available in every pane. Pane heights otherwise stay as close as possible to their current proportions.

## Keys

- `Tab`: cycle focus between commits, changed files, patch summary, and the combined original/modified code pane
- `Shift` + `Tab`: cycle focus to the previous pane
- `↑` / `↓`: move through lists; in the code pane, move the selected line, keeping it third from the top when possible
- `Enter` in the commit list: open the selected entry's details modal
- `Enter` in the patch summary: focus the combined source pane at the selected hunk
- `Enter` in the source pane: open the selected line's review-comment thread when available
- `←` / `→`: horizontal scroll in the code panes; original and modified scroll together
- `Page Up` / `Page Down`: move five hunks in the patch summary, or scroll a code pane / modal by ten lines
- `Home` / `End`: select the first / last item in the active list
- `q`: quit; `Esc`: dismiss the modal, or quit when no modal is open
- `Ctrl+R`: start an AI review of the full change set — the entire pull request in PR mode, or all local changes (staged and unstaged, including untracked files) otherwise. While a review runs, a progress modal shows per-agent stats (queued/running with elapsed time/finished with findings, questions, token usage, latency, and retry count), the repository-context build phase, per-agent and total token usage, scope size, and elapsed time; the modal never scrolls and only lists agents enabled in `reviewer.toml`. `Ctrl+R` cancels a running review, `Esc` hides the modal while the review continues in the status line, findings open automatically on success, and a diagnostics modal opens on failure
- `r`: reopen the findings modal after it was dismissed, or reopen failure diagnostics. The modal lists every issue and question in one selectable list (`↑`/`↓` move the selection, `Page Up`/`Page Down` move ten entries); `Enter` opens the selected entry's detail view with its problem, impact, evidence, recommendation, and patch snippet — `↑`/`↓` scroll the detail text when it exceeds the frame, `Enter` jumps the code pane to its file and line, and `Esc` always returns to the list, from which a second `Esc` closes the modal. `s` saves the Markdown report as `code-review-report.md` next to the repository, or saves failure diagnostics as `code-review-diagnostics.md` next to the repository. The list also reports agent usage statistics grouped per model: total rounds, total input/output tokens, total real time (the span from the first round's start to the last round's end across all agents on the model — concurrent agents are not summed), mean output tok/s over that span, and — when the model is priced in `reviewer.toml` under `[pricing."<model>"]` with `input`/`output` USD per million tokens — the estimated cost and its total
- Reviewed lines with findings are marked `⚠` in the modified pane, colored by severity. The reviewer is configured through `reviewer.toml` (see `agent/`); without provider configuration the status line shows the error and the TUI keeps working. A model is optional for single-model servers, but multi-model gateways such as EnMaaS need `provider.default_model` or a per-role model so they can route each request. The API key is read from the environment variable named by `provider.api_key_env`, or — when that variable is not set — from the system keyring entry named by `provider.api_key_keyring` (service) and `provider.api_key_keyring_account` (account, default `"api_key"`), supporting the macOS Keychain and the Linux Secret Service. Output tokens per LLM round are capped by `limits.max_output_tokens` (default 16,384; `0` disables the cap; per-angle override via `[agents.<id>] max_output_tokens`); hitting the cap fails the round with a clear error (`output token limit reached`) rather than truncating the review. Token-count settings (`max_output_tokens`, `max_diff_tokens`) accept plain integers or strings with binary unit suffixes — `10K` = 10,240 and `2M` = 2,097,152 tokens. Reasoning models accept a thinking depth via `reasoning_effort` (`"minimal"`, `"low"`, `"medium"`, `"high"`, or `"xhigh"`), set globally with `provider.reasoning_effort` for every role or per angle with `[agents.<id>] reasoning_effort`; angles without their own key keep the global value, and with neither set the field is omitted so the provider default applies
- `m`: toggle mouse capture. While the app captures the mouse, the terminal's native text selection is disabled; press `m` to release the mouse (drag to select and copy any on-screen text, e.g. the PR title or URL, into other tools), press `m` again to re-enable clicks and scrolling
- Mouse: click commits, files, patch hunks, or source lines to select; double-click a commit to open its message or a commented line to open its thread; click `[Close]` to dismiss; in PR mode, click the URL line in the header to open the pull request in the system browser
- Scroll wheel over either code pane: scroll both panes one line at a time
