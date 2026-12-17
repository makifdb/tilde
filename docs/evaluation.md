# Evaluation and CI

## Task eval v2

`scripts/eval_tasks.sh` runs the 50 tasks under `eval/tasks/` and produces a
JSON v2 report containing per-task metrics:

- `passed`, `agent_status`, `check_status`, `wall_ms`
- `turns`, `run_finished`, `events`, `assistant_chars`
- `usage` (`input`, `output`, `cache_read`, `cache_write`, `cost_usd`)
- `tool_calls` counts per tool, `prefix_changes`

Modes:

```sh
./scripts/eval_tasks.sh deterministic                 # recorded replay, no keys
./scripts/eval_tasks.sh deepseek deepseek-flash       # real DeepSeek model
./scripts/eval_tasks.sh openai gpt-4o-mini
./scripts/eval_tasks.sh openrouter openai/gpt-4o-mini
```

Environment controls: `EVAL_JSON=path` (report destination), `BIN=path`,
`SANDBOX=1`, `MAX_COST_USD=5.0` (passed as `--max-cost-usd`).

Gate a report:

```sh
python3 scripts/eval_report_gate.py "$EVAL_JSON" --min-tasks 50 --min-pass-rate 1.0 --max-cost-usd 5.0
```

The gate verifies pass rate, task count, per-task metric presence and the cost
cap.

## Multi-agent eval

`scripts/eval_multi_agent.sh <mode> <model>` runs the scenarios under
`eval/multi_agent/` (parallel explorers, parallel workers, partial resume) and
writes a report with parent/child usage, wake turns, task/worker/task_result
calls, timeline and totals. Modes: `openai`, `deepseek`, `openrouter`.

```sh
OUT=bench/multi-agent.json ./scripts/eval_multi_agent.sh deepseek deepseek-flash
```

## CI gates

`.github/workflows/ci.yml`:

- **ubuntu**: `cargo fmt --check`, strict `clippy -D warnings`, workspace tests,
  release build, binary size gate (20 MiB), deterministic task eval with JSON
  metrics gate, PTY smoke tests and PTY latency.
- **macos**: format, strict clippy, workspace tests, release build, size gate
  and PTY smokes.
- **windows**: format, strict clippy, `cargo check --workspace --all-targets`,
  release build and a Windows sandbox smoke.

## Nightly

`.github/workflows/nightly.yml` runs real-model evals when repository secrets
are configured:

- DeepSeek: 50-task eval (`DEEPSEEK_API_KEY`) plus multi-agent eval, gated by
  `eval_report_gate.py` with a $5 cost cap.
- OpenRouter: 50-task eval (`OPENROUTER_API_KEY`) with optional model override,
  same gates.

Reports are uploaded as workflow artifacts under `bench/nightly/`.

## Benchmarks

Existing artifacts live in `bench/`: deterministic phases, 1M-token session
benchmark (`scripts/large_session_bench.sh`) and multi-agent runs. Binary size
can be checked locally with:

```sh
./scripts/check_binary_size.sh target/release/tcode
```
