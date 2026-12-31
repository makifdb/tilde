#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

BIN=${1:-target/debug/tilde}
if [[ ! -x "$BIN" ]]; then
  cargo build -p tilde
fi
BIN="$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")"
ROOT="$(pwd)"
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
# An empty profile keeps the run on the mock provider.
export XDG_CONFIG_HOME="$TMP/config" XDG_DATA_HOME="$TMP/data"

PASS=0
FAIL=0
check() {
  local name=$1
  shift
  if "$@" >/dev/null 2>&1; then
    echo "PASS  $name"
    PASS=$((PASS + 1))
  else
    echo "FAIL  $name"
    FAIL=$((FAIL + 1))
  fi
}

check mock_print bash -c "[[ \"\$('$BIN' -p hello)\" == *'mock provider'* ]]"
check replay_exact bash -c "[[ \"\$('$BIN' --replay '$ROOT/fixtures/mock-stream.jsonl' -p hello)\" == 'Hello from recorded SSE.' ]]"
check tool_loop bash -c "out=\$('$BIN' --yes --replay '$ROOT/fixtures/mock-tool-stream.jsonl' -p run 2>&1); [[ \"\$out\" == *'tool ok'* && \"\$out\" == *'done'* ]]"
check catastrophic_guard bash -c "out=\$('$BIN' --yes --replay '$ROOT/fixtures/mock-catastrophic-stream.jsonl' -p run 2>&1); [[ \"\$out\" == *'blocked'* ]]"

(
  cd "$TMP"
  "$BIN" --plan --replay "$ROOT/fixtures/mock-write-stream.jsonl" -p run >/dev/null 2>&1
  [[ ! -e "$TMP/tui-approved.txt" ]]
) && {
  echo "PASS  plan_no_write"
  PASS=$((PASS + 1))
} || {
  echo "FAIL  plan_no_write"
  FAIL=$((FAIL + 1))
}

SOURCE="$TMP/source.jsonl"
FORK="$TMP/fork.jsonl"
check session_create "$BIN" --session "$SOURCE" -p one
check fork_create "$BIN" --fork "$SOURCE" --at 2 --session "$FORK" -p two
check fork_resume "$BIN" --resume "$FORK" -p three
ENTRY_FORK="$TMP/entry-fork.jsonl"
check entry_fork "$BIN" --fork "$SOURCE" --entry 2 --session "$ENTRY_FORK" -p four
check tree_view "$BIN" --tree --session "$SOURCE"

echo "eval smoke: $PASS passed, $FAIL failed"
[[ $FAIL -eq 0 ]]
