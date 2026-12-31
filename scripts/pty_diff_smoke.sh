#!/usr/bin/env bash
set -euo pipefail
. "$(dirname "$0")/pty_common.sh"
cd "$(dirname "$0")/.."

BIN=${1:-target/debug/tilde}
FIXTURE="$(pwd)/fixtures/mock-edit-stream.jsonl"
if [[ ! -x "$BIN" ]]; then
  cargo build -p tilde
fi
BIN="$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")"

TMP=$(mktemp -d)
mkdir -p "$TMP/config" "$TMP/data"
printf 'hello\n' >"$TMP/a.txt"
SESSION="tilde-diff-smoke-$$"
cleanup() {
  tmux kill-session -t "$SESSION" 2>/dev/null || true
  rm -rf "$TMP"
}
trap cleanup EXIT

tmux new-session -d -s "$SESSION" -c "$TMP" -x 120 -y 40 "XDG_CONFIG_HOME='$TMP/config' XDG_DATA_HOME='$TMP/data' '$BIN' --tui --no-session --replay '$FIXTURE'"
wait_for_tui "$SESSION" || {
  echo "diff smoke FAILED: TUI did not start" >&2
  exit 1
}
# Auto mode applies the edit without a prompt; full cards show the diff preview.
tmux send-keys -t "$SESSION" -l '/toolcalls full'
tmux send-keys -t "$SESSION" Enter
sleep 0.3
tmux send-keys -t "$SESSION" -l 'run'
tmux send-keys -t "$SESSION" Enter
wait_for_text "$SESSION" 'done' 60 || true

CAPTURE=$(tmux capture-pane -p -S -200 -t "$SESSION")
if [[ "$(cat "$TMP/a.txt")" != "world" ]]; then
  echo "diff smoke FAILED: edit was not applied" >&2
  sed -n '1,50p' <<<"$CAPTURE" >&2
  exit 1
fi
grep -q -- "-hello" <<<"$CAPTURE" || {
  echo "diff smoke FAILED: removed line not shown" >&2
  sed -n '1,50p' <<<"$CAPTURE" >&2
  exit 1
}
grep -q -- "+world" <<<"$CAPTURE" || {
  echo "diff smoke FAILED: added line not shown" >&2
  sed -n '1,50p' <<<"$CAPTURE" >&2
  exit 1
}

tmux send-keys -t "$SESSION" C-d
sleep 0.2
echo "PTY diff smoke OK"
