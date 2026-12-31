#!/usr/bin/env bash
set -euo pipefail
. "$(dirname "$0")/pty_common.sh"
cd "$(dirname "$0")/.."

BIN=${1:-target/release/tilde}
FIXTURE="$(pwd)/fixtures/mock-sleep-stream.jsonl"
if [[ ! -x "$BIN" ]]; then
  cargo build --release -p tilde
fi
BIN="$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")"

SESSION="tilde-spinner-$$"
cleanup() {
  tmux kill-session -t "$SESSION" 2>/dev/null || true
}
trap cleanup EXIT

TMP=$(mktemp -d)
mkdir -p "$TMP/config" "$TMP/data"
tmux new-session -d -s "$SESSION" -x 120 -y 40 -c "$TMP" \
  "XDG_CONFIG_HOME='$TMP/config' XDG_DATA_HOME='$TMP/data' '$BIN' --tui --no-session --yes --replay '$FIXTURE'"
wait_for_tui "$SESSION" || {
  echo "spinner smoke: TUI did not start" >&2
  exit 1
}
tmux send-keys -t "$SESSION" -l "run the sleep check"
tmux send-keys -t "$SESSION" Enter
wait_for_text "$SESSION" 'Bash(sleep 2)' 60 || true
FIRST=$(tmux capture-pane -p -t "$SESSION")
sleep 0.6
SECOND=$(tmux capture-pane -p -t "$SESSION")
rm -rf "$TMP"

printf '%s\n' "$FIRST" | tail -4
printf '%s\n' "$SECOND" | tail -4

grep -q 'running' <<<"$FIRST" || { echo "spinner smoke: missing running state" >&2; exit 1; }
grep -q 'Bash(sleep 2)' <<<"$FIRST" || { echo "spinner smoke: missing running tool label" >&2; exit 1; }
grep -Eq '⠋|⠙|⠹|⠸|⠼|⠴|⠦|⠧|⠇|⠏' <<<"$FIRST" || { echo "spinner smoke: missing spinner" >&2; exit 1; }
if [[ "$FIRST" == "$SECOND" ]]; then
  echo "spinner smoke: frame did not animate" >&2
  exit 1
fi
echo "spinner smoke OK"
