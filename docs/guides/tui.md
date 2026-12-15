# Terminal UI

`taba --tui <REPOSITORY_PATH>` starts the terminal UI for browsing a
repository's changes and commit history and running AI reviews from
within it.

```sh
taba --tui .                                     # browse local changes
taba --tui --patch DIFF_FILE .                   # browse a diff file
taba --tui --repo OWNER/REPO --pr NUM .          # browse a pull request
taba --tui --provider codeberg --repo OWNER/REPO --pr NUM .   # Forgejo provider
taba --tui --repo OWNER/REPO --label LABEL .     # pick a PR by label
taba --tui --review .                            # start reviewing at once
taba --tui --review --prompt "focus on error handling" .
```

Pull requests default to GitHub; `--provider NAME` selects any
`[providers.NAME]` from `reviewer.toml` (built-ins `github`,
`codeberg`, `fedoraforge`). The same flag works with `--pr` and
`--label`. See `docs/guides/pr-review.md`.

`--review` starts the review immediately instead of waiting for
`Ctrl+R`: the `--pr` pull request once its data is loaded, the
`--patch` diff, the pull request picked in the `--label` selector,
or the current changes. `--prompt TEXT` seeds the extra prompt the
review runs with (the same text the `Ctrl+P` window edits).

- `--stats` prints review statistics (the same block `--stats`
  prints headless; see `docs/guides/headless-cli.md`) to stderr
  after the TUI exits; it summarizes the last review completed in
  the session.

## Layout

- The top pane always starts with `UNSTAGED` and `STAGED`, followed
  by local commits or PR commits from newest to oldest.
- The next row places the changed-file list beside a patch summary
  for the selected file. The patch summary shows hunk line ranges
  and added/deleted line counts, without patch contents.
- Below it, `Original` and `Modified` panes show the selected file
  side by side with syntax highlighting and synchronized scrolling.
- Changed lines have dark red/green backgrounds. Reviewed lines with
  findings are marked `⚠` (colored by severity); PR review comments
  are marked `💬`; reviewed lines are marked `🤖`.
- Every pane (and scrollable modal) shows an unclickable scrollbar
  on its right edge when the content is taller than the pane: a thin
  `│` track with a `█` thumb marking the visible window, colored
  cyan in the focused pane and gray elsewhere. The review-progress
  modal never scrolls, so it never shows one.
- The bottom status line is a single short line.
- The terminal must be at least 22 lines high to keep five content
  rows available in every pane; pane heights otherwise stay as close
  as possible to their proportions.
- In PR mode a bordered information pane titled "AI Assisted Review"
  sits above the other panes (light gray frame and title, never
  focusable) showing the PR title, author, creation date, labels,
  and URL in bright text colors; a fourth line summarizes the whole
  PR with the number of commits, files changed, and total
  additions/deletions. The URL line is clickable.

On commit or file selection, source text appears immediately and
syntax highlighting updates in the background.

The panes track the working tree while the TUI is open (local mode
only): files edited, staged, or deleted by any other program — an
editor, a build, `git add` in another terminal — appear within a
fraction of a second, keeping the current entry and file selected
when they still exist. The panes never refresh under an open modal or
while a review runs; they catch up as soon as it closes or finishes.
In PR mode the panes show the remote pull request, so they change
only when `R` re-fetches it.

## Keys

- `Tab`: cycle focus between commits, changed files, patch summary,
  and the combined original/modified code pane
- `Shift` + `Tab`: cycle focus to the previous pane
- `↑` / `↓`: move through lists; in the code pane, move the selected
  line, keeping it third from the top when possible
- `Enter` in the commit list: open the selected entry's details modal
- `Enter` in the patch summary: focus the combined source pane at the
  selected hunk
- `Enter` in the source pane: open the selected line's review-comment
  thread when available
- `←` / `→`: horizontal scroll in the code panes; original and
  modified scroll together (only in `no-break` mode)
- `w`: toggle the code panes' soft line-break mode: `break on space`
  (the default — wrap after the last space or break character that
  fits; a word longer than the pane is hard-cut so nothing is hidden)
  or `no-break` (long lines overflow and are reached with `←`/`→`).
  In the breaking mode every wrapped line that continues on the next
  row ends with a `↵` glyph, with extra room before the marker when
  the break falls inside a word so it reads apart from the code; both
  panes pad wrapped rows to the same height so the sides stay
  aligned, and horizontal scrolling is disabled
- `Page Up` / `Page Down`: move five hunks in the patch summary, or
  scroll a code pane / modal by ten lines
- `Home` / `End`: select the first / last item in the active list
- `q`: quit; `Esc`: dismiss the modal, or quit when no modal is open
- `h`: toggle the keyboard-shortcuts modal — a scrolling reference of
  every key above, grouped by navigation, code, review, and
  configuration, with `Esc` or `h` again closing it
- `Ctrl+R`: start an AI review of the full change set — the entire
  pull request in PR mode, or all local changes (staged and
  unstaged) otherwise. Cancels a running review when pressed again.
  See *Review flow* below.
- `Ctrl+P`: open the review-prompt window — a text field for extra
  instructions to the reviewing agents. `Enter` starts the review
  with the typed prompt (through the same cache confirmation as
  `Ctrl+R`); `Esc` closes the window without starting anything,
  leaving the last prompt in place for the next `Ctrl+P`. See
  *Review flow* below.
- `r`: reopen the findings modal after it was dismissed, or reopen
  failure diagnostics. See *Findings modal* below.
- `R`: in PR mode, re-fetch the open pull request from the provider — the
  commit list, files, and PR header update, and the cached review for
  the new head (if any) restores. A modal reports whether the head
  moved; the next `Ctrl+R` then reviews the updated diff, keeping the
  extra prompt.
- `P`: open the configuration-profile selector. See *Profiles*
  below.
- `m`: toggle mouse capture. While the app captures the mouse, the
  terminal's native text selection is disabled; press `m` to release
  the mouse (drag to select and copy any on-screen text, e.g. the PR
  title or URL, into other tools), press `m` again to re-enable
  clicks and scrolling.
- Mouse: click commits, files, patch hunks, or source lines to
  select; double-click a commit to open its message or a commented
  line to open its thread; click `[Close]` to dismiss; in PR mode,
  click the URL line in the header to open the pull request in the
  system browser.
- Scroll wheel over either code pane: scroll both panes one line at a
  time.

## Review flow

`Ctrl+R` starts a review of the entire pull request in PR mode, or
all local changes (staged and unstaged) otherwise — never a single
commit. In PR mode the review, including its preflight scripts, runs
against a cached checkout of the pull-request head (see
`docs/guides/pr-review.md`).

`Ctrl+P` opens the review-prompt window: type extra instructions —
for example *"focus on error handling in the parser; ignore
formatting"* — and press `Enter` to start the review with them. The
prompt is appended to every specialist agent's instructions (never
the synthesizer's), framed as the requesting user's review
instructions; it refines what the agents look for but cannot change
their output format. An empty prompt runs the standard review. While
the window is open, all other keys edit the field (`←`/`→` move the
cursor, `Home`/`End` jump, `Backspace`/`Delete` remove text); the
running review's progress modal shows the active prompt's first
line, and `Ctrl+P` after a review re-opens the window pre-filled
with that prompt so it can be edited and re-run.

To re-run the same prompted review after the pull request is updated
on the provider, press `R` (PR mode only): the PR re-fetches, and the next
`Ctrl+R` reviews the new head with the same prompt — the prompt is
kept until it is edited in the `Ctrl+P` window.

While a review runs, a progress modal shows:

- per-agent stats (queued / running with elapsed time / finished
  with findings, questions, token usage, latency, and retry count)
- the synthesizer and deduplicator lines (queued / running / finished,
  with the same token and latency display)
- preflight gate lines: running with elapsed time, or finished with
  seconds and result
- the repository-context build phase (expanded/truncated files)
- per-agent and total token usage, scope size, and elapsed time

The modal never scrolls and only lists agents enabled in
`reviewer.toml`. `Ctrl+R` cancels a running review; `Esc` hides the
modal while the review continues in the status line; findings open a
modal when the review finishes.

### Review cache

Finished reviews are cached under `~/.cache/code-reviewer/` keyed by
the reviewed target (the PR head SHA, or the local `HEAD` commit for
working-tree reviews; `--patch` reviews are never cached). When the
same target is opened again, the previous review's findings and
questions are restored without re-running, and their lines are
marked with a robot (`🤖`) in the modified code pane — click (or
double-click) a marked line, or press `Enter` on it, to open the
review comment in a modal like the review comment threads. Files
with review results carry the robot next to their name in the
changed-file list, and patch-summary hunks containing reviewed lines
show it too; the status line notes `(cached)`.

Starting a review (`Ctrl+R`, or the `--review` option) for a target
with cached results first opens a dialog offering to re-run the
review or keep the cached results. After a re-run finishes, a
comparison modal shows what changed between the previous and the new
results (findings added/gone, questions added/gone); `r` opens the
full findings modal from there. The re-run merges the new results
with the cached report before the comparison is computed (carried-over
defects keep the cached wording), and findings are matched by file
and title, so a defect reworded by the model is still shown as
unchanged.

### Findings modal

Every review result starts with a "Result:" verdict badge indicating
what to do: "Approve Merge" (green, no findings), "Request Changes"
(red, confirmed findings), or "Clarifying Questions" (orange, open
questions but no findings); the same line leads the Markdown report
and the `verdict` field of the JSON report.

The modal lists every issue and question in one selectable list
(`↑`/`↓` move the selection, `Page Up`/`Page Down` move ten
entries); `Enter` opens the selected entry's detail view with its
problem, impact, evidence, recommendation, and patch snippet —
`↑`/`↓` scroll the detail text when it exceeds the frame, `Enter`
jumps the code pane to its file and line, and `Esc` returns to the
list. The modal also shows per-model usage statistics (rounds,
tokens, real time, speed) and, when `[pricing]` is configured, the
cost estimate.

`s` saves the report as a shareable Markdown file next to the
repository, with a target-tagged file name so different targets
never overwrite each other (`code-review-report-pr<123>-<sha>.md`
for PRs, `code-review-report-patch-<name>.md` for patches,
`code-review-report-<sha>.md` for working-tree reviews). The saved
file embeds the machine-readable JSON behind a marker comment; it
can be re-opened with `--report`.

A failed review opens a diagnostics modal instead; `s` saves the
diagnostics (`code-review-diagnostics.md`), and `r` reopens them
after dismissal. Prompts, diffs, and credential values are omitted
from the diagnostics.

### Profiles

`P` opens the configuration-profile selector — a modal menu listing
the base `reviewer.toml` configuration and every
`[profiles.<name>]` entry, with the active one marked `●`.
`↑`/`↓` (and Page Up/Down, Home/End) move, `Enter` applies the
selection to the next review (`Ctrl+R` reloads `reviewer.toml` with
it), `Esc` cancels. Profiles can also be chosen at startup with
`--profile NAME` (short `-p`), via the `REVIEWER_PROFILE`
environment variable, or as the configuration default with the
file-level `profile = "name"` key in `reviewer.toml`; a profile's
`[provider]`/`[roles]` values merge field-by-field over the base
configuration (profile values win, unset fields inherit) while
limits, agents, and pricing stay shared. An unknown profile name
fails the review with the list of defined profiles.

### Report import

`--report FILE` loads a previously saved review report — either one
of the target-tagged `code-review-report-*.md` files written by `s`
(markdown with the machine-readable JSON embedded behind a marker
comment) or a raw JSON report from the headless `taba --format json`
output — into the TUI without re-running the review: findings and
questions restore, reviewed lines get the robot (`🤖`) markers where
file paths match, `r` opens the findings modal, and the status line
notes `(imported)`. An imported report does not touch the local
cache; `Ctrl+R` starts a fresh review.

## Configuration

The reviewer is configured through `reviewer.toml` (see
`docs/reviewer.toml.example` for every key). Without provider
configuration the status line shows the error and the TUI keeps
working — browsing never needs a model. A model is optional for
single-model servers, but multi-model gateways need
`provider.default_model` or a per-role model so they can route each
request. The API key is read from the environment variable named by
`provider.api_key_env`, or — when that variable is not set — from
the system keyring entry named by `provider.api_key_keyring`
(service) and `provider.api_key_keyring_account` (account, default
`"api_key"`), supporting the macOS Keychain and the Linux Secret
Service.

Output tokens per LLM round and per agent are capped by
`limits.max_output_tokens` / `[agents.<id>] max_output_tokens`.
Agent angles can be disabled, tuned, and replaced per-agent or per
run (`-a/--agents`); see `docs/guides/customizing-agents.md`.
