# 005 — Cache and reports

How finished reviews are persisted, shared, and re-imported, and what
the machine-readable outputs contain. Code references: `src/review.rs`
(TUI crate), `agent/src/report.rs`, `agent/src/manifest.rs`,
`agent/src/lib.rs`.

## Review cache

The cache is a TUI-crate feature (`src/review.rs`); the `reviewer`
engine never reads or writes it.

- Root: `$HOME/.cache/code-reviewer` (`src/review.rs::review_cache_root`,
  `CACHE_DIR = ".cache/code-reviewer"`); PR checkouts live under the
  same root in `checkouts/` (see design 004).
- Entry: `<root>/<key>/report.json` (`review_cache_path`), one JSON
  object `{"schema": 1, "report": <Report>, "markdown": "…"}`. Loading
  requires `schema == 1`; the stored `markdown` string is replayed
  verbatim, not re-rendered.
- Keys (`src/review.rs::review_cache_key`):
  - PR mode: `<provider>-pr-<head SHA>` (provider name sanitized).
  - Working tree: the full `HEAD` commit id; the literal `"worktree"`
    before the first commit.
  - `--patch` reviews: no key — never cached, always run fresh.
- Writes are atomic: the body goes to `<path>.json.tmp`, then a
  rename (`save_review_cache`). Cache failures are silent by design —
  a best-effort cache must never fail a finished review.
- The cache is written by the TUI's `ReviewEvent::Finished` handler
  (UI thread), never by the review worker; restored at startup
  (`App::new`, non-patch reviews) and after PR selection. A restored
  review marks the scope `(cached …)` and keeps its key so the next
  save overwrites the same entry.

### Re-run confirmation and comparison

Starting a review (`Ctrl+R` or `--review`) for a target with a cache
entry opens a confirmation modal (`Cached review · re-run review?`)
with the cached finding/question counts and buttons `Re-run review` /
`Keep cached results`. When a re-run finishes, the previous report —
loaded from the cache when the review *started* (`begin_review`),
before the `Finished` handler overwrites it, and threaded into the
engine as `ReviewRequest::previous` — drives a comparison modal:
findings matched by `(file, title)`, questions by `(file?, title)`,
shown as `Findings: X before → Y now (+N new, -M gone)` plus `+`/`-`
lines per added/removed item. The key dropped line/severity/title-with-
severity because carried-over entries keep the cached *wording* (title)
while the current run's line/severity drift is expected; matching on
`(file, title)` keeps the same defect from appearing as both added and
removed. The engine deduplication pass is what guarantees a carried-over
defect is listed under its cached title. Note: the engine merges the
re-run report with the cache before the TUI sees it; the cache itself is
still written and read as before.

## Shareable reports

`Report::render_shareable_markdown`
(`agent/src/report.rs::assemble_shareable`) appends the JSON report
to the rendered markdown behind a marker:

```
<markdown>
## Machine-Readable Report

<!-- code-reviewer:report-v1 -->

```json
<render_json()>
```
```

`extract_report` (`agent/src/report.rs`) reads such a file back: raw
JSON input is tried first; otherwise the marker is located, the next
```json fence found, and the JSON parsed with a streaming deserializer
that stops at the end of the first JSON value — so `` ``` ``
sequences inside JSON strings (e.g. fenced patch snippets inside
findings) cannot break extraction.

- Headless `--format md` writes exactly this shareable form (stdout
  or `--output`).
- The TUI's `s` (save) writes it next to the repository
  (`repo.workdir()`) with a target-tagged file name so different
  targets never overwrite each other:
  `code-review-report-pr<number>-<head_sha7>.md` (PR),
  `code-review-report-patch-<stem>.md` (patch),
  `code-review-report-<head_sha7>.md` (working tree).
- `--report FILE` (TUI-only) imports a saved report or raw JSON via
  `extract_report` at startup: findings and questions restore, scope
  becomes `IMPORTED REPORT`, and because the import carries no cache
  key it never touches the cache — `Ctrl+R` starts a fresh review
  without the re-run dialog. The markdown is re-rendered from the
  imported JSON (a cache restore, in contrast, replays the stored
  markdown string).

## Report JSON

`--format json` output matches `agent/schema/report-v1.json`
(draft-07). Required top-level fields: `verdict`, `summary`,
`findings`, `questions`, `checks_not_performed`, `metadata`.
Enums: verdict `approve-merge|request-changes|clarifying-questions`;
severity `critical|high|medium|low|info`; confidence
`high|medium|low`; category `caused-by-patch|exposed-by-patch`.
Findings require `title, severity, confidence, file, line, category,
problem, impact, evidence, sources` (unique); `rationale`,
`reproducer`, `recommendation`, `patch` are optional and omitted
when empty. Questions require `title, problem, confidence`; optional
`file`, `line`, `rationale`, `comment_verdict`, `comment_url`.
Questions below `limits.min_question_confidence` (default `high`) are
dropped before the verdict is derived — except comment items, which
always survive so every pre-existing review comment gets a verdict.
Both findings and questions accept the optional `comment_verdict`
(`accept|reject|addressed|undecided`) and `comment_url`, stamped by the engine
(never the model) for items titled `[comment] …` that came from the
`comment-evaluation` agent; older cached reports lack both fields and
deserialize with them absent.

- Verdict derivation (`ReviewVerdict::from_report`): any finding →
  `request-changes`; else any question → `clarifying-questions`; else
  `approve-merge`.
- `checks_not_performed` always includes the diff-only disclaimer
  ("Repository contents were not inspected (diff-only review).") plus
  `RepoContext` truncation/skip notes, one line per registry agent
  that did not run in the review, and — when the base revision cannot
  be resolved for specialist file access — one line of the form
  "Base repository tree unavailable (<reason>); the `read_files` tool
  was not offered to specialist agents." Per exhausted agent: "Agent
  `<id>` exhausted its tool-call budget; its findings rely on the
  files it read before the budget ran out."
- `metadata.model` is the comma-joined sorted set of model names
  used; `metadata.config_source` the config file path when one was
  loaded.

## Run manifest

`--manifest FILE` (headless) writes `Manifest::render_json`
(`agent/src/manifest.rs`): `agent` (`"reviewer"`), the reviewer
crate's `version`, a `ProviderSummary` (`base_url`, `model`,
`api_key_used` — a boolean; the key itself is never recorded), an
optional `ContextSummary` (`toolchains`, `expanded_files`,
`truncated_files`), and per-agent `AgentStats`: model, rounds
(initial + repair), attempts, latency, wall-clock start/end epoch
ms, prompt/completion tokens, findings accepted/demoted, repair
flag, tool-call count (and `tool_calls_exhausted`, omitted on the
common path), and preflight entries (`script`, `ok`,
`seconds`, `result` — a one-line distillation of the gate output).
The manifest is serialize-only; nothing reads it back.

## Usage and cost aggregation

`aggregate_usage` (`agent/src/lib.rs`) groups `AgentStats` by model.
Total real time spans the earliest round start to the latest round
end across that model's agents — concurrent agents are not summed.
Speed is completion tokens over that window. Cost comes from
`[pricing."<model>"]` (`input`/`output`, USD per million tokens):
`prompt_tokens/1e6 × input + completion_tokens/1e6 × output`, with a
total across models. The same numbers appear in the report's
`## Usage Statistics` section and the TUI findings modal.
