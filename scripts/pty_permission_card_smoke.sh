#!/usr/bin/env bash
set -euo pipefail
. "$(dirname "$0")/pty_common.sh"
cd "$(dirname "$0")/.."

BIN=${1:-target/release/tilde}
FIXTURE="$(pwd)/fixtures/mock-long-command.jsonl"
if [[ ! -x "$BIN" ]]; then
  cargo build --release -p tilde
fi
BIN="$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")"

SESSION="tilde-perm-$$"
TMP=$(mktemp -d)
mkdir -p "$TMP/config" "$TMP/data"
cleanup() {
  tmux kill-session -t "$SESSION" 2>/dev/null || true
  rm -rf "$TMP"
}
trap cleanup EXIT

# Auto mode denies unresolved exec; an explicit ask rule opens the permission modal.
tmux new-session -d -s "$SESSION" -x 120 -y 40 -c "$TMP" \
  "XDG_CONFIG_HOME='$TMP/config' XDG_DATA_HOME='$TMP/data' '$BIN' --tui --no-session --ask 'Bash(*)' --replay '$FIXTURE'"
wait_for_tui "$SESSION" || {
  echo "permission smoke: TUI did not start" >&2
  exit 1
}
tmux send-keys -t "$SESSION" -l "run the long command"
tmux send-keys -t "$SESSION" Enter
wait_for_text "$SESSION" 'Permission' 60 || true

CAP=$(tmux capture-pane -p -S -200 -t "$SESSION")
COUNT=$(printf '%s' "$CAP" | tr -cd 'x' | wc -c | tr -d ' ')
printf '%s\n' "$CAP" | tail -12
printf 'visible command chars: %s\n' "$COUNT"

grep -q 'Permission' <<<"$CAP" || { echo "permission smoke: no card" >&2; exit 1; }
[[ "$COUNT" -ge 240 ]] || { echo "permission smoke: command truncated" >&2; exit 1; }
if grep -q '…' <<<"$CAP"; then
  echo "permission smoke: ellipsis still present" >&2
  exit 1
fi

sleep 0.6
tmux send-keys -t "$SESSION" n
sleep 0.2
tmux send-keys -t "$SESSION" C-d
echo "permission card smoke OK"
