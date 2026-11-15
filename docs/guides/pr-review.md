# GitHub pull-request review

`taba` can review a public GitHub pull request without
authentication or external commands: commits, files, patches,
labels, review comment threads, and base/head file contents are
fetched straight from the GitHub REST API and raw.githubusercontent.com.

```sh
taba --repo OWNER/REPO --pr NUM <REPOSITORY_PATH>            # headless
taba --tui --repo OWNER/REPO --pr NUM <REPOSITORY_PATH>       # TUI
taba --tui --repo OWNER/REPO --label LABEL <REPOSITORY_PATH>  # pick by label
```

`REPOSITORY_PATH` is a local clone of the repository (any clone
with the same history — it is used to materialize the PR head, see
below). `--pr` and `--label` are mutually exclusive with each other
and with `--patch`. Headless mode supports `--pr` only; `--label`
opens a TUI selector.

## What is loaded

- The PR itself: title, author, creation date, labels (with their
  GitHub colors), URL, base and head SHAs, base branch.
- Every commit (message and SHA), ordered oldest to newest.
- Every changed file with its patch, additions/deletions counts,
  status, and previous name for renames.
- Review comment threads (path, line, side, body, author, replies).
- Base and head versions of each file for the side-by-side view.

All requests are unauthenticated (public PRs only) with a 20 s
timeout, paginated 100 items per page. Files without a textual
patch (e.g. binary-only changes) cannot be reviewed: the run fails
with `pull request has no textual patches to review`.

## The "AI Assisted Review" info pane

In the TUI a bordered information pane titled "AI Assisted Review"
sits above the other panes (light gray frame and title, never
focusable): PR title, author · date · labels, the PR URL (blue,
underlined, clickable — opens the system browser), and a summary
line with the number of commits, files changed, and total
additions/deletions. With the extra header rows the terminal needs
at least 28 lines.

The commit list shows the PR's commits (no local UNSTAGED/STAGED
entries in PR mode), each with its review-comment count `💬 N`. The
file list marks files with review comments `💬`; commented lines
carry the marker in the code panes — `Enter` (or double-click) on a
marked line opens the comment thread, with replies indented under
their root comment. Line markers and threads are shown for the
head commit view; LEFT-side comments anchor to the original pane
and RIGHT-side to the modified pane.

`--repo OWNER/REPO --label LABEL` (TUI) displays a selector of
open pull requests whose labels case-insensitively match `LABEL`;
selecting one loads it like `--pr` (and, with `--review`, starts
its AI code review). An empty match shows the plain local TUI.

## The cached PR checkout

The review — including preflight scripts and context expansion —
runs against a local checkout of the pull-request head,
materialized under
`~/.cache/code-reviewer/checkouts/pr-<number>-<short head SHA>/`:

- The checkout is a local clone of *your* repository (usually
  hardlinked, so cheap) with `refs/pull/<n>/head` fetched from the
  upstream `https://github.com/<owner>/<repo>.git`.
- The marker file `.taba-checkout-sha` inside it holds the head
  SHA; it is written last, so an interrupted build can never be
  mistaken for a complete checkout.
- A checkout is reused while the head SHA matches: dirtied tracked
  files are reset, untracked artifacts (e.g. build outputs)
  persist.
- The base branch is also fetched (best effort) so scripts can
  diff `base..head`.
- When the PR head is already present locally (you have the PR
  checked out), a failed upstream fetch is not an error.

The displayed file contents come from raw.githubusercontent.com,
not the checkout; only the review pipeline uses the checkout.

## Review cache

Finished PR reviews are cached under `~/.cache/code-reviewer/`
keyed by the PR head SHA. Re-opening the same PR restores its
results without re-running (the status line notes `(cached)`), and
`Ctrl+R` offers a re-run with a before/after comparison. See
`docs/guides/tui.md`.

## Skill scripts in PR mode

Skill scripts — preflight and model tools alike — run with the
cached checkout as their working directory, plus:

| variable | value |
|---|---|
| `TABA_REVIEW_MODE` | `pull-request` |
| `TABA_DIFF_FILE` | temp file holding the reviewed diff |
| `TABA_DIFF_BASE` | the PR base SHA |
| `TABA_DIFF_HEAD` | the PR head SHA |

With both SHAs set, `git diff $TABA_DIFF_BASE..$TABA_DIFF_HEAD`
works inside the checkout. See
`docs/guides/customizing-agents.md`.
