# taba

taba is an AI code-review tool for Git repositories with two faces: a
terminal UI for browsing a repository's current changes and commit
history, and a headless mode that writes a review report and exits
with CI-friendly status codes.

The goal is one command for the whole review workflow. Point it at a
working tree, a diff file, or a pull request; taba shows the
change set the way a human reviewer would read it — side-by-side
original/modified panes with syntax highlighting, patch summaries,
commit history, existing review comments — and, on request, runs a
multi-agent AI review over the same diff. Six specialist agents each
review the change from one angle (correctness, security, tests, API
compatibility, performance, maintainability) with their own model and
settings, and a synthesizer merges their findings into a single
ordered report with a verdict. taba talks to any OpenAI-compatible
chat-completions endpoint, needs no provider authentication for public
pull requests, and keeps its state — skills, cache, PR checkouts —
under `$HOME`, never inside the reviewed repository.

## Configuring taba

Install from a clone of this repository:

```sh
cargo install --path . --locked
```

This builds the release binary and installs it as
`~/.cargo/bin/taba` (`--locked` uses the committed `Cargo.lock`, so
versions stay reproducible). After installing, `taba` runs from any
directory and needs no files from this clone; rustup puts
`$HOME/.cargo/bin` on `PATH` by default (with a Homebrew Rust, add it
to your shell profile if `taba` is not found). Re-run the same
command to rebuild after source changes.

taba needs an OpenAI-compatible chat-completions endpoint, configured
in `reviewer.toml`. A minimal configuration:

```toml
[provider]
base_url = "https://api.example.com/v1"
default_model = "my-model"
api_key_env = "MY_PROVIDER_API_KEY"
```

Configuration loads the global `~/.config/reviewer/reviewer.toml` and
overlays `./reviewer.toml` from the directory where you invoke `taba`
(or the file given with `--config`); a missing file is not an error, a
malformed one is. The API key itself is never stored in the config:
it is read at review time from the environment variable named by
`provider.api_key_env`, or — when that variable is unset — from the
system keyring (macOS Keychain or the Linux Secret Service).
`default_model` is optional for single-model local servers but needed
for multi-model gateways so each request can be routed.

Every configuration key, default, and `REVIEWER_*` environment
override is documented in
[`docs/reviewer.toml.example`](docs/reviewer.toml.example).

### Using a self-hosted Forgejo instance

PR reviews default to GitHub. Built-in `codeberg` and `fedoraforge`
need no configuration. For any other Forgejo instance, name it in
`reviewer.toml`:

```toml
[providers.selfhosted]
type = "forgejo"                    # default
url  = "https://git.example.com"    # required
token_env = "MY_FORGEJO_TOKEN"      # optional; token stays in the environment
```

Then select it for a PR review:

```sh
export MY_FORGEJO_TOKEN=…           # omit for anonymous access
taba --provider selfhosted --repo OWNER/REPO --pr NUM /path/to/clone
```

The same `--provider selfhosted` flag works with `--tui` and with
`--label LABEL`.

## Reviewing local changes in the TUI

Start the TUI on a repository with `taba --tui .`, adding `--review`
to start reviewing at once. The screen stacks four regions: a commit
list that begins with `UNSTAGED` and `STAGED` followed by local
commits newest-first; a changed-file list beside a patch summary
(hunk line ranges and added/deleted counts); and below, `Original`
and `Modified` panes showing the selected file side by side with
syntax highlighting and synchronized scrolling, changed lines marked
with red/green backgrounds. `Tab` / `Shift+Tab` cycle focus between
the panes, `Enter` opens a commit's details, jumps to a patch hunk,
or opens a line's review-comment thread, and `h` toggles a modal
listing every keyboard shortcut — this README stays prose and skips
the full key map.

Press `Ctrl+R` to start an AI review of the whole change set — every
local change, staged and unstaged, never a single commit. `Ctrl+P`
opens a prompt window for extra instructions (say, "focus on error
handling; ignore formatting") that are appended to each specialist
agent's prompt before the review runs. While the review runs, a
progress modal shows per-agent stats, preflight results, and token
usage; pressing `Ctrl+R` again cancels it.

When the review finishes, the findings modal lists every issue and
question behind a verdict badge — "Approve Merge", "Request Changes",
or "Clarifying Questions" — and `Enter` opens a finding's detail view
(problem, impact, evidence, recommendation) and jumps the code pane
to its file and line. `s` saves the report as a shareable markdown
file next to the repository with the machine-readable JSON embedded,
and `r` reopens the modal after it was dismissed.

Finished reviews are cached under `~/.cache/code-reviewer/` keyed by
the reviewed target — the local `HEAD` commit for working-tree
reviews. Re-opening the same target restores its findings without
re-running, reviewed lines marked `🤖`; starting a review on a cached
target offers a re-run or the cached results, and a re-run ends with
a before/after comparison of what changed.

The TUI's full layout, key reference, and review flow — including
mouse support, line-break modes, configuration profiles, and report
import — are in [`docs/guides/tui.md`](docs/guides/tui.md).

## Reviewing a pull request in the TUI

`taba --tui --repo OWNER/REPO --pr NUM /path/to/clone` loads a public
pull request without authentication: commits, changed files with
their patches and additions/deletions counts, labels, review-comment
threads, and the base and head versions of each file, fetched
straight from the provider's REST API. PRs default to GitHub;
`--provider NAME` picks `codeberg`, `fedoraforge`, or any
`[providers.NAME]` from `reviewer.toml`. The repository path is any local
clone with the same history — it is used to materialize the PR head
for the review, described below. With `--label LABEL` instead of
`--pr`, taba opens a selector of open pull requests whose labels
case-insensitively match.

In PR mode a bordered "AI Assisted Review" pane sits above the other
panes showing the PR title, author, date, labels, and a clickable
URL. The commit list shows the PR's commits, each with its
review-comment count; commented lines carry a `💬` marker, and
`Enter` (or a double-click) opens the thread with replies indented.

`Ctrl+R` reviews the entire pull request. The review — including
preflight scripts and context expansion — runs against a local
checkout of the PR head, materialized under
`~/.cache/code-reviewer/checkouts/` as a clone of your repository
(usually hardlinked, so cheap) with the PR ref fetched from upstream;
the checkout is reused while the head SHA matches. When the pull
request is updated on the provider, press `R` to re-fetch it; the next
`Ctrl+R` reviews the new head, keeping the extra prompt, and finished
PR reviews are cached keyed by the head SHA like local ones.

Details — rate/timeout behavior, the checkout internals, and skill
scripts in PR mode — are in
[`docs/guides/pr-review.md`](docs/guides/pr-review.md).

## Headless pull-request review

The same PR review runs without the TUI:

```sh
taba --repo owner/repo --pr 123 /path/to/clone
```

The markdown report goes to stdout (or to a file with `--output`);
`--format json` writes the machine-readable report instead. The exit
code tells CI what happened: `0` no findings, `1` findings, `2`
invalid input or a configuration problem, `3` runtime failure. A
typical CI invocation:

```sh
taba --format json --output report.json \
     --manifest run.json --summary \
     --repo owner/repo --pr 123 /path/to/clone
result=$?
if [ "$result" -eq 1 ]; then
  echo "review found issues; see report.json"
  exit 1
fi
```

`--manifest` writes a JSON run manifest (provider summary, repository
context, per-agent stats) and `--summary` prints a one-line verdict
plus preflight results to stderr. The full headless reference —
review targets, every option, exit codes, environment overrides — is
in [`docs/guides/headless-cli.md`](docs/guides/headless-cli.md);
`taba --help` lists the options.

## Customizing the reviewing agents

Each of the seven specialist agents is tuned with an
`[agents.<id>]` table in `reviewer.toml`:

```toml
[agents.performance]
enabled = true
model = "fast-model"
max_findings = 5
reasoning_effort = "high"
skill = "my-performance-skill"
```

`enabled = false` drops an angle from every review, `model` overrides
the provider default for that angle alone, `max_findings` caps the
findings accepted from it (default 10), and `reasoning_effort` sets
the thinking depth for reasoning models. A run can also narrow the
agent set on the command line: `taba -a correctness,security .` runs
only those agents. The synthesizer that merges the findings has no
`[agents.<id>]` entry; it is configured through `[roles]` and
`[provider]`.

An Agent Skill replaces an agent's built-in system prompt with your
own instructions, and can carry scripts. A skill is a directory with
a `SKILL.md` (YAML frontmatter plus a markdown body) and, optionally,
a `scripts/` folder. Every executable file in `scripts/` becomes a
tool the model can call during the review, running with the
repository under review as its working directory. Scripts listed
under `[agents.<id>.preflight]` instead run deterministically before
the agent's first LLM round — for gates like "the build must pass"
that must not depend on the model's willingness to call tools — and
their output is injected into the agent's context as machine-produced
ground truth:

```toml
[skills]
directories = ["~/my-skills"]

[agents.correctness]
skill = "rust-correctness"

[agents.correctness.preflight]
shared = ["build"]           # every review
local = ["test-local"]       # working-tree / --patch reviews only
pr = ["test-ci"]             # pull-request reviews only
```

The full walk-through — skill validation rules, the script
environment variables (`TABA_DIFF_FILE` and friends), limits, and a
worked example — is in
[`docs/guides/customizing-agents.md`](docs/guides/customizing-agents.md).

## Documentation

User guides live in [`docs/guides/`](docs/guides/) — the headless CLI
reference, the TUI, pull-request review, and customizing
agents. [`docs/reviewer.toml.example`](docs/reviewer.toml.example)
documents every configuration key with its default. Design documents
are in [`docs/design/`](docs/design/): the review pipeline, agent
skills, the TUI, the pull-request integration, and the cache-and-reports
design.
