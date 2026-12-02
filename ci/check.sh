#!/usr/bin/env bash
# CI checks for the taba workspace: formatting, linting, unit tests.
#
# Usage: ci/check.sh [CHECK]
#
# With no CHECK (or "all"), every check runs; otherwise only the
# named one. --help lists the options.
set -euo pipefail

cd "$(dirname "$0")/.."

stage() { printf '\n==> %s\n' "$1"; }
fail() { printf '\n✗ %s failed\n' "$1" >&2; exit 1; }

run_format() {
    stage "cargo fmt --check"
    cargo fmt --all --check || fail "format"
}

run_lint() {
    stage "cargo clippy"
    cargo clippy --workspace --all-targets -- -D warnings || fail "clippy"
}

run_tests() {
    stage "cargo test"
    cargo test --workspace || fail "tests"
}

usage() {
    cat <<'EOF'
Usage: ci/check.sh [CHECK]

Runs CI checks for the taba workspace: code format, linter, and unit
tests. With no CHECK, runs all of them.

Checks:
  all      format, lint, and tests (default)
  format   cargo fmt --all --check
  lint     cargo clippy --workspace --all-targets -- -D warnings
  tests    cargo test --workspace
EOF
}

if [ $# -gt 1 ]; then
    printf 'too many arguments: %s\n\n' "$*" >&2
    usage >&2
    exit 2
fi

check="${1:-all}"
if [ $# -eq 0 ]; then
    printf "no check specified; running 'all'\n"
fi

case "$check" in
    all)
        run_format
        run_lint
        run_tests
        ;;
    format | fmt)
        check=format
        run_format
        ;;
    lint | linter | clippy)
        check=lint
        run_lint
        ;;
    tests | test)
        check=tests
        run_tests
        ;;
    -h | --help | help)
        usage
        exit 0
        ;;
    *)
        printf 'unknown check: %s\n\n' "$check" >&2
        usage >&2
        exit 2
        ;;
esac

printf '\n✓ %s passed\n' "$check"
