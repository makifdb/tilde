# Changelog

All notable changes to `tcode` are documented here. The project follows
semantic versioning once releases begin.

## Unreleased

### Added

- **Configuration and credentials**: layered `config.toml` (user + narrowing project config), `keyring`/`auto`/`file`/`ephemeral` credential backends, labeled multi-account auth, `api_key_helper`, and MCP OAuth token storage under XDG paths.
- **Online model catalog**: models.dev v2 provider shards (DeepSeek, OpenAI, Anthropic, Google) and OpenRouter `/models` with ETag/304 revalidation, SHA-256 shard verification, TTL disk cache, local overrides, offline fallback, and bundled snapshot. `/models refresh`, `/doctor`, `/usage`, and `--list-models` report source and freshness.
- **Providers**: Anthropic Messages API (`anthropic`), Google Gemini `streamGenerateContent` (`gemini`), and OpenAI Responses API (`openai-responses`) alongside OpenAI-compatible providers.
- **Prompting and context**: built-in base system prompt with `--system` override, project/user `SYSTEM.md` and `APPEND_SYSTEM.md` files, active-tool prompt guidelines, model/provider identity section, XML project instruction and skill index blocks, and named prompt sections with prefix-preserving mid-session updates.
- **Anthropic prompt caching**: ephemeral `cache_control` breakpoints on the system prompt, last tool definition, and last user/tool-result block, reported through `/cache` and `/usage`.
- **Compaction checkpoints**: structured summaries that update the previous checkpoint iteratively and track cumulative `<read-files>` / `<modified-files>` lists.
- **Turn-based workspace checkpoints**: every user turn captures a content-addressed workspace checkpoint (gitignore-respecting, excluding `.git`/`.hg`/`.svn`) alongside `write`/`edit` pre-images. `/undo` and `/retry` now revert bash side effects too: modified files are restored, deleted files and symlinks recreated, new files and empty directories removed, and ignored files still fall back to write/edit pre-images. Snapshots and content objects are owner-only, survive restart and fork copies, and fall back to write/edit-only when the workspace exceeds the checkpoint limits (8,000 entries, 128 MiB total, 16 MiB per file).
- **Hooks**: `[hooks]` lifecycle commands for `session_start`, `user_prompt_submit`, `pre_tool_use`, `post_tool_use`, and `run_end` with JSON stdin, exit-code-2 / JSON deny decisions, timeouts, and project-hook trust gating.
- **Skills and customization**: `SKILL.md` discovery and `skill` tool, custom slash commands (`commands/*.md` with `$ARGUMENTS`), and custom subagent profiles (`agents/*.md`) with per-profile tool allowlists and model defaults.
- **Runtime plan mode**: `ApprovalMode::Plan`, `plan` tool writing `.tcode/plans/plan.md`, approval via `/plan approve`, discard/off controls, and headless `--plan` support.
- **Yolo mode**: `yolo` is a cycle mode that allows every tool call without prompting while deny rules and catastrophic commands still block; `--yes` starts in it.
- **Sandbox and trust**: bash sandbox network denied by default (`--sandbox-network` to opt in), MCP config hash pinning (`mcp trust` / `--trust-mcp`), MCP stdio servers launched under the sandbox when enabled, and a Windows Job Object sandbox helper.
- **LSP diagnostics**: opt-in `[lsp.<name>]` servers, lightweight one-shot LSP client, post-edit diagnostics on `write`/`edit`, and a `diagnostics` tool.
- **TUI usability**: transcript search (`/search`, Ctrl+F), hunk-based `/diff` review with accept/revert, prompt-cache diagnostics (`/cache`), structured logging (`--verbose`, `/doctor`), runtime provider/model catalog support, a status-bar `folder:branch` chip (`*` marks uncommitted changes) refreshed by a background git poller, and an interactive `!` shell modal with live streamed output, scrollback, history, persistent `cd`, mouse selection and builtins (`clear`, `exit`). Interactive prompts run on a PTY sized to the modal (`brew`/`sudo`/`read` confirmations accept keys; `Esc` cancels; `Ctrl+C` reaches the child), while `Ctrl+S` explicitly shares a bounded, sanitized result with the model for its next prompt (local-only by default). Full-screen terminal apps are not yet supported.
- **Worker upgrades**: worker subagents can run safe build/test/lint commands in bash; parser output minimization for `bash` (cargo, git status, pytest, go test, JS test runners) with raw-output blob spill.
- **Evaluation and release**: eval v2 per-task JSON metrics (turns, usage, cost, tools), OpenRouter eval mode, eval report gate, nightly real-model workflow, binary-size gate, cross-platform CI (Linux/macOS/Windows), release workflow with checksums, `scripts/install.sh`, documentation, and dual MIT/Apache-2.0 license files.

### Changed

- **Rename**: binary, crates, environment variables (`TCODE_*`), XDG config/data/cache/state paths and the project state directory (`.tcode/`) now consistently use the `tcode` name; legacy `t-agent` paths are no longer read.
- **Session recovery**: a torn, unterminated or non-UTF-8 session tail is saved to a `.jsonl.bak` backup and truncated at the last intact record instead of silently hiding later records; opening the session surfaces a recovery notice.
- **Auto-mode fast path**: `sed`, `xargs`, git pager options (`-O`, `--open-files-in-pager`) and `cd` outside the workspace are no longer auto-approved; sensitive paths are matched after normalizing `.`/`..`, `~` and duplicate slashes, and legacy `cat ...` grants are not auto-allowed.
- **Tool ordering**: consecutive parallel-safe tool calls in one assistant turn still run concurrently but no longer run ahead of earlier writes or exec calls.
- **Provider streaming**: `"error": null` no longer aborts OpenAI, Gemini or Responses streams; Responses tool deltas for unseen `item_id`s receive distinct indexes instead of merging into index 0.
- **Credential and session privacy**: model-invoked `bash` commands, background jobs and stdio MCP servers no longer inherit built-in provider/search API key environment variables (explicit MCP `env` entries still apply); session directories, logs, sidecars, catalogs and forked blobs are created and tightened owner-only (0700/0600).
- **Resume picker**: `/resume` no longer renders a preview pane under the session list; rows keep title, message count and age metadata and use the freed rows for more sessions.
- **Model picker**: `/models` opens with the cursor on `All models`, followed by `Authenticated` and `Not configured` provider groups; `All models` lists only authenticated providers' models and labels each row with `provider/model` (duplicate ids across providers stay distinct). Type to filter providers or models (multi-term match over provider, id, name and details), with Esc clearing the filter before backing out. Selecting a provider from `Not configured` opens the API key prompt inline (`Enter to connect`), returns to that provider's model list after saving (refreshing the OpenRouter catalog when needed), and returns to the scope picker on Esc cancel. Selecting a model from another authenticated provider switches the session provider in place. OpenRouter catalog models are fetched when OpenRouter is active or configured.
- `ApprovalPolicy` includes `Plan` and `AllowAll`; `ApprovalMode` cycles `manual → auto → yolo → plan → manual` (`--yes` starts in yolo mode, and `plan` is the read-only mode; the separate `readonly` mode and `--read-only` flag are removed).
- `AgentConfig` carries hooks; `ToolContext` carries LSP server configuration.
- `AuthStoreMode::default()` is `File` in library code; the CLI uses `auto` by default.
- Provider slots resolve the active provider name after runtime swaps, so the prompt model section, cost lookup, and subagent context-window selection follow the switched provider.
- **Catalog refresh notices**: automatic catalog refreshes (startup, key save) no longer print a success line, so an empty transcript stays clean; `/models refresh` output and refresh failures still show, and a clean refresh now warns when the selected model is no longer in the catalog and drops the reasoning variant set for it. The model picker, `/models`, `/doctor`, and `/usage` all describe the snapshot the TUI itself refreshed instead of the bundled one.
- **TUI rendering**: edit/write cards render parsed diffs with right-aligned line numbers, `+`/`-` gutter signs, subtle add/remove backgrounds, wrapped long lines, `⋮` hunk gaps and a single header line with `+A -R` counts; collapsed previews keep changed rows and nearby context (`… +N more lines · Ctrl+O`) instead of the first raw diff lines, and `(diff omitted)` collapses to one note. Thinking blocks render as muted italic Markdown (lists, quotes, inline code and fenced code blocks), and fenced code blocks in both answers and thinking show a language label plus tree-sitter syntax highlighting for Rust, Python, JavaScript/JSX, TypeScript/TSX, Go and Bash.

## 0.1.0

- Initial workspace: core agent loop, streaming providers, tools, session log, TUI, host, subagents, approval rules/reviewer, task/multi-agent benchmarks.
