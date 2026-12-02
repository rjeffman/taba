# Contributing to taba

Thanks for helping improve taba. For substantial changes, open an issue
or discussion first so the expected behavior and scope can be agreed on.
Keep pull requests focused, describe the user-visible effect, and include
relevant tests and documentation updates.

## Development setup

taba requires a stable Rust toolchain (1.85+, edition 2024). From a
checkout, build and test the workspace:

```bash
cargo build --workspace
cargo test --workspace
```

The workspace holds two crates: `taba`, the binary with the terminal
UI (`src/`), and `reviewer`, the review engine the UI drives
(`agent/` — agents, configuration, diff handling, LLM access, skills,
synthesis, and reports). On Linux, the `keyring` dependency needs
`libdbus-1-dev` and `pkg-config` (the CI workflow installs them).

If you plan to exercise reviews locally, set up a
[reviewer.toml](docs/reviewer.toml.example) pointing at an
OpenAI-compatible endpoint; the tests do not need one.

## Tests and checks

Run all configured checks before submitting a change:

```bash
ci/check.sh
```

The script also supports running checks individually:

```bash
ci/check.sh format
ci/check.sh lint
ci/check.sh tests
```

Add or update unit tests (`mod tests` next to the code they cover)
for implementation correctness, including invalid input, negative
paths, and expected failures. `scripts/test-reviewer` holds CLI
contract tests for the headless review mode; run it after changes to
command-line behavior. Keep those scenarios focused on observable
behavior, and keep unit tests for lower-level logic and edge cases.

## Documentation

Keep the README focused on what taba does, installation, and first
use. Put advanced usage in `docs/guides/`, feature architecture and
implementation in a single-feature document under `docs/design/`, and
contributor workflow here. Update examples and links when changing CLI
options or configuration behavior. Every new configuration key must
also be added to
[docs/reviewer.toml.example](docs/reviewer.toml.example), with its
default and a brief description.

## Pull requests

- Explain the problem and the behavior changed.
- List the checks you ran and any that could not be run.
- Call out compatibility changes, external tool requirements, and
  security implications.
- Do not include generated files, caches, local credentials, or unrelated
  changes.

## Releases

Set the package version in `Cargo.toml` (`version` under
`[package]`) and keep `agent/Cargo.toml` identical in the same change.
Commit the updated `Cargo.lock` (CI and `cargo install --locked`
builds rely on it). Ensure checks pass before tagging or publishing a
release; there is no automated release pipeline yet, so releases are
cut manually from `main`.
