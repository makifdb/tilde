#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

BIN=${1:-target/debug/tcode}
if [[ ! -x "$BIN" ]]; then
  cargo build -p tcode
fi
BIN="$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")"
OUTSIDE="${HOME:-/tmp}/.tcode-sandbox-smoke-$$"
TMP=$(mktemp -d)
FIX=$(mktemp)
SESSION="tcode-sandbox-$$"
cleanup() {
  tmux kill-session -t "$SESSION" 2>/dev/null || true
  rm -rf "$TMP" "$FIX"
  rm -f "$OUTSIDE"
}
trap cleanup EXIT

cat >"$FIX" <<EOF
{"ToolCallDelta":{"index":0,"id":"c","name":"bash","arguments":"{\"command\":\"printf inside > inside.txt; printf escaped > $OUTSIDE\"}"}}
{"Done":{"stop":"stop"}}
{"Text":"sandbox run done"}
{"Done":{"stop":"stop"}}
EOF

set +e
(cd "$TMP" && "$BIN" --sandbox --yes --replay "$FIX" -p run >agent.out 2>agent.err)
STATUS=$?
set -e
if grep -qE 'sandbox unavailable|sandbox requested but unavailable|yolo requires' "$TMP/agent.err"; then
  cat "$TMP/agent.err" >&2
  echo "sandbox smoke SKIP: no capability on this host"
  exit 0
fi
if [[ $STATUS -ne 0 ]]; then
  echo "sandbox smoke FAILED: agent exited $STATUS" >&2
  cat "$TMP/agent.out" "$TMP/agent.err" >&2 || true
  exit 1
fi
if [[ ! -f "$TMP/inside.txt" ]]; then
  echo "sandbox smoke FAILED: workspace write was blocked" >&2
  cat "$TMP/agent.err" >&2 || true
  exit 1
fi
if [[ -e "$OUTSIDE" ]]; then
  echo "sandbox smoke FAILED: outside write escaped" >&2
  exit 1
fi
if ! grep -q 'bash exit 1' "$TMP/agent.err"; then
  echo "sandbox smoke FAILED: outside write did not fail" >&2
  cat "$TMP/agent.err" >&2 || true
  exit 1
fi
echo "sandbox confinement OK"

if command -v tmux >/dev/null 2>&1; then
  tmux new-session -d -s "$SESSION" -x 110 -y 30 "$BIN --tui --sandbox"
  sleep 0.9
  CAPTURE=$(tmux capture-pane -p -S -20 -t "$SESSION")
  tmux send-keys -t "$SESSION" C-d
  if ! grep -Eq 'sandbox: (seatbelt|bubblewrap)' <<<"$CAPTURE"; then
    echo "sandbox smoke FAILED: TUI status missing sandbox backend" >&2
    printf '%s\n' "$CAPTURE" >&2
    exit 1
  fi
  echo "sandbox TUI status OK"
else
  echo "sandbox TUI status SKIP: tmux not installed"
fi
