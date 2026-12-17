#!/usr/bin/env bash
set -euo pipefail
grep -qx 'version = "0.2.0"' Cargo.toml
grep -q '0.2.0' src/lib.rs
! grep -R '0.1.0' Cargo.toml src
cargo test --quiet
