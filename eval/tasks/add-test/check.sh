#!/usr/bin/env bash
set -euo pipefail
grep -q 'fn doubles' src/lib.rs
cargo test --quiet
