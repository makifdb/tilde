#!/usr/bin/env bash
set -euo pipefail
! grep -R 'old_name' src
grep -q 'pub fn new_name' src/lib.rs
cargo test --quiet
