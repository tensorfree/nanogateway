#!/bin/bash
# Rejects drift between the Rust toolchain pinned in
# `crates/rust-toolchain.toml` (the source of truth) and the hardcoded Rust
# versions elsewhere in the repo.
#
# Why this matters: when a `cargo` invocation runs in a directory governed by
# `rust-toolchain.toml`, the rustup proxy installs the pinned `channel` if it
# isn't already the active toolchain. If a Docker base image or a CI action
# installs a *different* version, that pinned toolchain gets re-downloaded at
# runtime (e.g. `info: downloading component 'rustc'`), adding minutes to every
# build/test run. Keeping every version reference equal to the pin avoids it.
set -euo pipefail

# Resolve repo root from this script's location so it runs from any cwd.
REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

TOOLCHAIN_FILE="$REPO_ROOT/crates/rust-toolchain.toml"

# Source of truth: the `channel = "X.Y.Z"` line in rust-toolchain.toml.
EXPECTED=$(sed -n 's/^[[:space:]]*channel[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' "$TOOLCHAIN_FILE")
if [ -z "$EXPECTED" ]; then
    echo "ERROR: could not read 'channel' from $TOOLCHAIN_FILE"
    exit 1
fi

echo "Expected Rust toolchain (from crates/rust-toolchain.toml): $EXPECTED"
echo ""

FOUND_ISSUES=0

# check_file <file> <description> <sed-extract-program>
# Extracts every version match the sed program emits and compares each to the
# pinned channel. Fails if a match differs; warns if there are no matches (the
# reference likely moved/renamed and this check has gone stale).
check_file() {
    local file="$1" desc="$2" sed_prog="$3"
    local rel="${file#"$REPO_ROOT"/}"
    echo "Checking $rel ($desc)..."

    if [ ! -f "$file" ]; then
        echo "  WARNING: $rel not found — update $0 if it moved"
        FOUND_ISSUES=1
        return
    fi

    local found
    found=$(sed -n "$sed_prog" "$file")
    if [ -z "$found" ]; then
        echo "  WARNING: no Rust version found — pattern may be stale, update $0"
        FOUND_ISSUES=1
        return
    fi

    local version
    while IFS= read -r version; do
        if [ "$version" = "$EXPECTED" ]; then
            echo "  OK: $version"
        else
            echo "  ERROR: found $version, expected $EXPECTED (matches crates/rust-toolchain.toml)"
            FOUND_ISSUES=1
        fi
    done <<< "$found"
}

# `FROM rust:X-slim` (and any other `rust:X` base) in the test image.
check_file "$REPO_ROOT/crates/Dockerfile.tests" "test container base image" \
    's/^FROM[[:space:]]\+rust:\([0-9]\+\.[0-9]\+\.[0-9]\+\).*/\1/p'

# `toolchain: "X"` passed to dtolnay/rust-toolchain in the validate-rust job.
check_file "$REPO_ROOT/.github/workflows/validate-rust.yml" "dtolnay/rust-toolchain pin" \
    's/^[[:space:]]*toolchain:[[:space:]]*"\([0-9]\+\.[0-9]\+\.[0-9]\+\)".*/\1/p'

echo ""
if [ "$FOUND_ISSUES" -eq 0 ]; then
    echo "All hardcoded Rust versions match crates/rust-toolchain.toml ($EXPECTED)."
    exit 0
else
    echo "Rust toolchain version drift detected — see errors above."
    echo "Update the offending file(s) to match crates/rust-toolchain.toml ($EXPECTED)."
    exit 1
fi
