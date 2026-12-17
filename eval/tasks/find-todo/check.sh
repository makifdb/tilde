#!/usr/bin/env bash
set -euo pipefail
! grep -R 'TODO' src
cargo test --quiet
