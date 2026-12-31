#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

BIN=${1:-target/debug/tilde}
FIXTURE="$(pwd)/fixtures/mock-write-stream.jsonl"
if [[ ! -x "$BIN" ]]; then
  cargo build -p tilde
fi
BIN="$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")"
if [[ ! -f "$FIXTURE" ]]; then
  echo "missing fixture: $FIXTURE" >&2
  exit 1
fi

TMP=$(mktemp -d)
mkdir -p "$TMP/config" "$TMP/data"
SESSION="tilde-approval-smoke-$$"
cleanup() {
  tmux kill-session -t "$SESSION" 2>/dev/null || true
  rm -rf "$TMP"
}
trap cleanup EXIT

tmux new-session -d -s "$SESSION" -c "$TMP" -x 120 -y 40 "XDG_CONFIG_HOME='$TMP/config' XDG_DATA_HOME='$TMP/data' '$BIN' --tui --no-session --replay '$FIXTURE'"
wait_for() {
  local pattern="$1" tries="${2:-50}"
  for _ in $(seq 1 "$tries"); do
    tmux capture-pane -p -S -200 -t "$SESSION" | grep -q "$pattern" && return 0
    sleep 0.1
  done
  return 1
}
wait_for '· auto' || {
  echo "PTY approval smoke FAILED: TUI did not start" >&2
  tmux capture-pane -p -S -200 -t "$SESSION" | sed -n '1,40p' >&2
  exit 1
}
# --tui starts in auto mode; cycle auto -> yolo -> plan -> manual so the write opens a modal.
tmux send-keys -t "$SESSION" BTab
tmux send-keys -t "$SESSION" BTab
tmux send-keys -t "$SESSION" BTab
wait_for '· manual' || {
  echo "PTY approval smoke FAILED: manual mode not selected" >&2
  tmux capture-pane -p -S -200 -t "$SESSION" | sed -n '1,40p' >&2
  exit 1
}
tmux send-keys -t "$SESSION" -l 'run'
tmux send-keys -t "$SESSION" Enter
wait_for "Allow once" || {
  echo "PTY approval smoke FAILED: permission modal not shown" >&2
  tmux capture-pane -p -S -200 -t "$SESSION" | sed -n '1,40p' >&2
  exit 1
}
CAPTURE=$(tmux capture-pane -p -S -200 -t "$SESSION")
if ! grep -q "Permission" <<<"$CAPTURE"; then
  echo "PTY approval smoke FAILED: permission modal not shown" >&2
  sed -n '1,40p' <<<"$CAPTURE" >&2
  exit 1
fi

sleep 0.6
tmux send-keys -t "$SESSION" 'y'
for _ in $(seq 1 30); do
  [[ -f "$TMP/tui-approved.txt" ]] && break
  sleep 0.1
done
if [[ ! -f "$TMP/tui-approved.txt" ]]; then
  echo "PTY approval smoke FAILED: file was not written" >&2
  tmux capture-pane -p -S -200 -t "$SESSION" | sed -n '1,40p' >&2
  exit 1
fi
if [[ "$(cat "$TMP/tui-approved.txt")" != "approved" ]]; then
  echo "PTY approval smoke FAILED: unexpected file content" >&2
  exit 1
fi

tmux send-keys -t "$SESSION" C-d
sleep 0.2
echo "PTY approval smoke OK"
