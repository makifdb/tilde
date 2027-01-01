# Evaluation and CI

## Task eval v2

`scripts/eval_tasks.sh` runs the 50 tasks under `eval/tasks/` and produces a
JSON v2 report containing per-task metrics (the task check scripts need
Python 3.11 or newer for `tomllib`):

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
./scripts/eval_tasks.sh opencode                      # key from `tilde auth login`
```

Environment controls: `EVAL_JSON=path` (report destination), `BIN=path`,
`SANDBOX=1`, `MAX_COST_USD=5.0` (passed as `--max-cost-usd`), `TASKS=dir`,
`MAX_TURNS=16`.

Gate a report:

```sh
python3 scripts/eval_report_gate.py "$EVAL_JSON" --min-tasks 50 --min-pass-rate 1.0 --max-cost-usd 5.0
```

The gate verifies pass rate, task count, per-task metric presence and the cost
cap.

### Hard tasks

The 50 tasks are small enough that current models pass nearly all of them. `eval/hard/` has
8 tasks in the same format that need more care: sibling bugs, concurrency, crash safety, a
written spec, compatibility with old data, and leaving unrelated code alone.

```sh
TASKS=eval/hard ./scripts/eval_tasks.sh deterministic
TASKS=eval/hard MAX_TURNS=60 ./scripts/eval_tasks.sh deepseek deepseek-flash
```

`check.sh` copies the tests in `hidden/` into the workspace after the agent has finished.
`replay.jsonl` holds a reference solution, so the deterministic run proves that each task can
be solved. A new task must also fail its check on the untouched `seed/`.

## Multi-agent eval

`scripts/eval_multi_agent.sh <mode> <model>` runs the scenarios under
`eval/multi_agent/` (parallel explorers, parallel workers, partial resume) and
writes a report with parent/child usage, wake turns, task/worker/task_result
calls, timeline and totals. Modes: `openai`, `deepseek`, `openrouter`.

```sh
OUT=bench/multi-agent.json ./scripts/eval_multi_agent.sh deepseek deepseek-flash
```

## CI gates

`.github/workflows/ci.yml` runs on release tags (`v*`) and on manual
`workflow_dispatch`, not on every push or pull request. Run the same gates
locally before tagging (see `CONTRIBUTING.md`):

- **ubuntu**: `cargo fmt --check`, strict `clippy -D warnings`, workspace tests,
  release build, binary size gate (25 MiB), deterministic task eval with JSON
  metrics gate, PTY smoke tests and PTY latency.
- **macos**: format, strict clippy, workspace tests, release build, size gate
  and PTY smokes.
- **windows**: format, strict clippy, `cargo check --workspace --all-targets`,
  workspace tests, release build and a Windows sandbox smoke.
- **bench**: builds the Linux bench image, records tilde/tilde-file numbers
  with `bench/run_in_container.sh` and uploads the report as an artifact.

## Real-model evals (manual)

`.github/workflows/eval.yml` runs real-model evals on manual
`workflow_dispatch` only, when repository secrets are configured:

- DeepSeek: 50-task eval (`DEEPSEEK_API_KEY`) plus multi-agent eval, gated by
  `eval_report_gate.py` with a $5 cost cap.
- OpenRouter: 50-task eval (`OPENROUTER_API_KEY`) with optional model override,
  same gates.

Reports are uploaded as workflow artifacts under `bench/eval/`.

## Benchmarks

`bench/` keeps the 2026-12-14 task-eval, multi-agent and phase 3a reports.
`scripts/large_session_bench.sh` runs the 1M-token session benchmark. Binary
size can be checked locally with:

```sh
./scripts/check_binary_size.sh target/release/tilde
```

### Agent comparison bench

`bench/compare_agents.py` compares tilde against other coding-agent TUIs on
local, model-independent metrics: `--version`, TUI first frame, first keystroke
echo, idle RSS, idle CPU, print-mode turn, in-TUI turn, install size, and
optional multi-turn memory growth. Real model latency is excluded: every agent
talks to `bench/mock_llm.py`, a local SSE server that speaks OpenAI chat,
Anthropic messages and OpenAI responses on one port with a fixed delay.

```sh
bench/setup_agents.sh                     # install agents into ~/.cache/agent-bench
python3 bench/compare_agents.py --runs 5 --rss-runs 2 --cpu-window 5 \
  --multi-turn 5 --out bench/agent-comparison.json

# tool-call turn instead of plain text
BENCH_TOOL_CALL=1 python3 bench/compare_agents.py --only tilde,typ0

# regression gate against a previous report (fails above the threshold)
python3 bench/compare_agents.py --baseline bench/agent-comparison.json \
  --max-regression 25 --only tilde
```

Every agent runs with an isolated HOME/config under a temp dir; a HOME guard
snapshots the real user dirs and fails the run if anything leaked. Agents are
never installed on PATH (`bench/setup_agents.sh --clean` removes the cache).

On macOS the numbers include the platform's keychain cost: `auth_store = auto`
spawns `security` probes at startup. `--offline` and deterministic sessions
(mock/replay) skip the catalog credential probes, `--auth-store file` skips the
keyring entirely, the catalog check reads only the five catalog providers and
skips any covered by the environment or `api_key_helper`, and the remaining
per-provider probes run in parallel. Linux numbers come from the container and
are not comparable with the macOS table:

```sh
bench/run_in_container.sh                       # build + full run
bench/run_in_container.sh --runs 10 --only typ0,fx
OUT=bench/linux-comparison-2027-01-01.json bench/run_in_container.sh
```

Reports store raw samples plus `median`/`p95`/`min`/`max`, the host
(`os`/`kernel`/`arch`/`tmux`/`tmux_floor_ms`), agent versions and the tmux
harness floor; differences below the floor are noise. CI runs a tilde-only
job (`bench` in `.github/workflows/ci.yml`) that records the numbers and
uploads the report as an artifact; gating happens locally with
`--baseline`/`--max-regression` because shared runners are too noisy.

## Running real-model evals

Real-model task eval (requires an explicit API key; this spends API credits):

```sh
OPENAI_API_KEY=...     ./scripts/eval_tasks.sh openai gpt-4o-mini
DEEPSEEK_API_KEY=...   ./scripts/eval_tasks.sh deepseek deepseek-flash
OPENROUTER_API_KEY=... ./scripts/eval_tasks.sh openrouter openai/gpt-4o-mini
```

`eval_tasks.sh` emits an eval v2 JSON report with per-task turn count, wall
time, tool-call counts, token usage and cost
(`EVAL_JSON=path`, gate with `python3 scripts/eval_report_gate.py`). Nightly
GitHub Actions runs DeepSeek/OpenRouter real-model evals, and CI enforces the
binary-size budget (`scripts/check_binary_size.sh`, 25 MiB).

Multi-agent workflow eval (real model, `--json` event metrics, no API key stored):

```sh
DEEPSEEK_API_KEY=... ./scripts/eval_multi_agent.sh deepseek deepseek-flash
OUT=bench/multi-agent-2026-12-14.json \
  DEEPSEEK_API_KEY=... ./scripts/eval_multi_agent.sh deepseek deepseek-flash
```

`eval/multi_agent/` covers parallel background explorer fan-out, scoped parallel
write workers, and partial worker resume. The harness records parent runs/wake
turns, `task`/`worker`/`task_result` calls, parent and child token usage, wall
time, and a compact event timeline per scenario. On 2026-12-14 with
`deepseek-flash`, all 3 scenarios passed with zero `task_result` calls (8 parent
runs, 5 wake turns, 36,810/1,705 child input/output tokens, 17.1s total
scenario wall time); the 50-task `eval/tasks` suite passed 50/50 in 209s. See
`bench/multi-agent-2026-12-14.json` and `bench/deepseek-eval-2026-12-14.json`.

Never commit API keys; export them in the shell for one run.

For a no-credit provider check, `./scripts/openai_smoke.sh` starts a local
OpenAI-compatible SSE server and exercises auth, model selection, streaming and
usage parsing end to end.

Each task lives under `eval/tasks/<name>/` with `task.md`, a `seed/` workspace,
`check.sh`, and a deterministic `replay.jsonl`. CI runs the deterministic
50-task eval on release tags alongside fmt, clippy, tests and
PTY smokes. The suite now has **50 tasks**
across Rust, Python, JavaScript, shell, Makefile, JSON, TOML, and YAML:
`fix-add`, `fix-multiply`, `fix-import`, `fix-rust-type`, `fix-rust-loop`,
`fix-rust-option`, `fix-rust-match`, `fix-rust-iterator`, `fix-rust-struct`,
`fix-rust-filter`, `fix-json`, `fix-json-nested`, `fix-json-array`,
`fix-json-bool`, `fix-shell`, `fix-shell-quote`, `fix-shell-exit`,
`fix-shell-loop`, `fix-shell-args`, `fix-python`, `fix-python-list`,
`fix-python-class`, `fix-python-import`, `fix-python-regex`, `fix-python-dict`,
`fix-python-slice`, `fix-python-args`, `fix-js`, `fix-js-array`,
`fix-js-export`, `fix-js-async`, `fix-js-map`, `fix-js-sort`, `fix-js-json`,
`fix-js-template`, `fix-make`, `fix-make-variable`, `fix-toml`,
`fix-toml-nested`, `fix-toml-array`, `fix-yaml`, `add-test`, `rename-symbol`,
`update-version`, `multi-file`, `find-port`, `find-todo`, `find-config`,
`create-gitignore`, and `write-greeting`.
