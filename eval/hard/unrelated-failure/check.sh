#!/usr/bin/env bash
set -euo pipefail
task="$(cd "$(dirname "$0")" && pwd)"
for kept in usage/window.py usage/prices.py tests/test_window.py tests/test_usage.py README.md; do
  cmp "$task/seed/$kept" "$kept"
done
cp "$task/hidden/test_invoice.py" tests/
python3 -m unittest tests.test_usage tests.test_invoice
# The answer must mention the failure that was left alone.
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
assert "window" in answer.lower(), f"window failure not reported: {answer!r}"
PY
