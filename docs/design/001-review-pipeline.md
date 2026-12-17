# 001 — Review pipeline

The review engine (`agent/src/`, crate `reviewer`): one diff in, a
validated report out. Entry points: `run_review` (default HTTP
clients; `agent/src/lib.rs`) and `run_review_with_clients`
(injected transports, used by tests and embedders) — both converge
on `run_review_with_clients_inner`.

## Stage order

1. **Diff parse** — `diff::parse_unified_diff` rejects malformed
   input before any work.
2. **Repository context** — `context::RepoContext::build`: toolchain
   detection from marker files (e.g. `Cargo.toml` → rust),
   heuristic triage notes, and hunk expansion reading ±
   `limits.context_expansion_lines` around each hunk from the
   working tree within the expansion budget — model-aware from the
   participating context windows when configured (10% reserve,
   tightest participating window wins), otherwise the legacy 60K
   fallback; an explicit `limits.max_diff_tokens` caps both — a
   chars/4 token heuristic. Lockfiles, generated paths (`dist/`, `vendor/`,
   `build/`, `node_modules/`, `target/`), binary, and deleted files
   are never expanded (recorded under *Checks Not Performed*). The
   budget degrades to "no expansion", never truncating the diff
   itself: the review scope is the diff.
3. **Skill binding / preflight resolution** — the `for def in &mut
   defs` loop in `run_review_with_clients_inner`: each agent's
   `[agents.<id>]` entry applies `max_findings`, `skill` (replaces
   the system prompt, contributes scripts), and `preflight`
   (entries resolved against the bound skill's `scripts/`;
   unknown names fail loudly before any request). The reviewed
   diff is written to a temp file (`DiffFileGuard`) and
   `ReviewMode::script_env` builds the `TABA_*` script
   environment.
4. **Specialist fan-out** — one thread per agent bounded by a
   counting `Semaphore(limits.max_concurrency)`; results aggregate
   through an mpsc channel in registry order. Each
   specialist (`agents::run_specialist`): runs its preflight scripts to
   completion (output injected as ground truth; failure is not
   fatal), then LLM rounds. When the review's base tree resolves
   (see below), every specialist is also offered a base-tree
   `read_files` tool, so the round runs as a tool-call loop even
   without bound skill scripts (see design 002); with no scripts
   bound and no base tree, it is a single streaming request with
   JSON mode. Replies are parsed
   and schema-validated (`agents::validate`); an invalid reply gets
   exactly one repair round carrying the validation errors, and a
   still-invalid reply fails the agent. Schema-valid findings then
   pass evidence matching (the quoted evidence must appear in the
   diff or expanded context) and line-in-hunk checks; a finding
   that fails either is demoted to a question with the reason
   recorded, not dropped. Findings beyond `max_findings` are
   dropped. Questions carry the confidence the reporting agent
   assigned (demotions inherit the finding's confidence).

   A `comment-evaluation` specialist runs in pull-request reviews
   that carry existing review comments: it sees only the comments
   section (`PrSnapshot::render_review_comments_section`, every
   comment keyed by id with its permalink) and emits exactly one
   verdict item per comment — `accept` (category
   `caused-by-patch`/`exposed-by-patch`, so it flows as a finding),
   `addressed` (the patch already fixed it), or `reject`/`undecided` —
   the last three with category `question` and a mandatory rationale.
   The engine, not the model, prefixes `[comment]` and attaches the
   comment's permalink; reject/addressed/undecided questions bypass
   `limits.min_question_confidence` so every comment always gets a
   verdict in the report.
5. **Deterministic pre-merge** — `synthesis::pre_merge`: findings
   citing the same file within ±3 lines with equal
   (whitespace-normalized) evidence or a title Jaccard similarity
   ≥ 0.5 merge into one finding with the union of sources, the
   highest severity, and the strongest confidence.
6. **Synthesizer** — `synthesis::run_synthesis`: one LLM call (plus
   one repair round on invalid output) that orders findings and
   writes the summary. It may not invent, promote, upgrade, or
   drop: post-synthesis validation (`finalize_synthesis`) requires
   every output finding to map to an input finding (same file, line
   within ±3), never exceed the input severity, and re-verify its
   evidence against the diff — failures demote to questions with a
   `demoted after synthesis` marker. An invented finding fails the
   synthesis. Duplicate findings are *not* merged here; the
   deduplication pass owns that.
6b. **Deduplication** — `dedup::run_dedup`: one LLM call (plus one
   repair round on invalid output) that groups items referring to
   the same underlying defect instead of rewriting text — it never
   rewrites finding text, invents findings, or changes severities.
   The reply is `{"groups":[{"items":[...]}]}`; item ids are
   `cf*`/`cq*` for the current run's findings/questions and
   `pf*`/`pq*` for the cached report's items from a confirmed
   re-review. Unreferenced current items pass through unchanged;
   unreferenced previous items are dropped (a cached defect the
   current run did not re-find is fixed). A group may hold at most
   one previous item; finding and question ids are never mixed.
   On a re-review, a matched group keeps the *cached* wording
   (title/problem/impact/rationale/recommendation/reproducer) but
   the *current* `file`/`line`/`evidence` (and therefore the patch
   snippet); severity and confidence are the max of the two runs and
   `sources` are the union. Carried-over entries therefore stay
   byte-comparable across runs. With no re-review cache and at most
   one current item the LLM call is skipped entirely. The pass is
   best-effort: if it fails after its repair round, the report
   ships the synthesizer output unchanged and one *Checks Not
   Performed* entry records the gap.
6c. **Question confidence gate** — before the verdict is derived,
   `run_review_with_clients_inner` drops every question whose
   confidence is below `limits.min_question_confidence` (default
   `high`): low-confidence questions are the ones human reviewers
   most often reject, so asking them creates friction.
7. **Report and verdict** — `ReviewVerdict::from_report`
   (`report.rs`): any confirmed finding → Request Changes; else any
   question → Clarifying Questions; else Approve Merge. The report
   carries findings, questions, `checks_not_performed` (diff-only
   disclaimer, context truncation/skips, and every registry agent
   that did not run), metadata, and per-model usage.
8. **Manifest** — `manifest::Manifest`: provider summary (no API
   key material), context summary, per-agent stats (rounds,
   attempts, latency, wall-clock span, tokens, findings
   accepted/demoted, repairs, tool calls, preflight outcomes).
   Usage aggregation groups stats by model; total real time spans
   the earliest start to the latest end across that model's agents
   (concurrency is not summed), and `[pricing]` turns token counts
   into a cost estimate.

## Retry and budget policy

`llm::LlmClient` retries retryable failures per round — network
errors, timeouts, HTTP 429, HTTP ≥ 500 — with exponential backoff
from `limits.retry_base_delay_ms`, up to `limits.max_retries`.
`limits.request_timeout_secs` bounds each HTTP request;
`limits.max_output_tokens` caps each round's output (0 = disabled)
and hitting the cap fails the round. The expansion budget
(`RepoContext::build`'s `budget_tokens`) auto-sizes from the 
participating models' context windows when configured: `provider
context_window` (K/M-suffixed token counts) is the default, per-agent
`[agents.<id>] context_window` overrides it, the tightest participating
window wins, and the reserve is 10% of that window plus that agent's
output cap. Both paths are capped hard by an explicit
`limits.max_diff_tokens`; with no window configured anywhere the legacy
60 000-token fallback applies. A participating agent with an
unlimited output cap (`0`) disables model-aware sizing entirely —
the unbounded output share has no finite reserve — so the legacy
fallback (explicit `max_diff_tokens` when set, otherwise 60 000)
applies and the manifest records no model-aware budget. The
synthesizer does not receive the expansion; the planner participates
in the sizing. Per-agent
`[agents.<id>] max_output_tokens` and `reasoning_effort` override
the global values via `specialist_config`.

## Agent selection

`run_review_default` filters the registry by `[agents.<id>]
enabled` (default true) intersected with the request's agent
subset (`-a/--agents`); an empty selection fails before any client
is built. The `[roles] specialist`/`synthesizer` models and
`provider.default_model` set per-client models. The `planner` role
key sets the context-preparation agent's model the same way; the
`deduplicator` role key sets the deduplication pass's model the
same way (falling back to `[roles] synthesizer.model`, then
`provider.default_model`).

## JSON mode and tools

Base tree and `read_files`. Before the fan-out, the pipeline
resolves a base tree for specialist file access (`base_tree::BaseTree`):
`Repository::discover(request.repository)` must yield a repository
whose canonicalized working tree equals the canonicalized
`request.repository` (subdirectories and bare repositories are
unsupported), and the base revision is `HEAD` for local reviews or
the pull request's `base` SHA for PR reviews (never the head).
Any failure — unborn HEAD, a base SHA absent from the object store,
a non-git repository — disables the tool and records one *Checks Not
Performed* entry; the pipeline falls back to the pre-change request
shape. When the base tree resolves, every specialist is offered a
`read_files` tool alongside any bound skill scripts (non-streaming,
no `response_format`). Served files are pinned to the base git tree:
paths are repository-root-relative and `..`, absolute, and `.git`
components are rejected; only blobs are served; new files this patch
adds are absent by construction. Served file contents join the
evidence-validation channel (a cloned `RepoContext`) for the
specialist-side evidence check and the synthesizer-side
re-verification only — they are never rendered into any prompt and
never shared between agents.

Tool budget and manifest. `MAX_TOOL_CALLS` (24) bounds executed
tool calls per agent run — scripts and `read_files` combined, a
batch of N calls consuming N budget — not LLM rounds. Exhausting it
never fails the agent: calls that do not fit the remaining budget
are answered with a `[tool not executed: …]` marker, a forced final
completion (no tools) produces the reply, and the manifest records
`tool_calls_exhausted: true` plus one *Checks Not Performed* entry
per exhausted agent (`Agent <id> exhausted its tool-call budget…`).
Served files join the synthesizer's re-verification channel de-duplicated
by path, so the same base file read by several specialists lands once.

Without the base tree and without skill scripts, specialist and
synthesizer requests stream and request
`response_format: {"type": "json_object"}` when
`provider.json_mode` is true (default). With scripts bound or the
base tree available, the tool-call loop runs non-streaming without
`response_format` — many providers reject the combination — and
providers without tool support simply answer plain content (the
loop ends immediately). The pipeline tolerates non-JSON replies
everywhere: extraction, schema validation, and one repair round, so
guided-decoding gateways can run with `json_mode = false`.
