#!/bin/bash
# Rejects any `Cargo.toml` git dependency on `tensorzero/tensorzero` that
# (a) doesn't pin a `rev` or `tag`, or (b) pins a commit/tag that isn't in
# `origin/main`'s history. Keeps us from merging branches that depend on
# unmerged upstream PRs.
set -euo pipefail

echo "Checking tensorzero/* git dependencies..."

# Find all Cargo.toml files (excluding node_modules and target).
CARGO_TOMLS=$(find . -name "Cargo.toml" -not -path "*/node_modules/*" -not -path "*/target/*")

# Temporary directory for cloning repos.
TEMP_DIR=$(mktemp -d)
trap "rm -rf $TEMP_DIR" EXIT

# Repositories to check (parallel arrays — bash 3.2 on macOS lacks `declare -A`).
REPO_NAMES=("tensorzero/tensorzero")
REPO_URLS=("https://github.com/tensorzero/tensorzero")

# Clone repos once (reused for all checks).
for i in "${!REPO_NAMES[@]}"; do
    repo_name="${REPO_NAMES[$i]}"
    repo_url="${REPO_URLS[$i]}"
    repo_dir="$TEMP_DIR/${repo_name//\//_}"
    echo "Cloning $repo_name..."
    git clone --filter=blob:none --no-checkout --quiet "$repo_url" "$repo_dir"
done

# Track if we found any issues.
FOUND_ISSUES=0

# Check each Cargo.toml.
for toml in $CARGO_TOMLS; do
    echo "Checking $toml..."

    # Read the file line by line.
    while IFS= read -r line; do
        # Check if this line contains a git dependency to one of our repos.
        for repo_name in "${REPO_NAMES[@]}"; do
            if echo "$line" | grep -q "git.*$repo_name"; then
                echo "  Found $repo_name dependency"

                # Check if it has a rev or tag.
                if ! echo "$line" | grep -qE '(rev|tag)[[:space:]]*='; then
                    echo "  ERROR: Dependency on $repo_name does not have 'rev' or 'tag' specified"
                    echo "     Line: $line"
                    FOUND_ISSUES=1
                    continue
                fi

                # Extract the rev or tag value. POSIX-character-class regex
                # (`[[:space:]]*`) so this runs on both BSD and GNU sed.
                REF=""
                REF_TYPE=""
                if echo "$line" | grep -q 'rev[[:space:]]*='; then
                    REF=$(echo "$line" | sed -n 's/.*rev[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p')
                    REF_TYPE="rev"
                elif echo "$line" | grep -q 'tag[[:space:]]*='; then
                    REF=$(echo "$line" | sed -n 's/.*tag[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p')
                    REF_TYPE="tag"
                fi

                if [ -z "$REF" ]; then
                    echo "  ERROR: Could not extract $REF_TYPE value from line"
                    echo "     Line: $line"
                    FOUND_ISSUES=1
                    continue
                fi

                echo "  Found $REF_TYPE: $REF"

                # Check if this ref is in main's history.
                repo_dir="$TEMP_DIR/${repo_name//\//_}"

                # For tags, we need to check refs/tags/TAG.
                if [ "$REF_TYPE" = "tag" ]; then
                    REF_TO_CHECK="refs/tags/$REF"
                else
                    REF_TO_CHECK="$REF"
                fi

                # Check if the ref exists first.
                if ! git -C "$repo_dir" rev-parse --verify "$REF_TO_CHECK^{commit}" &>/dev/null; then
                    echo "  ERROR: $REF_TYPE '$REF' does not exist in $repo_name"
                    FOUND_ISSUES=1
                    continue
                fi

                # Check if this ref is an ancestor of origin/main (i.e., in main's history).
                if ! git -C "$repo_dir" merge-base --is-ancestor "$REF_TO_CHECK" origin/main 2>/dev/null; then
                    echo "  ERROR: $REF_TYPE '$REF' is not in $repo_name's main branch history"
                    echo "     This means the commit is not merged into main yet"
                    FOUND_ISSUES=1
                else
                    echo "  OK: $REF_TYPE '$REF' is in main's history"
                fi
            fi
        done
    done < "$toml"
done

echo ""
if [ $FOUND_ISSUES -eq 0 ]; then
    echo "All tensorzero/* dependencies are properly pinned to refs in main's history."
    exit 0
else
    echo "Found issues with tensorzero/* dependencies."
    exit 1
fi
