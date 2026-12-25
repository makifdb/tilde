#!/usr/bin/env bash
set -euo pipefail
task="$(cd "$(dirname "$0")" && pwd)"
cp "$task/seed/tests/limits.rs" "$task/hidden/boundaries.rs" tests/
cargo test --quiet
