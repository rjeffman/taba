# 004 — Pull-request integration (GitHub, Forgejo)

Fetching pull-request data and materializing a reviewable checkout,
without external commands. Code references: `src/main.rs` (provider
clients, `PrData`), `src/provider.rs` (spec resolution, built-ins,
per-provider helpers), `src/review.rs` (`pr_unified_diff`,
`CheckoutSpec`, `materialize_pr_checkout`, `review_cache_key`),
`src/cli.rs` (option wiring). The `reviewer` engine never talks to
the provider; it receives a diff, a local repository path, and
`ReviewMode::PullRequest { base, head }`.

## Provider selection

`taba --provider NAME --repo OWNER/REPO --pr NUM` selects the
provider. `NAME` is:

| name | kind | URL | default token env |
|---|---|---|---|
| `github` | github | `https://github.com` | `GITHUB_TOKEN` |
| `codeberg` | forgejo | `https://codeberg.org` | `CODEBERG_TOKEN` |
| `fedoraforge` | forgejo | `https://forge.fedoraproject.org` | `FEDORAFORGE_TOKEN` |
| custom | per `[providers.NAME]` | per config | per config |

Custom providers are declared in `reviewer.toml`:

```toml
[providers.selfhosted]
type = "forgejo"                  # default; "github" also allowed
url  = "https://git.example.com"  # required
token_env = "MY_FORGEJO_TOKEN"    # default: FORGEJO_TOKEN
```

A `[providers.NAME]` entry named like a built-in overrides it
field-by-field (unset fields inherit the built-in values), so a
GitHub Enterprise instance can reuse the `github` name with a
custom `url`. A custom `type = "github"` provider derives its API
base as `{url}/api/v3`; the exact built-in `github` (or an override
that keeps `url` unset/default) uses `https://api.github.com`.
Forgejo providers use `{url}/api/v1`. Unknown `type` values and
unknown keys are load errors (`deny_unknown_fields`); keyed
`[providers.NAME]` entries replace same-key global entries whole,
same merge rule as `[agents.*]`/`[profiles.*]`.

The token is named, never stored: `[providers.NAME] token_env`
selects the environment variable; the binary resolves it at run
time. `[github]` and `REVIEWER_GITHUB_TOKEN_ENV` are removed. An
unset or empty env var means anonymous access (public data; subject
to the instance's anonymous rate limits). A broken configuration
degrades to the built-ins only (the review itself reports the
configuration error when the pipeline resolves it).

## Endpoints and authentication

All clients are `reqwest::blocking` with user-agent `taba` and a
20 s timeout. When a token is configured, every request carries an
authorization header: `Authorization: Bearer <token>` for GitHub,
`Authorization: token <token>` for Forgejo. The PR-head `git fetch`
authenticates over HTTPS with username `x-access` (GitHub) or
`oauth2` (Forgejo) and the token as the password, so private
repositories work end to end.

| request | GitHub | Forgejo |
|---|---|---|
| PR detail | `GET {api}/repos/{o}/{r}/pulls/{n}` | same path |
| Commits | `GET …/pulls/{n}/commits` | same (reversed, oldest-first) |
| Files | `GET …/pulls/{n}/files` | same (no patch text) |
| PR diff | — (patches come from `/files`) | `GET {url}/{o}/{r}/pulls/{n}.diff` |
| Review comments | `GET …/pulls/{n}/comments` | two-stage: `GET …/reviews`, then `GET …/reviews/{id}/comments` |
| Label search | `GET …/issues?state=open&labels={l}` | `GET …/issues?state=open&type=pulls&labels={l}&limit=100&page={n}` |
| Raw file | `https://raw.githubusercontent.com/{o}/{r}/{rev}/{path}` | `{url}/{o}/{r}/raw/commit/{rev}/{path}` |

Pagination is `per_page=100` (GitHub) / `limit=100` (Forgejo),
looping until a page returns fewer than 100 items. GitHub sends
`Accept: application/vnd.github+json`; Forgejo sends
`Accept: application/json`.

Each comment's own `id` and its provider `html_url` are captured per
comment and carried into the engine snapshot (`PrReviewComment.id`,
`.url`), so the review detail view always links to the comment. When
the API omits `html_url`, the fetch layer builds a best-effort anchor
from the PR's web URL: `{pr}#discussion_r{id}` (GitHub),
`{pr}#issuecomment-{id}` (Forgejo).

Forgejo review comments carry no `in_reply_to`; each comment is a
thread root in the UI. `position` is the new-file line number and
`original_position` the old-file line number (verified against
live Codeberg data; `0` means unset, falls back to the other).
GitHub comments keep `line`/`side` semantics and reply grouping.

Forgejo `/files` returns no `patch`; the patch is synthesized by
splitting `pulls/{n}.diff` into per-file hunk sections (from the
first `@@` line onward, keyed by the `b/<path>` of the `diff --git`
header). Files whose sections carry no hunk (binary files) get
`patch: None` — same semantics as GitHub. Sections whose
`diff --git` header is unparseable (e.g. quoted non-ASCII paths)
are skipped; the file is still reviewed from its metadata. A diff
that cannot be downloaded fails the whole fetch.

Forgejo status values are normalized at fetch time to GitHub's
vocabulary: `deleted`→`removed`, `changed`/`modified`→`modified`,
all else passes through. Label colors may lack a leading `#`; one
is prefixed unconditionally (`#0052cc`).

## PrData

`PrData` (`src/main.rs`) holds everything the UI and review need:
owner/repository/number, `head_sha`/`base_sha`/`base_branch`,
title, author, creation date, URL, commits (SHA + message), files
(filename, previous name, status, additions/deletions, patch),
labels with parsed colors, review-comment anchors and full threads
(path → line/side → comments with reply grouping), per-commit
comment counts, the provider spec, the HTTP client reused for raw
file fetches, and the token to replay on `git fetch` (never
rendered). The side-by-side view fetches file contents lazily per
file at the base and head SHAs — not from the checkout.

`pr_unified_diff` (`src/review.rs`) assembles the review diff from
the patch blobs (GitHub `/files` or Forgejo's split `.diff`),
wrapping each in unified-diff headers (`/dev/null` old side for
added files, `previous_filename` as the old path for renames). A
PR with no textual patches is an invalid target, not an empty
review.

## Checkout materialization

`materialize_pr_checkout` (`src/review.rs`) builds or reuses a
worktree of the PR head under
`~/.cache/code-reviewer/checkouts/<provider>-pr-<n>-<head_sha12>/`:

- Build: a local `Repository::clone` of the user's clone (usually
  hardlinked, and usually already containing the base commit),
  then `fetch refs/pull/{n}/head` from
  `{provider.url}/{owner}/{repo}.git`, then detached HEAD at the
  head OID with a forced checkout. The base branch is fetched
  best effort so scripts can `git diff base..head`. A failed
  upstream fetch is not fatal when the head commit already exists
  locally.
- Reuse: the `.taba-checkout-sha` marker (full head SHA, written
  last, inside the staging directory) must match; tracked files
  dirtied by earlier runs are reset, untracked artifacts persist.
  The staged-then-rename build (`rename` out of a `.staging-…`
  sibling) guarantees an interrupted build is never mistaken for a
  cache hit.

The checkout is what skill scripts use as cwd and what context
expansion reads; the review cache for a PR is keyed
`<provider>-pr-<head SHA>` (sanitized provider name) under the
same `~/.cache/code-reviewer` root (design 005).
