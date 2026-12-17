#!/usr/bin/env python3
"""Validate an eval v2 JSON report and enforce pass-rate/task-count gates."""
import argparse
import json
import sys


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("report")
    parser.add_argument("--min-pass-rate", type=float, default=1.0)
    parser.add_argument("--min-tasks", type=int, default=1)
    parser.add_argument("--max-cost-usd", type=float, default=None)
    args = parser.parse_args()

    with open(args.report, encoding="utf-8") as fh:
        report = json.load(fh)

    errors = []
    for key in ("mode", "model", "tasks", "passed", "failed", "skipped", "totals", "task_results"):
        if key not in report:
            errors.append(f"missing report key: {key}")
    tasks = report.get("tasks", 0)
    passed = report.get("passed", 0)
    failed = report.get("failed", 0)
    if tasks < args.min_tasks:
        errors.append(f"tasks {tasks} < required {args.min_tasks}")
    if failed:
        errors.append(f"{failed} task(s) failed")
    rate = (passed / tasks) if tasks else 0.0
    if rate < args.min_pass_rate:
        errors.append(f"pass rate {rate:.3f} < required {args.min_pass_rate:.3f}")

    results = report.get("task_results", [])
    if len(results) != passed + failed:
        errors.append(
            f"task_results count {len(results)} != passed+failed {passed + failed}"
        )
    for task in results:
        name = task.get("name", "<unknown>")
        for key in ("passed", "turns", "usage", "wall_ms", "tool_calls", "run_finished"):
            if key not in task:
                errors.append(f"{name}: missing metric {key}")
        usage = task.get("usage", {})
        for key in ("input", "output", "cache_read", "cache_write", "cost_usd"):
            if key not in usage:
                errors.append(f"{name}: missing usage.{key}")

    totals = report.get("totals", {})
    usage = totals.get("usage", {})
    cost = float(usage.get("cost_usd") or 0.0)
    if args.max_cost_usd is not None and cost > args.max_cost_usd:
        errors.append(f"cost ${cost:.4f} exceeds cap ${args.max_cost_usd:.4f}")

    if errors:
        for error in errors:
            print(f"eval gate FAIL: {error}", file=sys.stderr)
        return 1
    print(
        f"eval gate OK: {passed}/{tasks} passed · turns={totals.get('turns', 0)} · "
        f"cost=${cost:.4f} · wall={report.get('elapsed_seconds', 0)}s"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
