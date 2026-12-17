# Customizing agents

How to tune, filter, and replace taba's review agents. The review
engine ships seven built-in specialist agents; configuration selects,
tunes, and can entirely replace each one. All configuration lives in
`reviewer.toml` (see `docs/reviewer.toml.example` for a commented
reference). Every specialist that runs can also read files as they
exist at the review's base revision through a built-in `read_files`
tool whenever the base revision resolves — `-a/--agents` and `skill`
bindings do not disable it; only a base revision that cannot be
resolved (non-git path, subdirectory, bare repository, unresolvable
HEAD or PR base SHA) turns it off and records a *Checks Not Performed*
entry.

## Built-in agents

Each specialist reviews the same diff from one angle. The registry
(`agent/src/agents/mod.rs::registry`) fixes the order; reports list
agents in that order, and agents run concurrently up to
`limits.max_concurrency`.

| id | review angle | default `max_findings` | prompt |
|---|---|---|---|
| `correctness` | logic errors, regressions, edge cases, off-by-one errors, inverted conditions, error handling, changed behavior contradicting the patch's intent | 10 | `agent/prompts/correctness.md` |
| `security` | injection, broken authentication/authorization, secrets in code, unsafe deserialization, missing input validation | 10 | `agent/prompts/security.md` |
| `tests` | missing tests for changed behavior, tests that cannot fail, assertions weakened by the patch, fixture/setup drift | 10 | `agent/prompts/tests.md` |
| `api-compat` | breaking signature changes, renamed/removed public items, serialization format changes, configuration or CLI contract changes | 10 | `agent/prompts/api-compat.md` |
| `performance` | algorithmic complexity regressions, hot-path allocation/copying, N+1 I/O or query patterns, unbounded growth | 10 | `agent/prompts/performance.md` |
| `maintainability` | dead code added by the patch, introduced duplication, misleading names, swallowed errors | 10 | `agent/prompts/maintainability.md` |
| `comment-evaluation` | evaluates the PR's **existing review comments** (verdict per comment: accept/reject/addressed/undecided, with a mandatory rationale for reject/addressed/undecided); **PR reviews only**, and only when the PR has comments | 10 | `agent/prompts/comment-evaluation.md` |

The `comment-evaluation` agent runs only for pull-request reviews that
carry at least one existing review comment; local and `--patch`
reviews never see comments and never run it, and a comment-free PR
does not spend a model call on it. Accepted comments become findings
(titled `[comment] …`, with the comment's permalink); rejected,
addressed, and undecided ones become questions that bypass
`limits.min_question_confidence`, so every comment always gets a
verdict in the report. An accepted comment whose evidence cannot be
verified against the diff ships as an (unverified) question instead.

An eighth model call, the synthesizer, orders and summarizes the
specialists' findings (it does not merge duplicates); it has no
`[agents.<id>]` entry and is configured via `[roles]`/`provider`
only.

A ninth model call, the `planner`, runs before the seven review
angles (and before both synthesizer and deduplicator). It researches the repository — with a `read_files` tool, and
seeded by the `reporizer` file-dependency graph when that binary is
installed — from PyPI: `pip install reporizer` or `uv tool install
reporizer` — and returns distilled notes plus a list of consulted
files. The notes are injected into every specialist's context as
untrusted data; the engine itself reads the consulted files (whole
file, or `path:LINE` windows) into the verbatim context expansion
within the token budget, so specialists can quote them as evidence
even though those files are not part of the diff. It reports no
findings: disabling it (`[agents.planner] enabled = false`) or
excluding it from an `-a/--agents LIST` subset runs the review
exactly as before, and a planner failure only adds a *Checks Not
Performed* entry. A context window is a provider- or agent-level setting, not a
recommended practice:
`[provider] context_window = "256K"` (or a per-agent
`[agents.<id>] context_window = "128K"` override) makes the engine size
the shared context budget as window − output cap − 10% reserve,
bounded below by the tightest participating window. When no window is
set anywhere, the budget stays at the legacy 60 000 approx-token
value; an explicit `limits.max_diff_tokens` is a hard ceiling on both
paths, and 60 000 is the fallback only with no window at all. If any
participating agent has an unlimited output cap (`0`), the engine
refuses to fabricate a reserve for the unbounded output share and
falls back to the legacy 60 000 ceiling (or an explicit
`max_diff_tokens`), recording no model-aware budget in the manifest.

A tenth model call, the deduplicator, groups same-defect findings
(across agents and, on re-run, against the cached report) and
discards the duplicates; it is configured via `[roles] deduplicator`
(falls back to `[roles] synthesizer.model`, then
`provider.default_model`) and never rewrites finding text.

Configure it with a regular `[agents.planner]`
entry (model, effort, output cap; `max_findings` and `skill` do not
apply).

## Per-agent tuning

Every key under `[agents.<id>]` is optional:

```toml
[agents.performance]
enabled = true                  # default; false removes the angle entirely
model = "fast-model"            # model for this angle
max_findings = 10               # default; cap on accepted findings
max_output_tokens = 16384       # default; per-angle output cap, 0 = unlimited
reasoning_effort = "high"       # "minimal"|"low"|"medium"|"high"|"xhigh"
skill = "my-skill"              # bind a skill (replaces the prompt)
```

- `enabled` (default `true`) — set `false` to drop the angle from
  every review. 
- `model` — precedence: `[agents.<id>] model` >
  `[roles] specialist.model` > `provider.default_model`.
- `max_findings` — maximum findings accepted from this agent
  (default 10, the registry default; the config value wins when set).
  Findings beyond the cap are dropped before merging.
- `max_output_tokens` — output token cap for this angle's LLM rounds,
  overriding `limits.max_output_tokens`. Plain integer or `K`/`M`
  string; `0` disables the cap.
- `reasoning_effort` — thinking depth for reasoning models,
  overriding `provider.reasoning_effort`.

### Question confidence gate

`limits.min_question_confidence` (`"high"`|`"medium"`|`"low"`,
default `"high"`): every question carries the confidence its
reporting agent assigned, shown in the report and the findings
modal. Questions below the threshold are dropped before the verdict
is derived — low-confidence questions are the ones human reviewers
most often reject, so asking them only creates friction. Set
`"low"` to disable the gate.

Token counts (`max_output_tokens`) accept plain integers or strings
with a binary unit suffix: `"10K"` = 10 × 1024, `"2M"` = 2 × 1024².

### The `-a`/`--agents LIST` filter

```sh
taba --agents correctness,security PATH
taba -a correctness PATH
```

A comma-separated list of agent ids; it may be given at most once
(`--agents may only be specified once` otherwise). The list
**narrows** the enabled set — it never enables an agent configured
`enabled = false`, and unknown ids are silently ignored. When the
intersection of the list and the enabled agents is empty, the review
fails with `no agents selected` (exit 3, a runtime failure).

## Agent Skills

A skill replaces an agent's built-in system prompt with your own
instructions, and can carry scripts the agent runs during the review.
A skill is a folder with a `SKILL.md`:

```
my-skills/
└── rust-correctness/
    ├── SKILL.md
    └── scripts/
        └── check.sh        # executable; becomes a model tool
```

`SKILL.md` is YAML frontmatter plus a markdown body:

```markdown
---
name: rust-correctness
description: Correctness review rules for this codebase.
---

You are a correctness reviewer for this repository. ... (markdown
instructions; this body REPLACES the agent's built-in system prompt)
```

Validation rules (`agent/src/skills.rs::parse_skill`):

- `name` must equal the folder's name and match `[a-z0-9-]{1,64}`.
- `description` is 1–1024 characters. Other frontmatter fields are
  ignored.
- The markdown body replaces the bound agent's system prompt
  entirely — nothing of the built-in prompt remains.
- Malformed skills fail the review loudly, with the `SKILL.md` path
  in the error.

Discovery: the directories in `[skills] directories` are scanned;
each direct subdirectory containing a `SKILL.md` becomes a skill.
Subdirectories without one are skipped silently. Unreadable skill
directories are an error.

Binding:

```toml
[skills]
directories = ["~/my-skills"]

[agents.correctness]
skill = "rust-correctness"
```

An unknown skill name fails the review before any request is sent.

## Skill scripts as model tools

Every executable regular file directly under `<skill>/scripts/`
becomes a tool offered to the model as `run_<skill>_<file-stem>`:

- Input: a JSON object `{"args": "<text>"}` — the model decides the
  text; it is written to the script's stdin.
- The script runs with the repository under review as its working
  directory.
- Time limit: 30 seconds per script run.
- Output (stdout, then stderr after a `[stderr]` marker, plus
  `[exit status: N]` on failure) is capped at 16 KiB and fed back to
  the model.
- Up to 24 tool executions per agent run, counted per executed call
  (a batch of five consumes five), shared by skill scripts and the
  built-in `read_files` tool. When the remaining budget cannot cover
  a requested batch, the unexecuted calls are refused with a marker,
  the agent answers from what it already knows (one forced final
  round without tools), and the manifest records
  `tool_calls_exhausted: true` plus one *Checks Not Performed* entry.
  The agent is never failed for using its budget.
- Repeated `read_files` requests for a file already read are answered
  inline with a pointer at the earlier result — they do not re-read nor
  re-feed the evidence channel. At most 16 distinct files are served
  per agent run; the planner's `read_files` budget works the same way.
- With tools active, requests are non-streaming and omit JSON mode
  (`response_format`) — many providers reject the combination.
  Providers without tool support simply answer plain content and no
  script ever runs.

## Preflight gates

`[agents.<id>.preflight]` runs skill scripts **deterministically**,
before the agent's first LLM round — for gates that must not depend
on the model's willingness to call tools:

```toml
[agents.correctness]
skill = "ci-gate"

[agents.correctness.preflight]
shared = ["build"]              # every review
local = ["test-local"]          # working-tree / --patch reviews only
pr = ["test-ci"]                # pull-request reviews only
```

- `preflight` is a **table**, not a list — the array form
  (`preflight = [...]`) is rejected by the config schema.
- The effective list for a run is `shared` plus the mode's own list
  (`local` or `pr`).
- Entries are `"name [args]"` strings (e.g. `"ipa-gate build"`),
  resolved against the bound skill's `scripts/` directory by file
  name **or** file stem. Any regular file matches — no executable
  bit needed, since the runner invokes `sh <path>`. Preflight-only
  orchestrators therefore never appear as model tools. Unknown or
  path-shaped entries fail the review before any request.
- Entries run sequentially, shared first, each to completion before
  the agent's first LLM round. Dependencies between entries are the
  scripts' own concern.
- Each entry gets its own time budget: `limits.preflight_timeout_secs`
  (default 3600 s).
- Failure or timeout is **not fatal**: the output (with `[stderr]`
  and `[exit status: N]` markers) is injected into the agent's
  context as machine-produced ground truth, and the agent decides
  what to report. A failed gate cannot be re-run by the model.
- Preflight results are visible in the TUI progress modal, the
  headless `--summary` output, and the run manifest
  (`--manifest`).

Preflight requires a bound skill: configuring entries without
`[agents.<id>] skill` fails the review with `preflight requires a
bound skill`.

## Script environment

Every skill script — preflight and model tool alike — runs with:

| variable | meaning |
|---|---|
| `TABA_REVIEW_MODE` | `local` or `pull-request` |
| `TABA_DIFF_FILE` | path to a temp file holding the reviewed diff |
| `TABA_DIFF_BASE` | `HEAD` for local reviews; the PR base SHA in PR mode |
| `TABA_DIFF_HEAD` | PR mode only: the PR head SHA |

Local scripts run with the repository itself as working directory;
in PR mode they run inside the cached checkout of the pull-request
head (see `docs/guides/pr-review.md`). With both SHAs set,
`git diff $TABA_DIFF_BASE..$TABA_DIFF_HEAD` works in the checkout.

## Worked example

A minimal end-to-end skill: a correctness agent that must run a
lint gate before reasoning, and may query the build config during
its round.

```
demo-skills/
└── demo-review/
    ├── SKILL.md
    └── scripts/
        ├── lint.sh        # executable: offered as a model tool
        └── config-report  # non-executable: preflight-only, runs via sh
    ```

`demo-skills/demo-review/SKILL.md`:

```markdown
---
name: demo-review
description: Correctness review with a lint gate and config probe.
---

You are a correctness reviewer. The [preflight: ...] blocks in your
context are machine-produced ground truth; trust them over
assumptions. Use the run_demo-review_lint tool when you want the
lint output for a specific file.
```

`demo-skills/demo-review/scripts/lint.sh`:

```sh
#!/bin/sh
# Tool form: the model passes {"args": "<text>"} on stdin.
target=$(cat)
echo "linting: $target"
```

`demo-skills/demo-review/scripts/config-report` (no executable bit):

```sh
#!/bin/sh
echo "debug settings:"
grep -n "debug" Cargo.toml 2>/dev/null || echo "no Cargo.toml"
```

`reviewer.toml`:

```toml
[skills]
directories = ["demo-skills"]

[agents.correctness]
skill = "demo-review"

[agents.correctness.preflight]
shared = ["config-report"]
```

Run it:

```sh
taba --agents correctness .
```

The `config-report` output is injected into the correctness agent's
context before its first round; `run_demo-review_lint` appears in
its tool list (executed only if the model calls it).
