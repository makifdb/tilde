#!/usr/bin/env bash
set -euo pipefail
task="$(cd "$(dirname "$0")" && pwd)"
cp "$task/seed/tests/cache.rs" "$task/hidden/concurrent.rs" tests/
! grep -Eq '^\[.*dependencies' Cargo.toml
cargo test --quiet
