# Headless CLI reference

`taba` without `--tui` runs an AI code review without any
interaction: the report goes to stdout (or `--output`), and the
process exit code tells CI what happened.

```sh
taba [OPTION]... REPOSITORY_PATH
```

`REPOSITORY_PATH` is required (exactly one), absolute or relative;
it is both the source context for the diff and — without `--patch`
or `--pr` — the repository whose current changes are reviewed.

## Review targets

- No target option: the repository's current changes (staged,
  unstaged, and untracked).
- `--patch DIFF_FILE`: review the unified diff in `DIFF_FILE`. The
  file must be a readable regular file with diff structure;
  patch reviews are never cached.
- `--repo OWNER/REPO --pr NUM`: review pull request `NUM` (see
  `docs/guides/pr-review.md`).

`--patch`, `--pr`, and `--label` are mutually exclusive. `--repo`
without `--pr`, and `--pr` without `--repo`, are both rejected.

An empty target — a clean working tree, an empty diff file, a pull
request with no textual patches — is invalid input (exit 2).

## Options

Shared with the TUI (see `docs/guides/tui.md`):

| option | meaning |
|---|---|
| `-a, --agents LIST` | comma-separated specialist subset to run; may be given once; narrows the enabled set (see `docs/guides/customizing-agents.md`) |
| `--base-url URL` | override the provider API base URL |
| `-c, --config FILE` | read the reviewer configuration from `FILE` |
| `-p, --profile NAME` | select a `reviewer.toml` `[profiles.<name>]` entry |
| `--patch DIFF_FILE` | review the diff in `DIFF_FILE` |
| `--pr NUM` | review pull request `NUM` of `--repo OWNER/REPO` |
| `--provider NAME` | pull-request provider (`github`, `codeberg`, `fedoraforge`, or any `[providers.NAME]`); default `github`; requires `--repo`/`--pr` |
| `--repo OWNER/REPO` | provider repository for pull-request review (`--provider NAME`, default `github`) |
| `--prompt TEXT` | extra instructions for the reviewing agents (the TUI's `Ctrl+P` window); appended to every specialist's prompt |
| `--review` | (no effect headless: headless mode always reviews) |
| `--stats` | print review statistics to stderr after the review (shared with the TUI) |
| `-h, --help` | usage summary |

Headless-only (rejected with `--tui`, exit 2):

| option | meaning |
|---|---|
| `-f, --format FORMAT` | `md` (default) or `json` |
| `-m, --model MODEL` | override the specialist model |
| `--manifest FILE` | write the run manifest (JSON) to `FILE` |
| `-o, --output FILE` | write the report to `FILE` instead of stdout |
| `--summary` | print a result summary to stderr |

`--opt=value` forms work for every long option
(`--agents=correctness`, `--format=json`, …). TUI-only options
(`--label`, `--report`) are rejected without `--tui` (exit 2). Note
`--stats` is a pure flag; it has no `--stats=` form.

## Review statistics (--stats)

`--stats` prints a human-readable block to **stderr** after the
review completes (stdout, the report, and the exit codes are
unchanged):

```
taba: review statistics
  scope: 1 file(s) · 1 hunk(s) · 2 changed line(s)
  considerations emitted (specialists): 2
  considerations confirmed (post-validation): 1
  considerations refuted (demoted to question): 1
  considerations capped (dropped by max_findings): 0
  pre-merge: 1 in · 1 out · 0 merged
  synthesizer: 1 in · 1 accepted · 0 refuted
  deduplication: 1 in · 1 out · 0 removed
  questions: 1 raw · 0 dropped by confidence gate · 1 final
  final report: 1 finding(s) · 1 question(s)
  tools executed: 0 total
  total tokens: 1200 in · 300 out
per agent:
  correctness: model=test-model · emitted=2 accepted=1 refuted=1 capped=0 questions=1 · rounds=1 attempts=1 · tools=0 files-requested=0 · tokens=1200/300 · latency=1.0s
```

"Considerations" are the raw candidate findings specialist agents
emit; "refuted" means a validation gate demoted one to a question.
The block summarizes the funnel from specialists through
validation, pre-merge, the synthesizer, and deduplication, plus
per-agent rounds, tool calls, requested files, tokens, and latency.
If pricing is configured, an `  estimated cost: $…` line is appended.

In the TUI (`--tui --stats`), the same block prints to stderr after
the UI exits; it summarizes the last review completed in that
session. Printing never affects the report or the exit code.

## Exit codes

| code | meaning |
|---|---|
| 0 | no findings |
| 1 | findings |
| 2 | invalid input: bad arguments, mutually exclusive options, mode conflicts, nothing to review, or a configuration problem (`Invalid configuration: …`) |
| 3 | runtime failure: the review could not be carried out (network errors after retries, no agents selected, agent failures) |

## Output

- `--format md` (default): the markdown report — verdict line,
  summary, findings, questions (each with its confidence), checks
  not performed. Questions below
  `limits.min_question_confidence` (default `"high"`) are dropped.
- `--format json`: the machine-readable report, matching the schema
  in `agent/schema/report-v1.json`.
- `--output FILE` writes the report to a file instead of stdout;
  the parent directory must exist.
- `--manifest FILE` writes the run manifest (JSON): the provider
  summary, repository context summary, and per-agent stats — model,
  rounds, attempts, latency, token usage, findings
  accepted/demoted, repair flag, tool calls, and preflight entries
  with their outcome.
- `--summary` prints one line to stderr:

  ```
  taba: Result: REQUEST CHANGES (request-changes) — 2 finding(s), 1 question(s)
  ```

  followed, when any preflight gates ran, by:

  ```
  taba: preflight: ipa-gate build ok (94s), ipa-gate tests failed (12s) — state: failed (stage: tests)
  ```

## Environment

| variable | meaning |
|---|---|
| `REVIEWER_PROFILE` | default profile when `--profile` is absent |
| `REVIEWER_BASE_URL` | default provider API base URL |
| `REVIEWER_MODEL` | default model for every agent (specialists, synthesizer, deduplicator) |
| `REVIEWER_API_KEY_ENV` | name of the env var holding the provider API key |
| `REVIEWER_API_KEY_KEYRING` | keyring service name for the API key |
| `REVIEWER_API_KEY_ACCOUNT` | keyring account name for the API key |

Precedence, highest first: CLI flags > `REVIEWER_*` environment >
merged configuration (global file overlaid by project/`-c` file) >
defaults. The API key itself is never in the config:
it is read at review time from the variable named by
`provider.api_key_env`, or — when that is unset — from the system
keyring entry named by `provider.api_key_keyring` /
`provider.api_key_keyring_account`.

## Configuration

Discovery: the global `~/.config/reviewer/reviewer.toml` always
loads; `./reviewer.toml` in the working directory where `taba`
is invoked overlays it (field-by-field; keyed entries replace
whole), and `-c FILE` reads an explicit file in place of the
project one. A missing file is not an error (defaults apply); a
malformed one is. Unknown keys are rejected. See
`docs/reviewer.toml.example` for every key with defaults, and
`docs/guides/customizing-agents.md` for the agent/skill settings.

## Examples

Working-tree review with the default configuration:

```sh
taba .
```

Review a diff file:

```sh
taba --patch changes.diff /path/to/repo
```

Review a pull request (`--provider` defaults to `github`; `codeberg`, `fedoraforge`, or any `[providers.NAME]`):

```sh
taba --repo owner/repo --pr 123 /path/to/local/clone
```

CI usage — JSON report, manifest, summary, exit code:

```sh
taba --format json --output report.json \
     --manifest run.json --summary \
     --repo owner/repo --pr 123 /path/to/repo
result=$?
if [ "$result" -eq 1 ]; then
  echo "review found issues; see report.json"
  exit 1
fi
```

Single angle with a tuned configuration:

```sh
taba -c docs/reviewer.toml.example -a correctness,security .
```
