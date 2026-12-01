# taba

AI code review with a terminal UI for browsing a Git repository's
current changes and commit history — one command for both. Run it
headless for an automated review with CI-friendly exit codes, or in
the TUI to browse local changes, diff files, or GitHub pull requests.

## What it does

- Headless AI code review with exit codes made for CI (`0` no
  findings, `1` findings, `2` invalid input, `3` runtime failure);
  markdown or JSON reports, run manifests, and a stderr summary.
- A terminal UI for browsing changes and history: side-by-side
  original/modified panes with syntax highlighting, patch summaries,
  overflow scrollbars, and comment threads.
- GitHub pull-request review without authentication: commits, files,
  patches, labels, and review comments, fetched straight from the
  public API.
- Six review angles: correctness, security, tests, api-compat,
  performance, maintainability — each with its own model and
  settings.
- Customizable agents: Agent Skills replace an angle's prompt, skill
  scripts run as model tools, and preflight gates run deterministically
  before the model ever answers.
- Review caching keyed by the reviewed target, shareable markdown
  reports with embedded JSON, and configuration profiles.

## Install

```sh
cargo install --path . --locked          # install taba into ~/.cargo/bin
taba --help
taba <REPOSITORY_PATH>                   # review the current changes
taba --patch DIFF_FILE <REPOSITORY_PATH>
taba --repo OWNER/REPO --pr NUM <REPOSITORY_PATH>
taba --tui <REPOSITORY_PATH>
taba --tui --repo OWNER/REPO --pr NUM <REPOSITORY_PATH>
taba --tui --repo OWNER/REPO --label LABEL <REPOSITORY_PATH>
```

`cargo install --path . --locked` builds the release binary from this clone and installs it as `~/.cargo/bin/taba` (`--locked` uses the committed `Cargo.lock`, keeping versions reproducible). After installing, `taba` runs from any directory and needs no files from this repository; the binary requires `$HOME/.cargo/bin` on `PATH` (rustup adds it by default; with a Homebrew Rust, add it to your shell profile if `taba` is not found). Configuration loads the global `~/.config/reviewer/reviewer.toml` and overlays `./reviewer.toml` from the working directory where you invoke `taba` (or the file given with `--config`); skills directories and the review cache/PR checkouts are likewise per-user under `$HOME`, never inside the source clone. To rebuild after source changes, re-run the same install command (it overwrites the installed binary). No other distribution channel (remote, crates.io, packaging) is covered; `cargo install --path` from a clone is the supported flow.

## Quick start

### Automated review

`taba` needs an OpenAI-compatible chat-completions endpoint. A
minimal `reviewer.toml`:

```toml
[provider]
base_url = "https://api.example.com/v1"
default_model = "my-model"
api_key_env = "MY_PROVIDER_API_KEY"
```

Place it at `~/.config/reviewer/reviewer.toml` or as
`./reviewer.toml` in the directory where you invoke `taba` (both
can coexist; the project file overrides the global one), export
the key, and run:

```sh
export MY_PROVIDER_API_KEY=...
taba /path/to/repository
```

The markdown report goes to stdout; the process exits `0` (no
findings) or `1` (findings). Every configuration key, default, and
env-var override is documented in
[`docs/reviewer.toml.example`](docs/reviewer.toml.example); the full
command-line reference — targets, output formats, exit codes — is in
[`docs/guides/headless-cli.md`](docs/guides/headless-cli.md).

### Review with a customized agent

Each review angle is tunable per agent:

```toml
[agents.performance]
enabled = true
model = "fast-model"
max_findings = 5
reasoning_effort = "high"
# skill = "my-performance-skill"
```

`max_findings` caps that angle's accepted findings (default 10);
`skill` binds an Agent Skill that replaces the built-in prompt and
can carry scripts the model runs during the review. The full flow —
skills, script tools, preflight gates, the `-a/--agents` filter —
is in [`docs/guides/customizing-agents.md`](docs/guides/customizing-agents.md).

## Keys

TUI mode (`taba --tui`):

- `Tab` / `Shift+Tab`: cycle focus forward/backward between the
  commits, files, patch-summary, and code panes
- `↑` / `↓`: move through lists; in the code pane, move the selected
  line (kept third from the top when possible)
- `Enter`: commit list — open the commit's details modal; patch
  summary — focus the code pane at the selected hunk; source pane —
  open the selected line's review-comment thread when available
- `←` / `→`: horizontal scroll in the code panes (both together,
  `no-break` mode only)
- `w`: toggle soft line-break mode — `break on space` (default;
  wrapped rows end with `↵`, horizontal scrolling disabled) vs
  `no-break` (long lines reached with `←`/`→`)
- `Page Up` / `Page Down`: five hunks in the patch summary; ten
  lines in code panes and modals
- `Home` / `End`: first / last item of the active list
- `Ctrl+R`: start an AI review of the full change set (the whole PR
  in PR mode, else all local changes); cancel a running review
- `Ctrl+P`: open a prompt window — type extra instructions for the
  reviewing agents, then `Enter` starts the review with them
- `R`: in PR mode, re-fetch the pull request so `Ctrl+R` re-runs the
  review against the updated PR (the extra prompt is kept)
- `r`: reopen the findings modal (or failure diagnostics)
- `s`: in the findings modal or detail view, save the report as
  markdown with embedded JSON
- `P`: open the configuration-profile selector
- `h`: toggle the keyboard-shortcuts modal
- `m`: toggle mouse capture (release it for native terminal text
  selection)
- `q` / `Esc`: quit (`Esc` dismisses a modal first)
- Panes and scrollable modals show an unclickable scrollbar when
  their content overflows the visible window
- Mouse: click to select; double-click a commit for its message or
  a commented line for its thread; scroll wheel scrolls both code
  panes; in PR mode the header URL opens the browser

## Documentation

- [`docs/guides/headless-cli.md`](docs/guides/headless-cli.md) —
  headless review: options, exit codes, formats, CI usage
- [`docs/guides/tui.md`](docs/guides/tui.md) — the terminal UI:
  layout, keys, review flow, cache, profiles
- [`docs/guides/pr-review.md`](docs/guides/pr-review.md) — GitHub
  pull-request review
- [`docs/guides/customizing-agents.md`](docs/guides/customizing-agents.md) —
  tuning agents, Agent Skills, scripts, preflight gates
- [`docs/reviewer.toml.example`](docs/reviewer.toml.example) — every
  configuration key with defaults
- [`docs/design/`](docs/design/) — design docs: the review pipeline
  ([001](docs/design/001-review-pipeline.md)), agent skills
  ([002](docs/design/002-agent-skills.md)), the TUI
  ([003](docs/design/003-tui.md)), GitHub PR integration
  ([004](docs/design/004-github-pr-integration.md)), cache and
  reports ([005](docs/design/005-cache-and-reports.md))
