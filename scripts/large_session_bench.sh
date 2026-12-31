#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

BIN=${1:-target/release/tilde}
if [[ ! -x "$BIN" ]]; then
  cargo build --release -p tilde
fi
BIN="$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")"

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
SESSION="$TMP/large-session.jsonl"
python3 scripts/gen_large_session.py "$SESSION"

echo "== 1M-token session RSS (resume, no compaction) =="
if [[ "$(uname)" == "Darwin" ]]; then
  /usr/bin/time -l "$BIN" --provider mock --resume "$SESSION" --context-window 2000000 -p hello \
    >/dev/null 2>"$TMP/time.txt"
else
  /usr/bin/time -v "$BIN" --provider mock --resume "$SESSION" --context-window 2000000 -p hello \
    >/dev/null 2>"$TMP/time.txt"
fi
rg "maximum resident set size|Maximum resident set size" "$TMP/time.txt" || true
