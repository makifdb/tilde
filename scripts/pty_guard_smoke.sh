#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

BIN=${1:-target/debug/tilde}
WRITE_FIXTURE="$(pwd)/fixtures/mock-write-stream.jsonl"
CATA_FIXTURE="$(pwd)/fixtures/mock-catastrophic-stream.jsonl"
if [[ ! -x "$BIN" ]]; then
  cargo build -p tilde
fi
BIN="$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")"

TMP=$(mktemp -d)
mkdir -p "$TMP/config" "$TMP/data"
SESSION="tilde-guard-smoke-$$"
cleanup() {
  tmux kill-session -t "$SESSION" 2>/dev/null || true
  rm -rf "$TMP"
}
trap cleanup EXIT

# Plan mode must not write, and the statusline must show the mode.
tmux new-session -d -s "$SESSION" -c "$TMP" -x 120 -y 40 "XDG_CONFIG_HOME='$TMP/config' XDG_DATA_HOME='$TMP/data' '$BIN' --tui --plan --replay '$WRITE_FIXTURE'"
sleep 0.8
tmux send-keys -t "$SESSION" -l 'run'
tmux send-keys -t "$SESSION" Enter
sleep 0.8
CAPTURE=$(tmux capture-pane -p -S -200 -t "$SESSION")
grep -Eq "· plan( ·|$)" <<<"$CAPTURE" || {
  echo "guard smoke FAILED: plan mode missing from statusline" >&2
  sed -n '1,40p' <<<"$CAPTURE" >&2
  exit 1
}
[[ ! -f "$TMP/tui-approved.txt" ]] || {
  echo "guard smoke FAILED: plan mode wrote a file" >&2
  exit 1
}
tmux send-keys -t "$SESSION" C-d
sleep 0.2
tmux kill-session -t "$SESSION" 2>/dev/null || true

# Catastrophic command must be blocked even with explicit --yes.
tmux new-session -d -s "$SESSION" -c "$TMP" -x 120 -y 40 "XDG_CONFIG_HOME='$TMP/config' XDG_DATA_HOME='$TMP/data' '$BIN' --tui --yes --replay '$CATA_FIXTURE'"
sleep 0.8
tmux send-keys -t "$SESSION" -l 'run'
tmux send-keys -t "$SESSION" Enter
sleep 0.8
CAPTURE=$(tmux capture-pane -p -S -200 -t "$SESSION")
grep -q "blocked" <<<"$CAPTURE" || {
  echo "guard smoke FAILED: catastrophic command was not blocked" >&2
  sed -n '1,40p' <<<"$CAPTURE" >&2
  exit 1
}
tmux send-keys -t "$SESSION" C-d
sleep 0.2

echo "PTY guard smoke OK"
