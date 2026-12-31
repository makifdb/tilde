#!/usr/bin/env bash
set -euo pipefail
. "$(dirname "$0")/pty_common.sh"
cd "$(dirname "$0")/.."

BIN=${1:-target/release/tilde}
if [[ ! -x "$BIN" ]]; then
  cargo build --release -p tilde
fi
BIN="$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")"

if ! command -v tmux >/dev/null 2>&1; then
  echo "PTY smoke SKIP: tmux not installed" >&2
  exit 0
fi

SESSION="tilde-smoke-$$"
OUT=$(mktemp)
# An empty profile keeps the run on the mock provider.
PROFILE=$(mktemp -d)
cleanup() {
  tmux kill-session -t "$SESSION" 2>/dev/null || true
  rm -f "$OUT"
  rm -rf "$PROFILE"
}
trap cleanup EXIT

tmux new-session -d -s "$SESSION" -x 120 -y 40 \
  "env XDG_CONFIG_HOME='$PROFILE' TILDE_SESSION_DIR='$PROFILE/sessions' '$BIN' --tui --provider mock"
wait_for_tui "$SESSION" || {
  echo "PTY smoke FAILED: TUI did not start" >&2
  exit 1
}
tmux send-keys -t "$SESSION" -l 'hello'
tmux send-keys -t "$SESSION" Enter
wait_for_text "$SESSION" 'Hello from the mock provider' 60 || true
tmux capture-pane -p -S -200 -t "$SESSION" >"$OUT"

if ! grep -q "Hello from the mock provider" "$OUT"; then
  echo "PTY smoke FAILED" >&2
  sed -n '1,40p' "$OUT" >&2
  exit 1
fi

# Fullscreen must redraw at the new size with one statusline.
tmux resize-window -t "$SESSION" -x 80 -y 24
sleep 0.8
tmux capture-pane -p -S -200 -t "$SESSION" >"$OUT"
if ! grep -q "Hello from the mock provider" "$OUT"; then
  echo "PTY resize smoke FAILED: transcript missing" >&2
  sed -n '1,40p' "$OUT" >&2
  exit 1
fi
STATUS_COUNT=$(grep -a -c "mock-model  ● ready" "$OUT" || true)
if [[ "$STATUS_COUNT" -ne 1 ]]; then
  echo "PTY resize smoke FAILED: expected 1 viewport, got $STATUS_COUNT" >&2
  sed -n '1,60p' "$OUT" >&2
  exit 1
fi

tmux send-keys -t "$SESSION" C-d
sleep 0.2

echo "PTY smoke OK"
echo "--- captured ---"
grep -a -n "Hello from the mock provider" "$OUT"
