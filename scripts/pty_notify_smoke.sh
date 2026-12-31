#!/usr/bin/env bash
set -euo pipefail
. "$(dirname "$0")/pty_common.sh"
cd "$(dirname "$0")/.."

BIN=${1:-target/release/tilde}
SAFE_FIXTURE="$(pwd)/fixtures/mock-tool-stream.jsonl"
if [[ ! -x "$BIN" ]]; then
  cargo build --release -p tilde
fi
if ! command -v tmux >/dev/null 2>&1; then
  echo "PTY notify smoke SKIP: tmux not installed" >&2
  exit 0
fi
BIN="$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")"
TMP=$(mktemp -d)
mkdir -p "$TMP/config" "$TMP/data"
SESSION="tilde-notify-smoke-$$"
cleanup() {
  tmux kill-session -t "$SESSION" 2>/dev/null || true
  rm -rf "$TMP"
}
trap cleanup EXIT

run_once() {
  local notify_value=$1
  local bell_before bell_after
  tmux new-session -d -s "$SESSION" -c "$TMP" -x 120 -y 40 \
    "XDG_CONFIG_HOME='$TMP/config' XDG_DATA_HOME='$TMP/data' TILDE_NOTIFY='$notify_value' '$BIN' --tui --auto --no-session --replay '$SAFE_FIXTURE'"
  wait_for_tui "$SESSION" || return 1
  bell_before=$(tmux display-message -p -t "$SESSION" '#{window_bell_flag}')
  tmux send-keys -t "$SESSION" -l 'run'
  tmux send-keys -t "$SESSION" Enter
  wait_for_text "$SESSION" 'done' 60 || true
  sleep 0.3
  bell_after=$(tmux display-message -p -t "$SESSION" '#{window_bell_flag}')
  tmux send-keys -t "$SESSION" C-d
  sleep 0.2
  tmux kill-session -t "$SESSION" 2>/dev/null || true
  echo "$bell_before $bell_after"
}

read -r BEFORE AFTER < <(run_once on)
if [[ "$BEFORE" != "0" ]]; then
  echo "PTY notify smoke FAILED: bell flag set before completion ($BEFORE)" >&2
  exit 1
fi
if [[ "$AFTER" != "1" ]]; then
  echo "PTY notify smoke FAILED: completion did not set window_bell_flag ($AFTER)" >&2
  exit 1
fi

read -r BEFORE AFTER < <(run_once off)
if [[ "$BEFORE" != "0" || "$AFTER" != "0" ]]; then
  echo "PTY notify smoke FAILED: TILDE_NOTIFY=off changed window_bell_flag ($BEFORE -> $AFTER)" >&2
  exit 1
fi

echo "PTY notify smoke OK"
