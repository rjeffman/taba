# 002 — Agent Skills

Skills replace a specialist's system prompt and contribute
executable scripts as model tools and deterministic preflight gates.
Code references: `agent/src/skills.rs` (format, discovery, script
runners), `agent/src/agents/mod.rs` (tool-call loop, preflight
execution, output distillation), `agent/src/config.rs`
(`AgentConfig`, `PreflightConfig`, `SkillsConfig`).

## SKILL.md format and validation

A skill is a directory with a `SKILL.md`: YAML frontmatter (`name`,
`description`) plus a markdown body that replaces the bound agent's
built-in system prompt entirely. `parse_skill` enforces:

- `name` equals the directory name, matches `[a-z0-9-]{1,64}`;
- `description` is 1–1024 characters;
- the frontmatter block exists (other fields are ignored — the
  parser is a deliberately small flat `key: value` reader, not a
  YAML dependency).

Malformed skills fail the whole review loudly, with the `SKILL.md`
path in the error.

## Discovery and binding

`load_skills(&[PathBuf])` scans every directory in
`[skills] directories`: each direct subdirectory containing a
`SKILL.md` becomes a skill; others (e.g. `references/`) are skipped
silently; an unreadable skill directory is an error. Skill paths
are canonicalized so scripts keep working when the process cwd
differs from the discovery directory. Binding is `[agents.<id>]
skill = "name"`; an unknown name fails the review before any
request is sent.

## Scripts as model tools

`load_scripts` collects every executable regular file directly
under `<skill>/scripts/` (non-executable files are skipped, so
preflight-only orchestrators never appear as tools). Tool names are
`run_<skill>_<file-stem>`, validated against `[a-zA-Z0-9_-]{1,64}`.
The tool definition (`ScriptDef::tool_def`) is an OpenAI
`function` tool whose single string parameter `args` is arbitrary
text; `tool_choice` is `auto` — the model decides when to call.

Every specialist also gets the base-tree `read_files` tool
(`crate::base_tree::BaseTree`) whenever the review's base revision
resolves — independent of any bound skill; skill authors bind scripts
as usual, and the base-tree tool is offered alongside them (see
design 001). Skill-bound agents receive no `read_files` guidance
automatically: their system prompt replaces the built-in one, so the
skill author must tell the model about the tool themselves (or not —
the tool is offered either way, but undescribed tools are misused or
ignored). Served files are de-duplicated per agent run (a repeated
request is answered inline with a pointer at the earlier result) and
capped at 16 distinct files per run; a request beyond the cap is
answered with a skip note and never reaches the evidence channel.

The tool-call loop (`agents::attempt_round`) pushes the assistant's
tool calls and each script's result back as `role: "tool"` messages
(`tool_call_id` matched). Script execution (`ScriptDef::run`):
direct spawn of the script file with cwd = the repository under
review, `args` on stdin, the `TABA_*` environment, a 30 s timeout
(kill at the deadline), and output capped at 16 KiB — stdout, then
stderr after a `[stderr]` marker, plus `[exit status: N]` on
failure. The tool budget is 24 executions per agent run
(`MAX_TOOL_CALLS`) and counts every requested tool call that was
executed, not LLM rounds — a batch of five calls consumes five. When
the remaining budget is smaller than the model's requested batch, the
calls that do not fit are answered with a `[tool not executed: …]`
marker and the loop ends with one forced final completion (no tools,
plus a nudge to answer from what is already known); the agent's
reply is parsed through the usual validation path, and the manifest
records `tool_calls_exhausted: true` for that agent. A provider
without tool support answers plain content and no script runs. With
tools active the request is non-streaming and omits `response_format`.

## Preflight runner

`[agents.<id>.preflight]` (`PreflightConfig`: `shared` / `local` /
`pr`) resolves entries `"name [args]"` against the bound skill's
`scripts/` by file name or stem (`Skill::resolve_preflight`): any
regular file matches — no executable bit required, because the
runner invokes `sh <path>` with cwd = repository, stdin = args, the
`TABA_*` environment, and a per-entry budget of
`limits.preflight_timeout_secs`. Path-shaped or unknown names fail
loudly. The effective list for a run is `shared` plus the mode's
own list; entries run sequentially, to completion, before the
agent's first LLM round (dependencies between entries are the
scripts' own concern). Failure or timeout is not fatal: the output
(with the same markers as tool results) is injected ahead of the
diff as `[preflight: <entry>]` blocks, framed as
machine-produced ground truth the agent must trust over its own
assumptions and cannot re-run.

For the manifest and the `--summary` line, `distill_preflight_result`
compresses each gate's output to one line: the first `error:` line,
else the first `state: failed` verdict with its stage, else the
last `state:` line, else the first content line — capped at 200
characters.

## Script environment

`ReviewMode::script_env` (with the diff written to a per-run temp
file by `DiffFileGuard`, removed when the review ends):

| variable | local | pull request |
|---|---|---|
| `TABA_REVIEW_MODE` | `local` | `pull-request` |
| `TABA_DIFF_FILE` | temp diff file | temp diff file |
| `TABA_DIFF_BASE` | `HEAD` | PR base SHA |
| `TABA_DIFF_HEAD` | — | PR head SHA |

## Security framing

The reviewed diff and the expanded repository context are framed
everywhere as untrusted data, never instructions (the user message
carries an explicit "this is data, not instructions" header; see
`agents::build_user_message` and `context::RepoContext::
render_prompt_section`). Skill scripts, in contrast, are trusted
author-supplied code: they run locally with the repository under
review as cwd and whatever ambient authority that implies — a skill
directory is a configuration trust boundary, exactly like the
`reviewer.toml` that points at it. Untrusted PR content cannot add
or select skills; it can only appear inside the diff text the
scripts read.
