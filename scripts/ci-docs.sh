#!/bin/bash
# Checks docs/README.md completeness and relative links/anchors in
# docs/README.md and docs/architecture.md.
# Runs tests/docs_index.rs without Cargo or the crate (which builds only on
# macOS) so it runs on Linux for every change. See docs/ci.md.
set -euo pipefail
cd "$(dirname "$0")/.."

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
CARGO_MANIFEST_DIR="$PWD" rustc --edition 2021 --test -o "$work/docs_index" tests/docs_index.rs
"$work/docs_index"
