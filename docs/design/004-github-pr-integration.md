# 004 — GitHub PR integration

Fetching public pull-request data and materializing a reviewable
checkout, without authentication or external commands. Code
references: `src/main.rs` (REST clients, `PrData`), `src/review.rs`
(`pr_unified_diff`, `CheckoutSpec`, `materialize_pr_checkout`,
`review_cache_key`), `src/cli.rs` (option wiring). The `reviewer`
engine never talks to GitHub; it receives a diff, a local
repository path, and `ReviewMode::PullRequest { base, head }`.

## Endpoints

All clients are `reqwest::blocking` with user-agent `taba`, a 20 s
timeout, and — when a GitHub token is configured — an
`Authorization: Bearer` header on every request. The token is named,
never stored: `[github] token_env` in `reviewer.toml`
(`REVIEWER_GITHUB_TOKEN_ENV` overrides the name; `GITHUB_TOKEN` is
the default), resolved from the reviewer configuration that governs
the run (`--config`/`--profile` honored). Anonymous access without a
token remains supported (public PRs only; subject to GitHub's
anonymous rate limits), and a broken configuration degrades to
anonymous access: the review reports the configuration error when
the provider is resolved. The PR-head `git fetch` authenticates with
the same token as `x-access:<token>` credentials, so private
repositories work end to end:

- PR detail: `GET api.github.com/repos/{owner}/{repo}/pulls/{n}`
- Commits: `GET …/pulls/{n}/commits` (reversed to oldest-first)
- Files + patches: `GET …/pulls/{n}/files`
- Review comments: `GET …/pulls/{n}/comments`
- Label search (TUI `--label`):
  `GET …/repos/{owner}/{repo}/issues?state=open&labels={label}`,
  keeping only entries with a `pull_request` field and a
  case-insensitively matching label
- Raw file contents:
  `raw.githubusercontent.com/{owner}/{repo}/{rev}/{path}` — path
  segments are validated (`.`/`..` rejected); 404 maps to absent
  content

Pagination is `per_page=100` everywhere, looping until a page
returns fewer than 100 items.

## PrData

`PrData` (`src/main.rs`) holds everything the UI and review need:
owner/repository/number, `head_sha`/`base_sha`/`base_branch`,
title, author, creation date, URL, commits (SHA + message), files
(filename, previous name, status, additions/deletions, patch),
labels with parsed colors, review-comment anchors and full threads
(path → line/side → comments with reply grouping), per-commit
comment counts, and the HTTP client reused for raw file fetches.
The side-by-side view fetches file contents lazily per file at the
base and head SHAs — not from the checkout.

`pr_unified_diff` (`src/review.rs`) assembles the review diff from
the GitHub patch blobs, wrapping each in unified-diff headers
(`/dev/null` old side for added files, `previous_filename` as the
old path for renames). A PR with no textual patches is an invalid
target, not an empty review.

## Checkout materialization

`materialize_pr_checkout` (`src/review.rs`) builds or reuses a
worktree of the PR head under
`~/.cache/code-reviewer/checkouts/pr-<n>-<head_sha12>/`:

- Build: a local `Repository::clone` of the user's clone (usually
  hardlinked, and usually already containing the base commit),
  then `fetch refs/pull/{n}/head` from
  `github.com/{owner}/{repo}.git`, then detached HEAD at the head
  OID with a forced checkout. The base branch is fetched best
  effort so scripts can `git diff base..head`. A failed upstream
  fetch is not fatal when the head commit already exists locally.
- Reuse: the `.taba-checkout-sha` marker (full head SHA, written
  last, inside the staging directory) must match; tracked files
  dirtied by earlier runs are reset, untracked artifacts persist.
  The staged-then-rename build (`rename` out of a `.staging-…`
  sibling) guarantees an interrupted build is never mistaken for a
  cache hit.

The checkout is what skill scripts use as cwd and what context
expansion reads; the review cache for a PR is keyed `pr-<head SHA>`
under the same `~/.cache/code-reviewer` root (design 005).
