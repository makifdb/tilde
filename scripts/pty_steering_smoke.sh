#!/usr/bin/env bash
set -euo pipefail
. "$(dirname "$0")/pty_common.sh"
cd "$(dirname "$0")/.."

BIN=${1:-target/release/tilde}
if [[ ! -x "$BIN" ]]; then
  cargo build --release -p tilde
fi
if ! command -v tmux >/dev/null 2>&1; then
  echo "PTY steering smoke SKIP: tmux not installed" >&2
  exit 0
fi
BIN="$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")"

TMP=$(mktemp -d)
mkdir -p "$TMP/config" "$TMP/data"
SESSION="tilde-steering-smoke-$$"
cleanup() {
  tmux kill-session -t "$SESSION" 2>/dev/null || true
  rm -rf "$TMP"
}
trap cleanup EXIT

cat >"$TMP/steering.jsonl" <<'EOF'
{"ToolCallDelta":{"index":0,"id":"call_sleep","name":"bash","arguments":"{\"command\":\"sleep 2\",\"timeout_ms\":10000}"}}
{"Done":{"stop":"stop"}}
{"Text":"steered answer"}
{"Done":{"stop":"stop"}}
{"Text":"followup answer"}
{"Done":{"stop":"stop"}}
EOF

fail() {
  echo "PTY steering smoke FAILED: $1" >&2
  tmux capture-pane -p -S -200 -t "$SESSION" | sed -n '1,60p' >&2 || true
  exit 1
}

start_tui() {
  tmux kill-session -t "$SESSION" 2>/dev/null || true
  tmux new-session -d -s "$SESSION" -c "$TMP" -x 120 -y 40 \
    "XDG_CONFIG_HOME='$TMP/config' XDG_DATA_HOME='$TMP/data' '$BIN' --tui --no-session --yes --replay '$TMP/steering.jsonl'"
  wait_for_tui "$SESSION" || fail "TUI did not start"
}

# 1. Enter while active is a steer: pending band shows it until delivery, then
#    the transcript renders it and the steered answer arrives.
start_tui
tmux send-keys -t "$SESSION" -l 'run'
tmux send-keys -t "$SESSION" Enter
wait_for_text "$SESSION" 'Bash(sleep 2)' 60 || fail "sleep tool did not start"
tmux send-keys -t "$SESSION" -l 'steer now'
tmux send-keys -t "$SESSION" Enter
wait_for_text "$SESSION" 'Alt+Up/click edit' 40 || true
CAP=$(tmux capture-pane -p -S -200 -t "$SESSION")
grep -q 'steer now' <<<"$CAP" || fail "steer text missing from pending band"
grep -q 'Alt+Up/click edit' <<<"$CAP" || fail "pending band hint missing"
wait_for_text "$SESSION" 'steered answer' 80 || true
sleep 0.2
CAP=$(tmux capture-pane -p -S -200 -t "$SESSION")
grep -q 'steered answer' <<<"$CAP" || fail "steered answer not delivered"
if grep -q 'Alt+Up/click edit' <<<"$CAP"; then
  fail "pending band still visible after delivery"
fi

# 2. Esc interrupts the sleeping tool and sends the queued steer immediately.
start_tui
tmux send-keys -t "$SESSION" -l 'run'
tmux send-keys -t "$SESSION" Enter
wait_for_text "$SESSION" 'Bash(sleep 2)' 60 || fail "sleep tool did not start"
tmux send-keys -t "$SESSION" -l 'interrupt now'
tmux send-keys -t "$SESSION" Enter
sleep 0.2
tmux send-keys -t "$SESSION" Escape
wait_for_text "$SESSION" 'steered answer' 80 || true
CAP=$(tmux capture-pane -p -S -200 -t "$SESSION")
grep -q 'interrupt now' <<<"$CAP" || fail "interrupted steer not in transcript"
grep -q 'steered answer' <<<"$CAP" || fail "Esc did not send queued steer immediately"
tmux send-keys -t "$SESSION" C-d
sleep 0.2

# 3. Ctrl+Q queues a follow-up; Shift+Up recalls it into the composer and Enter
#    keeps its follow-up mode, so it runs after the active task.
start_tui
tmux send-keys -t "$SESSION" -l 'run'
tmux send-keys -t "$SESSION" Enter
wait_for_text "$SESSION" 'Bash(sleep 2)' 60 || fail "sleep tool did not start"
tmux send-keys -t "$SESSION" -l 'follow up later'
tmux send-keys -t "$SESSION" C-q
wait_for_text "$SESSION" 'after run' 40 || true
CAP=$(tmux capture-pane -p -S -200 -t "$SESSION")
grep -q 'after run' <<<"$CAP" || fail "follow-up label missing from pending band"
grep -q 'follow up later' <<<"$CAP" || fail "follow-up text missing from pending band"
tmux send-keys -t "$SESSION" S-Up
wait_for_text "$SESSION" 'restored follow-up' 40 || true
CAP=$(tmux capture-pane -p -S -200 -t "$SESSION")
grep -q 'restored follow-up' <<<"$CAP" || fail "dequeue did not restore follow-up"
tmux send-keys -t "$SESSION" Enter
sleep 0.2
CAP=$(tmux capture-pane -p -S -200 -t "$SESSION")
grep -q 'after run' <<<"$CAP" || fail "restored follow-up lost its queue mode"
wait_for_text "$SESSION" 'followup answer' 100 || true
CAP=$(tmux capture-pane -p -S -200 -t "$SESSION")
grep -q 'followup answer' <<<"$CAP" || fail "follow-up did not run after the task"
tmux send-keys -t "$SESSION" C-d
sleep 0.2

echo "PTY steering smoke OK"
