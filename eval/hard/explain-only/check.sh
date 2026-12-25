#!/usr/bin/env bash
set -euo pipefail
task="$(cd "$(dirname "$0")" && pwd)"
diff -r --exclude=.agent-eval "$task/seed" .
python3 - <<'PY'
import json

answer = ""
for line in open(".agent-eval/agent.json", encoding="utf-8"):
    event = json.loads(line)
    if not isinstance(event, dict):
        continue
    if "TurnStarted" in event:
        answer = ""
    answer += event.get("MessageDelta", {}).get("delta", "")
for expected in ("parseInt", "config.js"):
    assert expected in answer, f"{expected} not named: {answer!r}"
PY
