#!/usr/bin/env bash
set -euo pipefail
. "$(dirname "$0")/pty_common.sh"
cd "$(dirname "$0")/.."

BIN=${1:-target/release/tilde}
if [[ ! -x "$BIN" ]]; then
  cargo build --release -p tilde
fi
BIN="$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")"

SESSION="tilde-input-guard-$$"
TMP=$(mktemp -d)
mkdir -p "$TMP/config" "$TMP/data"
cleanup() {
  tmux kill-session -t "$SESSION" 2>/dev/null || true
  rm -rf "$TMP"
}
trap cleanup EXIT

fail() {
  echo "input guard smoke FAILED: $1" >&2
  tmux capture-pane -p -t "$SESSION" >&2 || true
  exit 1
}
screen() { tmux capture-pane -p -t "$SESSION"; }

# A 41-line command that leaves a file behind if it ever runs.
python3 - "$TMP/replay.jsonl" <<'PY'
import json, sys
command = "\n".join([f"echo row-{i}" for i in range(1, 41)] + ["touch ran.txt"])
call = {"index": 0, "id": "c1", "name": "bash", "arguments": json.dumps({"command": command})}
done = {"Done": {"stop": "stop"}}
with open(sys.argv[1], "w") as out:
    for event in ({"ToolCallDelta": call}, done, {"Text": "done"}, done):
        out.write(json.dumps(event) + "\n")
PY

tmux new-session -d -s "$SESSION" -x 90 -y 24 -c "$TMP" \
  "XDG_CONFIG_HOME='$TMP/config' XDG_DATA_HOME='$TMP/data' '$BIN' --tui --no-session --ask 'Bash(*)' --replay '$TMP/replay.jsonl'"
wait_for_tui "$SESSION" || {
  echo "input guard smoke FAILED: TUI did not start" >&2
  exit 1
}
tmux send-keys -t "$SESSION" -l 'go'
tmux send-keys -t "$SESSION" Enter
# Keep typing across the moment the permission card opens.
for ch in m a y b e y y y; do
  tmux send-keys -t "$SESSION" -l "$ch"
  sleep 0.1
done
wait_for_text "$SESSION" 'Permission' 40 || true
CAPTURE=$(screen)
grep -q 'Permission' <<<"$CAPTURE" || fail "typing closed the permission card"
grep -q 'more lines' <<<"$CAPTURE" || fail "hidden command lines are not reported"
grep -q 'risk:' <<<"$CAPTURE" || fail "risk line is hidden"
[[ ! -e "$TMP/ran.txt" ]] || fail "typing approved the command"

tmux send-keys -t "$SESSION" End
sleep 0.3
grep -q 'touch ran.txt' <<<"$(screen)" || fail "command tail is unreachable"

# After a pause the card answers again and the draft is intact.
sleep 0.8
tmux send-keys -t "$SESSION" n
sleep 0.8
CAPTURE=$(screen)
! grep -q 'Permission' <<<"$CAPTURE" || fail "card did not accept a decision after the pause"
grep -q 'maybeyyy' <<<"$CAPTURE" || fail "typed draft was lost"
[[ ! -e "$TMP/ran.txt" ]] || fail "denied command ran"

# Esc clears the draft, then needs a second press to quit.
tmux send-keys -t "$SESSION" Escape
sleep 0.3
! grep -q 'maybeyyy' <<<"$(screen)" || fail "Esc did not clear the draft"
tmux send-keys -t "$SESSION" Escape
sleep 0.3
grep -q 'press Esc again to quit' <<<"$(screen)" || fail "Esc quit without a second press"
tmux send-keys -t "$SESSION" Escape
sleep 0.8
! tmux has-session -t "$SESSION" 2>/dev/null || fail "second Esc did not quit"

echo "input guard smoke OK"
