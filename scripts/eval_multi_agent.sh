#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

MODE=${1:-deepseek}
case "$MODE" in
  openai) MODEL=${2:-gpt-4o-mini} ;;
  deepseek) MODEL=${2:-deepseek-flash} ;;
  openrouter) MODEL=${2:-openai/gpt-4o-mini} ;;
  *) MODEL=${2:-deepseek-flash} ;;
esac
BIN=${BIN:-target/release/tilde}
OUT=${OUT:-}
MAX_TURNS=${MAX_TURNS:-24}
WALL_SECONDS=${WALL_SECONDS:-180}
if [[ ! -x "$BIN" ]]; then
  cargo build --release -p tilde
fi
BIN="$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")"
ROOT="$(pwd)"

case "$MODE" in
  openai|deepseek|openrouter) ;;
  *)
    echo "unknown mode: $MODE (use openai, deepseek or openrouter)" >&2
    exit 2
    ;;
esac
if [[ "$MODE" == "openrouter" && -z "${OPENROUTER_API_KEY:-}" ]]; then
  echo "OPENROUTER_API_KEY is required for openrouter mode" >&2
  exit 2
fi

REPORT_DIR="$(mktemp -d)"
cleanup() {
  rm -rf "$REPORT_DIR"
}
trap cleanup EXIT

PASS=0
FAIL=0
SCENARIO_DIRS=()
for task in eval/multi_agent/*; do
  [[ -d "$task" ]] || continue
  SCENARIO_DIRS+=("$task")
done
if [[ ${#SCENARIO_DIRS[@]} -eq 0 ]]; then
  echo "no scenarios under eval/multi_agent" >&2
  exit 2
fi

for task in "${SCENARIO_DIRS[@]}"; do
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

  STARTED_MS="$(python3 - <<'PY'
import time
print(int(time.time() * 1000))
PY
)"
  set +e
  (cd "$TMP" && "$BIN" --json --provider "$MODE" --model "$MODEL" --yes \
    --max-turns "$MAX_TURNS" --max-wall-seconds "$WALL_SECONDS" -p "$PROMPT" \
    >"$LOG/agent.json" 2>"$LOG/agent.err")
  AGENT_STATUS=$?
  (cd "$TMP" && bash "$ROOT/$task/check.sh" >"$LOG/check.out" 2>"$LOG/check.err")
  CHECK_STATUS=$?
  set -e
  FINISHED_MS="$(python3 - <<'PY'
import time
print(int(time.time() * 1000))
PY
)"
  WALL_MS=$((FINISHED_MS - STARTED_MS))

  python3 - "$LOG/agent.json" "$LOG/metrics.json" "$NAME" "$AGENT_STATUS" "$CHECK_STATUS" "$WALL_MS" "$MODE" "$MODEL" <<'PY'
import json, sys
agent_path, out_path, name, agent_status, check_status, wall_ms, mode, model = sys.argv[1:]
agent_status = int(agent_status)
check_status = int(check_status)
wall_ms = int(wall_ms)

def usage_zero():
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
    "parent_runs": 0,
    "wake_turns": 0,
    "task_calls": 0,
    "worker_calls": 0,
    "task_result_calls": 0,
    "task_result_wait_calls": 0,
    "task_result_snapshot_calls": 0,
    "parent_usage": usage_zero(),
    "child_usage": usage_zero(),
    "run_finished": [],
    "assistant_chars": 0,
    "events": 0,
    "timeline": [],
}
call_names = {}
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
        if isinstance(event, str):
            kind, payload = event, None
        elif isinstance(event, dict) and event:
            kind, payload = next(iter(event.items()))
        else:
            continue
        payload = payload if isinstance(payload, dict) else {}
        if kind == "RunStarted":
            metrics["parent_runs"] += 1
            metrics["timeline"].append("run_start")
        elif kind == "RunFinished":
            reason = str(payload.get("reason", ""))
            metrics["run_finished"].append(reason)
            metrics["timeline"].append("run_end:" + reason)
        elif kind == "MessageDelta":
            metrics["assistant_chars"] += len(str(payload.get("delta", "")))
        elif kind == "Usage":
            add_usage(metrics["parent_usage"], payload)
        elif kind == "SubagentUsage":
            add_usage(metrics["child_usage"], payload)
        elif kind == "ToolStarted":
            name = str(payload.get("name", ""))
            call_id = str(payload.get("call_id", ""))
            call_names[call_id] = name
            if name == "task":
                metrics["task_calls"] += 1
                metrics["timeline"].append("task:" + str(payload.get("preview", ""))[:80])
            elif name == "worker":
                metrics["worker_calls"] += 1
                metrics["timeline"].append("worker:" + str(payload.get("preview", ""))[:80])
            elif name == "task_result":
                metrics["timeline"].append("task_result:" + str(payload.get("preview", ""))[:80])
                metrics["task_result_calls"] += 1
                preview = str(payload.get("preview", ""))
                wait = True
                try:
                    args = json.loads(preview)
                    if isinstance(args, dict) and "wait" in args:
                        wait = bool(args.get("wait"))
                except Exception:
                    if '"wait":false' in preview.replace(" ", ""):
                        wait = False
                if wait:
                    metrics["task_result_wait_calls"] += 1
                else:
                    metrics["task_result_snapshot_calls"] += 1
        elif kind == "ToolFinished":
            usage = payload.get("usage")
            if usage is not None:
                add_usage(metrics["child_usage"], usage)
metrics["wake_turns"] = max(0, metrics["parent_runs"] - 1)
def total_usage(a, b):
    out = usage_zero()
    for key in ("input", "output", "cache_read", "cache_write", "cost_usd"):
        out[key] = a[key] + b[key]
    return out
metrics["total_usage"] = total_usage(metrics["parent_usage"], metrics["child_usage"])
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
  if [[ -f "$LOG/metrics.json" ]]; then
    python3 - "$LOG/metrics.json" <<'PY'
import json, sys
m = json.load(open(sys.argv[1]))
t = m["total_usage"]
print(
    "  runs={} wake={} tasks={} workers={} task_result={} (wait={} snapshot={}) "
    "child_tok={}/{} cost=${:.4f} wall={}ms".format(
        m["parent_runs"],
        m["wake_turns"],
        m["task_calls"],
        m["worker_calls"],
        m["task_result_calls"],
        m["task_result_wait_calls"],
        m["task_result_snapshot_calls"],
        m["child_usage"]["input"],
        m["child_usage"]["output"],
        float(t.get("cost_usd") or 0.0),
        m["wall_ms"],
    )
)
PY
    python3 - "$LOG/metrics.json" "$REPORT_DIR/$(basename "$task").json" <<'PY'
import json, shutil, sys
shutil.copyfile(sys.argv[1], sys.argv[2])
PY
  fi
  if [[ "${KEEP:-0}" == "1" ]]; then
    echo "KEEP $NAME workspace: $TMP"
  else
    rm -rf "$TMP"
  fi
done

python3 - "$REPORT_DIR" "$OUT" "$MODE" "$MODEL" "$PASS" "$FAIL" <<'PY'
import datetime, glob, json, os, sys
report_dir, out_path, mode, model, passed, failed = sys.argv[1:]
scenarios = []
for path in sorted(glob.glob(os.path.join(report_dir, "*.json"))):
    with open(path, encoding="utf-8") as fh:
        scenarios.append(json.load(fh))

def zero():
    return {"input": 0, "output": 0, "cache_read": 0, "cache_write": 0, "cost_usd": 0.0}
totals = {
    "passed": int(passed),
    "failed": int(failed),
    "wall_ms": 0,
    "parent_runs": 0,
    "wake_turns": 0,
    "task_calls": 0,
    "worker_calls": 0,
    "task_result_calls": 0,
    "task_result_wait_calls": 0,
    "task_result_snapshot_calls": 0,
    "parent_usage": zero(),
    "child_usage": zero(),
    "total_usage": zero(),
}
for scenario in scenarios:
    for key in (
        "wall_ms",
        "parent_runs",
        "wake_turns",
        "task_calls",
        "worker_calls",
        "task_result_calls",
        "task_result_wait_calls",
        "task_result_snapshot_calls",
    ):
        totals[key] += int(scenario.get(key, 0))
    for bucket in ("parent_usage", "child_usage", "total_usage"):
        for key in ("input", "output", "cache_read", "cache_write", "cost_usd"):
            totals[bucket][key] += scenario[bucket][key]

report = {
    "suite": "multi_agent",
    "date": datetime.date.today().isoformat(),
    "mode": mode,
    "model": model,
    "scenarios": scenarios,
    "totals": totals,
}
if out_path:
    parent = os.path.dirname(os.path.abspath(out_path))
    os.makedirs(parent, exist_ok=True)
    with open(out_path, "w", encoding="utf-8") as fh:
        json.dump(report, fh, indent=2)
        fh.write("\n")
print(
    "multi-agent eval ({} {}): {} passed, {} failed · child_tok={}/{} cost=${:.4f} wake={}".format(
        mode,
        model,
        totals["passed"],
        totals["failed"],
        totals["child_usage"]["input"],
        totals["child_usage"]["output"],
        float(totals["total_usage"].get("cost_usd") or 0.0),
        totals["wake_turns"],
    )
)
PY
[[ $FAIL -eq 0 ]]
