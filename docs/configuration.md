# Configuration

## Files and precedence

- User config: `$XDG_CONFIG_HOME/tcode/config.toml` (fallback `~/.config/tcode/config.toml`).
- Project config: `<cwd>/.tcode/config.toml` (narrowing only).
- User prompt files: `$XDG_CONFIG_HOME/tcode/SYSTEM.md` and `APPEND_SYSTEM.md`.
- Project prompt files: `<cwd>/.tcode/SYSTEM.md` and `APPEND_SYSTEM.md`.
- Credential store: OS keyring (`auto`), or `$XDG_CONFIG_HOME/tcode/auth.json` (0600, version 2 with labeled accounts; v1 files migrate on read).
- Model catalog cache: `$XDG_CACHE_HOME/tcode/models.json`.
- User MCP config: `$XDG_CONFIG_HOME/tcode/mcp.json` (project MCP servers live in `.mcp.json`).
- MCP trust pins: `$XDG_CONFIG_HOME/tcode/mcp-trust.json`.
- MCP OAuth tokens: `$XDG_CONFIG_HOME/tcode/oauth.json` (0600).
- Logs: `$XDG_STATE_HOME/tcode/tcode.log` or `~/.local/state/tcode/tcode.log` (only when `--verbose`/`--log-level` is set).

Precedence: explicit CLI flags > environment variables > project config >
user config > defaults. `api_key_helper` sits between the provider's
environment variable and stored credentials; a failing helper is reported and
never logs its output.

Prompt base precedence: `--system` > `<cwd>/.tcode/SYSTEM.md` >
`$XDG_CONFIG_HOME/tcode/SYSTEM.md` > built-in base prompt.
`APPEND_SYSTEM.md` is selected independently from the same project/user
locations and rendered after tool guidelines; matching project and user files
are not combined, and blank or missing files fall through. Tool guidelines,
environment, AGENTS.md/CLAUDE.md context, skills, model identity and mode
guidance are still appended after these files.

Project config may only narrow behavior: `model`, `variant`, `thinking` and
`catalog.offline = true`. Provider, `auth_store`, `api_key_helper`, `mode`,
`show_reasoning`, `notify`, `max_goal_token_budget`, `edit_diff_style`, `lsp`,
`compaction` and catalog URL overrides are ignored with a warning.
Project `[hooks]` require `trust_project_hooks = true` in the user config or
`--trust-project-hooks`.

## Example

```toml
provider = "deepseek"        # mock | openai | deepseek | openrouter | opengateway | flyrouter | opencode | fireworks | anthropic | gemini | openai-responses
model = "deepseek-flash"
variant = "high"             # off | low | high | max (model dependent)
thinking = true              # false disables model thinking for every model
mode = "auto"                # manual | auto | yolo | plan (TUI, saved by /mode)
show_reasoning = true        # show dim reasoning blocks in the TUI
interrupt_on_steer = false   # cut an in-flight model stream when a steer arrives
notify = true                # terminal notification when a response finishes
max_goal_token_budget = 200000  # optional cap for /goal budget
edit_diff_style = "gutter_inline"  # gutter_inline | inline | side_by_side | gutter | dual | classic
theme = "auto"               # auto | dark | light | contrast (TUI palette)
auth_store = "auto"          # auto | file | keyring | ephemeral
api_key_helper = "op read op://dev/deepseek-key"
trust_project_hooks = false

[catalog]
url = "https://models.dev/experimental/v2.0"
ttl_secs = 21600
offline = false

[compaction]
model = "deepseek-flash"   # optional separate summarizer model on the active provider
threshold = 0.8           # automatic compaction threshold fraction (0.01..=1.0)

[compaction.model_thresholds]
"deepseek-*" = 0.7        # exact model id, provider/model, or glob pattern
"large-model-id" = 0.6

[hooks]
session_start = ["echo session started >> .tcode/hooks.log"]
user_prompt_submit = [".tcode/hooks/check-prompt.sh"]
pre_tool_use = [".tcode/hooks/guard-tools.sh"]
post_tool_use = ["echo $TCODE_HOOK_EVENT >> .tcode/hooks.log"]
pre_compact = [".tcode/hooks/before-compact.sh"]
post_compact = [".tcode/hooks/after-compact.sh"]
run_end = [".tcode/hooks/notify.sh"]

[lsp.rust]
command = "rust-analyzer"
args = []
extensions = ["rs"]

[lsp.python]
command = "pyright-langserver"
args = ["--stdio"]
extensions = ["py", "pyi"]
language_id = "python"
```

Interactive clients write `model`, `variant`, `thinking`, `mode`,
`show_reasoning`, `notify` and `edit_diff_style` to the user config as they
change. `/settings` opens the TUI settings picker; edit diff styles can also be
selected there with a live preview. `default` is the default.

`[compaction]` is user-config only. `model` routes compaction summaries through
a different model id on the active provider (the session model is used when
unset). `threshold` overrides the global automatic compaction threshold, and
`model_thresholds` overrides it per exact model id, `provider/model`, or glob
pattern (`deepseek-*`); the most specific matching override wins.

Environment overrides:

- `TCODE_AUTH_STORE` — credential backend.
- `TCODE_API_KEY_HELPER` — shell command printing an API key.
- `TCODE_MODEL_CATALOG_URL`, `TCODE_MODEL_CATALOG_TTL_SECS`, `TCODE_MODEL_CATALOG_CACHE`, `TCODE_OFFLINE`.
- `TCODE_SESSION_DIR` — override the sessions root (`$XDG_DATA_HOME/tcode/sessions`).
- `TCODE_SEARCH_PROVIDER`, `TCODE_SEARCH_PROVIDERS`, `TCODE_SEARCH_KEYLESS`, `TCODE_SEARCH_TIMEOUT_SECS`, `TCODE_SEARCH_BASE_URL`, `TCODE_SEARCH_API_KEY_ENV`, `TCODE_SEARCH_API_KEY`, `TCODE_WEB_FETCH_BACKEND`, `TCODE_WEB_FETCH_TIMEOUT_SECS` — web tool configuration.
- `TCODE_HOME` — install prefix used by `scripts/install_tcode.sh`.
- `TCODE_HOOKS_DISABLED=1` — disable all hooks.
- `TCODE_NOTIFY=off|0|false` — disable completion notifications (`on|1|true` enables; the environment wins over config).
- `TCODE_MCP_TRUST_FILE` — override MCP trust pin file.
- `TCODE_LOG_LEVEL`, `TCODE_LOG_FILE`, `TCODE_LOG_STDERR=1`.

## Terminal notifications

When a TUI run completes (`notify = true`, the default), tcode writes a
terminal notification: OSC 9 for Ghostty, iTerm2, WezTerm and Warp, OSC 99 for
Kitty, and BEL otherwise. Inside tmux the sequence is wrapped in a tmux
passthrough envelope and followed by BEL so the window bell flag is set
(`window-status-bell-style`) and, with `allow-passthrough on`, the toast reaches
the outer terminal. The outer terminal is detected from `TERM`/`TERM_PROGRAM`
or, when that is `tmux`, by querying the attached client's `client_termtype`
and `client_termname` with `tmux display-message -p`. Zellij
receives the sequence plus BEL. Aborted, budget, max-turn and error runs do not
notify. Toggle at runtime with `/notify on|off`; `notify = false` or
`TCODE_NOTIFY=off` disables it. Non-TTY output is never written.

## Hooks protocol

Each configured command runs through `sh -c` (or `cmd /C` on Windows) with a
10-second timeout. It receives a JSON object on stdin:

```json
{"event": "pre_tool_use", "cwd": "/repo", "payload": {"tool": "bash", "args": {"command": "cargo test"}, "summary": "..."}}
```

Output is optional. Print a JSON object (or plain text as a notice):

```json
{"decision": "deny", "reason": "network commands need approval"}
```

A JSON `"decision": "deny"`/`"block"` or exit status 2 blocks the action.
Other non-zero exits produce a warning notice and continue. Supported events:
`session_start`, `user_prompt_submit`, `pre_tool_use`, `post_tool_use`,
`pre_compact`, `post_compact`, `run_end`.

`pre_compact` runs before summarization with `reason`, `trigger`
(`manual`/`auto`), `model`, `tokens_before`, `messages`, `kept` and
`session_path`; denying cancels compaction and leaves history unchanged.
`post_compact` runs after a successful checkpoint with the same fields plus
`tokens_after` and `fallback`, and only reports notices.

## LSP diagnostics

Language servers are opt-in under `[lsp.<name>]` in user config. `write` and
`edit` append a bounded diagnostics section when a matching server is
configured; `diagnostics` (registered when at least one server is configured)
can request diagnostics for any file. Each request is one-shot: spawn,
`initialize`, `textDocument/didOpen`, wait up to 2.5s for
`textDocument/publishDiagnostics`, then shutdown. `TCODE_LSP_TIMEOUT_MS`
overrides the diagnostic wait.

## Logging

`--verbose` enables debug JSONL logging. `--log-level off|error|warn|info|debug`
and `--log-file FILE` control it. Records contain timestamp, pid, level,
component, message and structured fields. Secrets and API keys are never logged.
`/doctor` reports the active log level and path.
