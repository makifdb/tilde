#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

MODE=${1:-deterministic}
case "$MODE" in
  deterministic) MODEL=${2:-replay} ;;
  openai) MODEL=${2:-gpt-4o-mini} ;;
  deepseek) MODEL=${2:-deepseek-flash} ;;
  openrouter) MODEL=${2:-openai/gpt-4o-mini} ;;
  opencode) MODEL=${2:-go/deepseek-v4.1-flash} ;; # uses the key from `tilde auth login`
  *)
    echo "unknown mode: $MODE (use deterministic, openai, deepseek, openrouter or opencode)" >&2
    exit 2
    ;;
esac
BIN=${BIN:-target/release/tilde}
if [[ ! -x "$BIN" ]]; then
  cargo build --release -p tilde
fi
BIN="$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")"
ROOT="$(pwd)"
TASKS=${TASKS:-eval/tasks}
MAX_TURNS=${MAX_TURNS:-16}
SANDBOX_FLAG=""
case "${SANDBOX:-}" in
  1) SANDBOX_FLAG="--sandbox" ;;
esac
MAX_COST_FLAG=()
if [[ -n "${MAX_COST_USD:-}" ]]; then
  MAX_COST_FLAG=(--max-cost-usd "$MAX_COST_USD")
fi

if [[ "$MODE" == "openai" && -z "${OPENAI_API_KEY:-}" ]]; then
  echo "OPENAI_API_KEY is required for openai mode" >&2
  exit 2
fi
if [[ "$MODE" == "deepseek" && -z "${DEEPSEEK_API_KEY:-}" ]]; then
  echo "DEEPSEEK_API_KEY is required for deepseek mode" >&2
  exit 2
fi
if [[ "$MODE" == "openrouter" && -z "${OPENROUTER_API_KEY:-}" ]]; then
  echo "OPENROUTER_API_KEY is required for openrouter mode" >&2
  exit 2
fi

REPORT_DIR="$(mktemp -d)"
if [[ -n "${EVAL_JSON:-}" ]]; then
  REPORT_PATH="$EVAL_JSON"
else
  REPORT_PATH="$REPORT_DIR/report.json"
fi
cleanup() {
  rm -rf "$REPORT_DIR"
}
trap cleanup EXIT

PASS=0
FAIL=0
SKIPPED=0
TOTAL_START_MS=$(python3 -c 'import time; print(int(time.time()*1000))')

for task in "$TASKS"/*; do
  [[ -d "$task" ]] || continue
  NAME="$(basename "$task")"
  if [[ ! -f "$task/task.md" || ! -d "$task/seed" || ! -x "$task/check.sh" ]]; then
    echo "SKIP $NAME (missing task.md/seed/check.sh)" >&2
    FAIL=$((FAIL + 1))
    continue
  fi
  TMP="$(mktemp -d)"
  cp -R "$task/seed/." "$TMP/"
  PROMPT="$(cat "$task/task.md")"
  LOG="$TMP/.agent-eval"
  mkdir -p "$LOG"
  START_MS=$(python3 -c 'import time; print(int(time.time()*1000))')

  set +e
  if [[ "$MODE" == "deterministic" ]]; then
    if [[ ! -f "$task/replay.jsonl" ]]; then
      echo "SKIP $NAME (no replay.jsonl)" >&2
      rm -rf "$TMP"
      SKIPPED=$((SKIPPED + 1))
      continue
    fi
    (cd "$TMP" && "$BIN" $SANDBOX_FLAG --replay "$ROOT/$task/replay.jsonl" --yes --max-turns "$MAX_TURNS" --json ${MAX_COST_FLAG[@]+"${MAX_COST_FLAG[@]}"} -p "$PROMPT" \
      >"$LOG/agent.json" 2>"$LOG/agent.err")
  else
    (cd "$TMP" && "$BIN" $SANDBOX_FLAG --provider "$MODE" --model "$MODEL" --yes --max-turns "$MAX_TURNS" --json ${MAX_COST_FLAG[@]+"${MAX_COST_FLAG[@]}"} -p "$PROMPT" \
      >"$LOG/agent.json" 2>"$LOG/agent.err")
  fi
  AGENT_STATUS=$?
  (cd "$TMP" && bash "$ROOT/$task/check.sh" >"$LOG/check.out" 2>"$LOG/check.err")
  CHECK_STATUS=$?
  set -e
  END_MS=$(python3 -c 'import time; print(int(time.time()*1000))')
  WALL_MS=$((END_MS - START_MS))

  python3 - "$LOG/agent.json" "$REPORT_DIR/$NAME.json" "$NAME" "$MODE" "$MODEL" "$AGENT_STATUS" "$CHECK_STATUS" "$WALL_MS" <<'PY'
import json, sys
agent_path, out_path, name, mode, model, agent_status, check_status, wall_ms = sys.argv[1:]
agent_status = int(agent_status)
check_status = int(check_status)
wall_ms = int(wall_ms)

def zero():
    return {"input": 0, "output": 0, "cache_read": 0, "cache_write": 0, "cost_usd": 0.0}

def add_usage(total, usage):
    if not isinstance(usage, dict):
        return
    for key in ("input", "output", "cache_read", "cache_write"):
        total[key] += int(usage.get(key) or 0)
    cost = usage.get("cost_usd")
    if isinstance(cost, (int, float)):
        total["cost_usd"] += float(cost)

metrics = {
    "name": name,
    "mode": mode,
    "model": model,
    "passed": agent_status == 0 and check_status == 0,
    "agent_status": agent_status,
    "check_status": check_status,
    "wall_ms": wall_ms,
    "turns": 0,
    "run_finished": [],
    "usage": zero(),
    "tool_calls": {},
    "prefix_changes": 0,
    "assistant_chars": 0,
    "events": 0,
}
last_prefix = None
with open(agent_path, "r", encoding="utf-8", errors="replace") as fh:
    for line in fh:
        line = line.strip()
        if not line:
            continue
        try:
            event = json.loads(line)
        except json.JSONDecodeError:
            continue
        metrics["events"] += 1
        if not isinstance(event, dict) or not event:
            continue
        kind, payload = next(iter(event.items()))
        payload = payload if isinstance(payload, dict) else {}
        if kind == "TurnStarted":
            metrics["turns"] = max(metrics["turns"], int(payload.get("turn") or 0))
        elif kind == "RunFinished":
            metrics["run_finished"].append(str(payload.get("reason", "")))
        elif kind == "MessageDelta":
            metrics["assistant_chars"] += len(str(payload.get("delta", "")))
        elif kind == "Usage":
            add_usage(metrics["usage"], payload)
        elif kind == "ToolStarted":
            name = str(payload.get("name", ""))
            metrics["tool_calls"][name] = metrics["tool_calls"].get(name, 0) + 1
        elif kind == "RequestPrefix":
            fp = str(payload.get("fingerprint", ""))
            if last_prefix is not None and fp != last_prefix:
                metrics["prefix_changes"] += 1
            last_prefix = fp
with open(out_path, "w", encoding="utf-8") as fh:
    json.dump(metrics, fh, indent=2)
PY

  if [[ $AGENT_STATUS -eq 0 && $CHECK_STATUS -eq 0 ]]; then
    echo "PASS $NAME"
    PASS=$((PASS + 1))
  else
    echo "FAIL $NAME (agent=$AGENT_STATUS check=$CHECK_STATUS)"
    echo "--- agent stderr ---"
    tail -40 "$LOG/agent.err" || true
    echo "--- check output ---"
    tail -40 "$LOG/check.out" "$LOG/check.err" || true
    FAIL=$((FAIL + 1))
  fi
  rm -rf "$TMP"
done
TOTAL_END_MS=$(python3 -c 'import time; print(int(time.time()*1000))')
ELAPSED_MS=$((TOTAL_END_MS - TOTAL_START_MS))

python3 - "$REPORT_DIR" "$REPORT_PATH" "$MODE" "$MODEL" "$PASS" "$FAIL" "$SKIPPED" "$ELAPSED_MS" <<'PY'
import datetime, glob, json, os, sys
report_dir, out_path, mode, model, passed, failed, skipped, elapsed_ms = sys.argv[1:]
passed, failed, skipped, elapsed_ms = int(passed), int(failed), int(skipped), int(elapsed_ms)
tasks = []
for path in sorted(glob.glob(os.path.join(report_dir, "*.json"))):
    with open(path, encoding="utf-8") as fh:
        tasks.append(json.load(fh))

def zero():
    return {"input": 0, "output": 0, "cache_read": 0, "cache_write": 0, "cost_usd": 0.0}

totals = {"usage": zero(), "turns": 0, "wall_ms": 0, "events": 0, "tool_calls": {}}
for task in tasks:
    for key in ("input", "output", "cache_read", "cache_write", "cost_usd"):
        totals["usage"][key] += task["usage"].get(key, 0)
    totals["turns"] += int(task.get("turns", 0))
    totals["wall_ms"] += int(task.get("wall_ms", 0))
    totals["events"] += int(task.get("events", 0))
    for tool, count in task.get("tool_calls", {}).items():
        totals["tool_calls"][tool] = totals["tool_calls"].get(tool, 0) + int(count)

report = {
    "suite": "task_eval",
    "version": 2,
    "date": datetime.date.today().isoformat(),
    "mode": mode,
    "model": model,
    "tasks": len(tasks) + int(skipped),
    "passed": passed,
    "failed": failed,
    "skipped": skipped,
    "elapsed_ms": elapsed_ms,
    "elapsed_seconds": round(elapsed_ms / 1000.0, 3),
    "totals": totals,
    "task_results": tasks,
}
parent = os.path.dirname(os.path.abspath(out_path))
if parent:
    os.makedirs(parent, exist_ok=True)
with open(out_path, "w", encoding="utf-8") as fh:
    json.dump(report, fh, indent=2)
    fh.write("\n")
print(
    "task eval v2 ({mode} {model}): {passed} passed, {failed} failed, {skipped} skipped · "
    "turns={turns} input={input} output={output} cost=${cost:.4f} report={report}".format(
        mode=mode,
        model=model,
        passed=passed,
        failed=failed,
        skipped=skipped,
        turns=totals["turns"],
        input=totals["usage"]["input"],
        output=totals["usage"]["output"],
        cost=float(totals["usage"].get("cost_usd") or 0.0),
        report=out_path,
    )
)
PY
[[ $FAIL -eq 0 ]]
