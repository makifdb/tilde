#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

cargo build --release -p tilde
BIN=target/release/tilde

echo "== process floor: --version =="
if command -v hyperfine >/dev/null 2>&1; then
  hyperfine --warmup 3 "$BIN --version"
else
  for _ in 1 2 3; do
    /usr/bin/time -p "$BIN" --version
  done
fi

echo "== print-mode RSS (not TUI idle) =="
if [[ "$(uname)" == "Darwin" ]]; then
  /usr/bin/time -l "$BIN" --provider mock -p hello >/dev/null
else
  /usr/bin/time -v "$BIN" --provider mock -p hello >/dev/null
fi

echo "== PTY first frame / first input =="
python3 scripts/pty_latency.py "$BIN"

echo "== binary size =="
ls -lh "$BIN"
