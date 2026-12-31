# Architecture

`tilde` is a Cargo workspace with seven crates. Dependencies flow in one
direction; there are no cycles.

```
                 tilde-cli (binary)
                 |  tilde-tui  |
                 |   |  tilde-host
                 |   |   |
        tilde-tools  |   |
          |    \     |   |
          |     tilde-providers
          |         |   |
    tilde-media  tilde-core
```

## Crates

| Crate | Role |
|---|---|
| `tilde-core` | Domain types, agent loop, session/message model, tool trait and approval interface, prompt assembly, config, rules, hooks, goal state, model catalog cache and snapshot types, provider trait. |
| `tilde-media` | Attachment sniffing, validation and normalization (images, PDF) and clipboard access. Depends on `tilde-core` for attachment/message types. |
| `tilde-providers` | Provider implementations (Anthropic, OpenAI, Gemini, OpenRouter, mock/recorded), SSE streaming, retries, transport and the online model catalog refresh. |
| `tilde-tools` | Tool implementations (bash and bash review, read/write/edit, grep/glob, web, MCP, jobs, task/subagent, todo, plan, skills, goal, tool search) plus sandboxing. |
| `tilde-host` | Orchestration between the UI and the agent: the run loop, prompt queue and steering, loop/goal continuation, session lifecycle (`new`, `undo`, `leaf`, `fork`, `retry`, `resume`), btw side-questions and background subagent delivery. Depends only on `tilde-core`; `tilde-providers` and `tilde-tools` are dev-dependencies used by tests. |
| `tilde-tui` | Ratatui terminal UI: rendering primitives (`markdown`, `wrap`, `diff`, `highlight`, `transcript_view`), app state and input handling, modals (approval, auth, shell, btw, plan/tasks/usage, palette) and the `run_tui` entry point. |
| `tilde-cli` | The `tilde` binary: argument parsing, print/headless mode, `auth` subcommand and wiring of host + TUI. |

## Module layout

### `tilde-core`

`agent.rs` holds the agent loop. Its submodules are `agent/goal.rs` (goal
lifecycle), `agent/compaction.rs` (token estimates and summarization),
`agent/tool_calls.rs` (batch execution and approval) and `agent/summary.rs`
(transcript helpers).

`session.rs` holds `Session` itself. Under `session/`: `records` (JSONL types),
`index` (log scan, `.idx` sidecar, tail repair), `branch` (active-path
resolution), `catalog` (session listing cache), `cleanup`, `blobs` and `paths`.

Unit tests of both live in their `tests.rs`. Supporting modules:
`approval`, `auth`, `catalog`, `config`, `context`, `diagnostics`, `event`,
`extensions`, `goal`, `history`, `hooks`, `logging`, `message`, `models`,
`output`, `prompt`, `provider`, `review`, `rules`, `session`, `shell`,
`storage`, `tool`, `util`, `workspace`.

### `tilde-host`

`lib.rs` keeps the public surface (`SessionSwitchHook`, `LoopCondition`,
`LoopSpec`, `AgentHandle`, `LocalHost`) and re-exports the modules:

- `handle.rs` – `AgentCommand`, `AgentHandle`, `LocalHost` and command plumbing.
- `run.rs` – `run_loop`, `run_prompt`, goal/loop continuation and steering.
- `btw.rs` – side-question (`/btw`) runtime and handlers.
- `session.rs` – session lifecycle handlers (`new`, `undo`, `leaf`, `fork`,
  `retry`, `resume`, `rename`, `export`).

### `tilde-providers`

One module per wire or service. `gateway.rs` holds what the multi-protocol
gateways (`opengateway`, `flyrouter`, `opencode`) share. `fireworks.rs` holds
the Fireworks/Nexus Chat Completions provider and its authenticated serverless
catalog parser.

### `tilde-tools`

`subagent.rs` is the model-facing `task` tool (launches a subagent);
`subagents.rs` is the shared `SubagentManager` registry (progress, steering,
results, background delivery) used by the TUI `/tasks` panel and `task_result`.

- `subagent/`: `run` (one child run and its report), `resume`, `worktree`.
- `subagents/`: `persist` (on-disk task records), `activity` (timeline),
  `result_tool` (`task_result`).

### `tilde-tui`

`lib.rs` contains the shared state types, public config (`TuiConfig`,
`TuiAuthConfig`), `SessionGrants`/`BlockedActions` re-exports, `run_tui` and
module declarations. Behaviour is split by concern:

- `commands.rs`, `keymap.rs` – command specifications, help text, `/loop`
  parsing, global key actions and key mapping.
- `terminal.rs` – terminal backend tracking, raw-mode guard and restore hooks.
- `approval.rs`, `auth.rs` – approval flow and provider auth picker.
- `shell.rs`, `btw.rs`, `modals.rs`, `palette.rs` – the modals by domain.
- `actions.rs`, `input.rs`, `composer.rs` – command execution, terminal/mouse
  input, composer editing, paste handling and input history.
- `session.rs`, `transcript.rs`, `tool_view.rs`, `render.rs`, `git.rs` – agent
  event and session handling, transcript cells, tool cards, frame rendering
  and git status/diff helpers.

`impl App` blocks may live in several modules; methods shared across modules are
`pub(crate)`. Tests live in `tests.rs` (shared helpers) with per-domain modules
under `tests/`.

### `tilde-cli`

`main.rs` keeps `main()` and module wiring. The implementation lives in
`args.rs` (clap definitions), `approvers.rs` (restricted and auto-review
approvers), `provider_setup.rs`, `subcommands.rs` (`mcp` and `sessions`),
`setup.rs`, `print_mode.rs`, `run.rs`, `auth_cmd.rs` (auth subcommand) and
`tests.rs`.

## Boundaries

- `tilde-core` is the only crate every other crate may depend on.
- `tilde-providers`, `tilde-tools` and `tilde-host` never depend on each other
  in normal builds; `tilde-host` uses providers/tools only in its tests.
- `tilde-cli` is the only binary and the only crate that wires all layers
  together; `tilde-tui` is the only consumer of `tilde-host`.
- Tool `prompt_guidelines` are inline `&'static [&'static str]` arrays on each
  tool implementation; markdown prompts live under
  `crates/tilde-core/prompts/`.
