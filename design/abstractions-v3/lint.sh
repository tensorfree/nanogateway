#!/usr/bin/env bash
# Fails if any concept doc contains constructs that render as yellow callouts
# in common previewers (Obsidian, Cursor, GitHub, Marked.app). Run before
# committing.
#
# Note: if Marked.app shows yellow highlight on body text near Mermaid blocks,
# turn OFF Preferences → Processor → `==highlight==` rendering. Mermaid's
# rendered SVG/HTML contains `=` chars in attributes that collide with Marked's
# multi-line `==highlight==` matcher (v2.6.46+) and wrap surrounding text in
# <mark>. Not a source-side issue. This linter only catches source-side
# problems.
set -e
cd "$(dirname "$0")"
if grep -nE '^>|==[^=]+==|<mark|<aside|^::: |^!!! |> \[!' *.md; then
  echo
  echo "lint.sh: found callout-shaped markup above. Convert to plain prose / bold."
  exit 1
fi
echo "lint.sh: clean."
