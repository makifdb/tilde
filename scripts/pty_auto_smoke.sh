#!/usr/bin/env bash
set -euo pipefail
. "$(dirname "$0")/pty_common.sh"
cd "$(dirname "$0")/.."

BIN=${1:-target/debug/tilde}
SAFE_FIXTURE="$(pwd)/fixtures/mock-tool-stream.jsonl"
if [[ ! -x "$BIN" ]]; then
  cargo build -p tilde
fi
if ! command -v tmux >/dev/null 2>&1; then
  echo "PTY auto smoke SKIP: tmux not installed" >&2
  exit 0
fi
BIN="$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")"
TMP=$(mktemp -d)
mkdir -p "$TMP/config" "$TMP/data"
SESSION="tilde-auto-smoke-$$"
cleanup() {
  tmux kill-session -t "$SESSION" 2>/dev/null || true
  rm -rf "$TMP"
}
trap cleanup EXIT

# Safe command: no prompt, auto status, tool result.
tmux new-session -d -s "$SESSION" -c "$TMP" -x 120 -y 40 \
  "XDG_CONFIG_HOME='$TMP/config' XDG_DATA_HOME='$TMP/data' '$BIN' --tui --no-session --replay '$SAFE_FIXTURE'"
wait_for_tui "$SESSION" || {
  echo "PTY auto smoke FAILED: TUI did not start" >&2
  exit 1
}
tmux send-keys -t "$SESSION" -l 'run'
tmux send-keys -t "$SESSION" Enter
wait_for_text "$SESSION" 'done' 60 || true
CAPTURE=$(tmux capture-pane -p -S -200 -t "$SESSION")
if grep -q '\[y\] allow' <<<"$CAPTURE"; then
  echo "PTY auto smoke FAILED: safe command prompted" >&2
  sed -n '1,40p' <<<"$CAPTURE" >&2
  exit 1
fi
grep -q '· auto' <<<"$CAPTURE" || {
  echo "PTY auto smoke FAILED: auto mode missing from statusline" >&2
  sed -n '1,40p' <<<"$CAPTURE" >&2
  exit 1
}
grep -q 'done' <<<"$CAPTURE" || {
  echo "PTY auto smoke FAILED: run did not complete" >&2
  sed -n '1,40p' <<<"$CAPTURE" >&2
  exit 1
}
tmux send-keys -t "$SESSION" C-d
sleep 0.2
tmux kill-session -t "$SESSION" 2>/dev/null || true

# Risky command: denied without a permission card; the run continues.
cat >"$TMP/risky.jsonl" <<'EOF'
{"ToolCallDelta":{"index":0,"id":"c","name":"bash","arguments":"{\"command\":\"git push origin main\"}"}}
{"Done":{"stop":"stop"}}
{"Text":"done"}
{"Done":{"stop":"stop"}}
EOF
tmux new-session -d -s "$SESSION" -c "$TMP" -x 120 -y 40 \
  "XDG_CONFIG_HOME='$TMP/config' XDG_DATA_HOME='$TMP/data' '$BIN' --tui --auto --no-session --replay '$TMP/risky.jsonl'"
wait_for_tui "$SESSION" || {
  echo "PTY auto smoke FAILED: TUI did not start" >&2
  exit 1
}
tmux send-keys -t "$SESSION" -l 'run'
tmux send-keys -t "$SESSION" Enter
wait_for_text "$SESSION" 'done' 60 || true
CAPTURE=$(tmux capture-pane -p -S -200 -t "$SESSION")
if grep -q '\[y\] allow' <<<"$CAPTURE"; then
  echo "PTY auto smoke FAILED: risky command prompted" >&2
  sed -n '1,40p' <<<"$CAPTURE" >&2
  exit 1
fi
grep -q 'reviewer unavailable' <<<"$CAPTURE" || {
  echo "PTY auto smoke FAILED: risky command was not denied by auto mode" >&2
  sed -n '1,40p' <<<"$CAPTURE" >&2
  exit 1
}
grep -q 'done' <<<"$CAPTURE" || {
  echo "PTY auto smoke FAILED: run stopped after the auto-mode denial" >&2
  sed -n '1,40p' <<<"$CAPTURE" >&2
  exit 1
}
tmux send-keys -t "$SESSION" C-d
sleep 0.2

echo "PTY auto smoke OK"
