#!/usr/bin/env bash
set -euo pipefail
. "$(dirname "$0")/pty_common.sh"
cd "$(dirname "$0")/.."

BIN=${1:-target/release/tilde}
if [[ ! -x "$BIN" ]]; then
  cargo build --release -p tilde
fi
BIN="$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")"

SESSION="tilde-redraw-$$"
TMP=$(mktemp -d)
mkdir -p "$TMP/config" "$TMP/data"
cleanup() {
  tmux kill-session -t "$SESSION" 2>/dev/null || true
  rm -rf "$TMP"
}
trap cleanup EXIT

tmux new-session -d -s "$SESSION" -x 90 -y 24 -c "$TMP" \
  "XDG_CONFIG_HOME='$TMP/config' XDG_DATA_HOME='$TMP/data' '$BIN' --tui --no-session --provider mock"
wait_for_tui "$SESSION" || {
  echo "redraw smoke FAILED: TUI did not start" >&2
  exit 1
}
tmux send-keys -t "$SESSION" -l '!sleep 5'
tmux send-keys -t "$SESSION" Enter
sleep 1
tmux pipe-pane -t "$SESSION" "cat > '$TMP/raw'"
sleep 2
tmux pipe-pane -t "$SESSION"
sleep 0.2

# Each frame is one synchronized update; the spinner needs 10 per second.
FRAMES=$(python3 -c 'import sys; print(open(sys.argv[1], "rb").read().count(b"\x1b[?2026h"))' "$TMP/raw")
echo "frames in 2s: $FRAMES"
[[ "$FRAMES" -ge 5 ]] || { echo "redraw smoke FAILED: spinner does not animate" >&2; exit 1; }
[[ "$FRAMES" -le 40 ]] || { echo "redraw smoke FAILED: redraws on every tick" >&2; exit 1; }
echo "redraw smoke OK"
