# Changelog

All notable changes to `tilde` are documented here. The project follows
semantic versioning for tagged releases.

## Unreleased

### Changed

- Startup no longer probes the OS keyring for providers that cannot use it:
  offline, deterministic (mock/replay/record) sessions skip the catalog
  credential lookup entirely, the remaining per-provider keyring reads run in
  parallel, and keyring availability is probed once per process.
- The online catalog credential check only reads the five catalog providers
  (OpenRouter, OpenGateway, FlyRouter, OpenCode, Fireworks) and skips any
  provider already covered by the environment or `api_key_helper`.
- The TUI caches provider credential statuses, so `/models`, `/auth` and
  `/doctor` no longer re-read every provider's OS keyring entry; the cache is
  dropped when a credential is saved, removed or switched.
- `tilde auth status <provider>` only reads that provider instead of all of
  them.
- The TUI draws on input and on non-streaming agent events instead of waiting
  for the ticker; streaming deltas still batch to the 16 ms tick.
- Idle TUI CPU: the event-loop tick backs off from 16 ms to 250 ms while
  nothing animates, and the git status poller runs every 10 s in a repository
  and every 60 s outside one instead of every 2 s.

## 0.2.2

### Added

- TUI `/update` installs the latest release (same download, checksum check and
  atomic binary swap as `tilde update`) and restarts into the new binary,
  resuming the current session. It names a blocker instead of losing work when
  a turn, background job, subagent, `!` shell command, `/btw` side question or
  active goal is running, or when the conversation is unsaved
  (`--no-session`). Homebrew installs get the `brew upgrade tilde` hint.
- The startup update notice now mentions `/update` for TUI users.

## 0.2.1

### Changed

- The Homebrew tap formula is refreshed by a scheduled workflow in
  `makifdb/homebrew-tap` instead of a tap token in this repository's release
  workflow.

## 0.2.0

### Added

- `tilde update` downloads the latest GitHub release, verifies its SHA-256
  checksum and replaces the running binary; `tilde update --check` only reports
  whether a newer release exists.
- A cached once-a-day update check prints an "update available" notice at
  startup (CLI stderr and the TUI transcript); disable it with
  `TILDE_NO_UPDATE_CHECK=1`.
- Homebrew installation with `brew install makifdb/tap/tilde`; release
  workflows now render and publish the tap formula when a `TAP_TOKEN` secret is
  configured.

## 0.1.0

### Added

- Windows one-line installer (`scripts/install.ps1`), linked from the README.
- GitHub issue templates and a pull request template.
- **Initial workspace**: core agent loop, streaming providers, tools, session log, TUI, host, subagents, approval rules/reviewer, task/multi-agent benchmarks.
- **MCP discovery and management**: MCP servers load automatically from the user config `$XDG_CONFIG_HOME/tilde/mcp.json`, the project `.mcp.json` (trust-gated) and `--mcp-config`; `/mcp` lists servers, trust/OAuth status and tools, `/mcp <name>` shows one server, `/mcp reconnect [name]` reconnects connected servers and `/mcp trust <path>` pins a config file. MCP `image` content blocks (and embedded image resources) are normalized into attachments for vision models.
- **Mid-run model and variant switching**: `/models`, `/variant`, `/thinking on|off` and `Alt+T` work while a run is active; same-provider changes apply on the next provider request of the active run, while cross-provider switching still waits for idle.
- **Live tool output**: running `bash` cards stream the last lines of output to the TUI tail while the command runs; the model still receives only the final budgeted result. Long-running commands are guided toward `background: true` and job `wait`/`tail` instead of `nohup`/`sleep` polling.
- **Themes**: `/theme` (and `theme` config) selects `auto`, `dark`, `light` or `contrast` palettes for chrome, markdown, diffs and syntax highlighting; `auto` follows `COLORFGBG` with a dark fallback.
- **Edit reliability**: identical no-op edits are ignored (all-no-op calls error), `replaceAll` replaces repeated occurrences, `oldText not found` notes when `newText` is already present, and non-unique matches list snippets.
- **Subagent budgets**: child agents get a default soft turn budget of 200 requests (wrap-up prompt at the budget, forced partial summary at 1.5×); profiles and calls can override `max_turns` / `turn_budget`.
- **Tool and job fixes**: `tool_search` activates matching lazy tools immediately for sibling calls in the same batch; `job wait` accepts a scalar `ids`; cancelling an already-finished job returns its status instead of an error; `todo` explains status-in-`op` mistakes with an example.
- **Code review** (`/review [<branch> | commit <ref>]`): a background reviewer subagent with its own context reports bugs in uncommitted changes, a branch or a commit. The built-in `reviewer` profile has no write or edit tool and can be replaced by a custom profile of the same name.
- **Configuration and credentials**: layered `config.toml` (user + narrowing project config), `keyring`/`auto`/`file`/`ephemeral` credential backends, labeled multi-account auth, `api_key_helper`, and MCP OAuth token storage under XDG paths.
- **Online model catalog**: models.dev v2 provider shards (DeepSeek, OpenAI, Anthropic, Google) and OpenRouter `/models` with ETag/304 revalidation, SHA-256 shard verification, TTL disk cache, local overrides, offline fallback, and bundled snapshot. `/models refresh`, `/doctor`, `/usage`, and `--list-models` report source and freshness.
- **Providers**: Anthropic Messages API (`anthropic`), Google Gemini `streamGenerateContent` (`gemini`), and OpenAI Responses API (`openai-responses`) alongside OpenAI-compatible providers.
- **OpenGateway provider** (`opengateway`): one key for models from many creators, routed per model to Messages, Responses or Chat Completions so Claude keeps `cache_control` breakpoints and OpenAI models keep `prompt_cache_key`. Includes `auth login` verification via `/credits`, the public model catalog, reported `usage.cost`, session attribution, and non-retried spending limits.
- **FlyRouter provider** (`flyrouter`): Claude over Messages with `cache_control` breakpoints, GPT over Responses with `prompt_cache_key`, everything else over Chat Completions with `reasoning_content` replay where the model family expects it. The catalog combines the public pricing API with models.dev limits; promotional `<id>-free` models resolve to the listed model at no cost.
- **OpenCode provider** (`opencode`): one Console API key for pay-as-you-go models and, as `go/<model>`, the Go subscription. The wire, limits, effort levels and prices follow OpenCode's public model lists; the session is sent as `x-opencode-session`, and the reported `usage.cost` is used (zero within Go limits). Cache writes are counted, and `/usage` shows the Go limits.
- **Reasoning replay**: signed Claude thinking and encrypted OpenAI reasoning are sent back across tool calls and turns on `anthropic`, `openai-responses`, `opengateway`, `flyrouter` and `opencode`, and left out once the conversation before them changed.
- **Prompting and context**: built-in base system prompt with `--system` override, project/user `SYSTEM.md` and `APPEND_SYSTEM.md` files, active-tool prompt guidelines, model/provider identity section, XML project instruction and skill index blocks, and named prompt sections with prefix-preserving mid-session updates.
- **Anthropic prompt caching**: ephemeral `cache_control` breakpoints on the system prompt, last tool definition, and last user/tool-result block, reported through `/cache` and `/usage`.
- **Compaction checkpoints**: structured summaries that update the previous checkpoint iteratively and track cumulative `<read-files>` / `<modified-files>` lists. Split-turn cuts pair the history summary with a dedicated turn-prefix checkpoint (`Original Request`, `Progress So Far`, `Context Needed to Continue`). User config `[compaction]` can pick a separate summarizer `model` on the active provider and override the auto-compaction threshold globally (`threshold`) or per model/glob (`model_thresholds`). Automatic compaction prepares summaries speculatively in the background near the threshold and idle host loops apply them, guarded against stale prefixes and oversized tails.
- **Session storage**: large image/file attachments in session logs are externalized to content-addressed `<session>.blobs/` files referenced as `blob://<hash>` and hydrated transparently on load; legacy inline logs still load, forks copy referenced attachment blobs, and blob GC keeps them. All provider wires share one per-request attachment budget (newest 16 images / 20 MiB base64, older or unsupported attachments replaced with omission notes).
- **Turn-based workspace checkpoints**: every user turn captures a content-addressed workspace checkpoint (gitignore-respecting, excluding `.git`/`.hg`/`.svn`) alongside `write`/`edit` pre-images. `/undo` and `/retry` now revert bash side effects too: modified files are restored, deleted files and symlinks recreated, new files and empty directories removed, and ignored files still fall back to write/edit pre-images. Snapshots and content objects are owner-only, survive restart and fork copies, and fall back to write/edit-only when the workspace exceeds the checkpoint limits (8,000 entries, 128 MiB total, 16 MiB per file).
- **Hooks**: `[hooks]` lifecycle commands for `session_start`, `user_prompt_submit`, `pre_tool_use`, `post_tool_use`, and `run_end` with JSON stdin, exit-code-2 / JSON deny decisions, timeouts, and project-hook trust gating.
- **Skills and customization**: `SKILL.md` discovery and `skill` tool, custom slash commands (`commands/*.md` with `$ARGUMENTS`), and custom subagent profiles (`agents/*.md`) with per-profile tool allowlists and model defaults.
- **Runtime plan mode**: `ApprovalMode::Plan`, `plan` tool writing `.tilde/plans/plan.md`, approval via `/plan approve`, discard/off controls, and headless `--plan` support.
- **Yolo mode**: `yolo` is a cycle mode that allows every tool call without prompting while deny rules and catastrophic commands still block; `--yes` starts in it.
- **Sandbox and trust**: bash sandbox network denied by default (`--sandbox-network` to opt in), MCP config hash pinning (`mcp trust` / `--trust-mcp`), MCP stdio servers launched under the sandbox when enabled, and a Windows Job Object sandbox helper.
- **LSP diagnostics**: opt-in `[lsp.<name>]` servers, lightweight one-shot LSP client, post-edit diagnostics on `write`/`edit`, and a `diagnostics` tool.
- **TUI usability**: transcript search (`/search`, Ctrl+F), hunk-based `/diff` review with accept/revert, prompt-cache diagnostics (`/cache`), structured logging (`--verbose`, `/doctor`), runtime provider/model catalog support, a status-bar `folder:branch` chip (`*` marks uncommitted changes) refreshed by a background git poller, and an interactive `!` shell modal with live streamed output, scrollback, history, persistent `cd`, mouse selection and builtins (`clear`, `exit`). Interactive prompts run on a PTY sized to the modal (`brew`/`sudo`/`read` confirmations accept keys; `Esc` cancels; `Ctrl+C` reaches the child), while `Ctrl+S` explicitly shares a bounded, sanitized result with the model for its next prompt (local-only by default). Full-screen terminal apps are not yet supported.
- **Worker upgrades**: worker subagents can run safe build/test/lint commands in bash; parser output minimization for `bash` (cargo, git status, pytest, go test, JS test runners) with raw-output blob spill.
- **Evaluation and release**: eval v2 per-task JSON metrics (turns, usage, cost, tools), OpenRouter eval mode, eval report gate, nightly real-model workflow, binary-size gate, cross-platform CI (Linux/macOS/Windows), release workflow with checksums, `scripts/install.sh`, documentation, and dual MIT/Apache-2.0 license files.

### Changed

- Bare `tilde` in an interactive terminal opens the TUI; piped invocations
  still print the explicit "nothing to do" error.
- README restructured around a hero screenshot, quick start, "Why tilde" and a
  docs table; `docs/getting-started.md` and `docs/tui.md` match the new install
  and TUI startup behavior.
- **Rule enforcement in every mode**: deny and ask rules now apply to headless `--yes`/`--auto` runs through a shared rule guard; a headless ask rule denies because there is no prompt. Previously `--yes` used `ApprovalPolicy::AllowAll`, which bypassed the rule store entirely, so `--deny 'Write(*)'` still wrote the file.
- **Session recovery**: a complete but unparseable session line (corrupt JSON, a non-UTF-8 line, or an unknown record type from a newer release) is skipped instead of truncating the log at that offset; the raw bytes are saved to `<session>.corrupt.jsonl`. Only an unterminated final line is a torn tail and gets the `.jsonl.bak` treatment.
- **Sidecar writes**: metadata updates mark the sidecar stale and flush on the next `sync()` or structural switch instead of rewriting the whole index on every todo/usage/title update.
- **Bash catastrophic guard**: launchers (`sudo`, `env`, `nohup`, `timeout`, `nice`, ...) are unwrapped before matching power/format commands, paths are lexically normalized (`//etc`, `/./etc`, `/etc/../etc`), `/home/<user>`, `/opt`, `/root`, `/srv` and `/boot` are protected, and `chmod`/`chown -R` checks every operand. `awk` joins the opaque programs that allow rules cannot match.
- **Destructive-command reflection narrowed to what other agents gate**: a concrete path outside the workspace is no longer a reflection trigger (jcode's `classify_target` returns `Low`), project manifests (`AGENTS.md`, `package.json`, `Cargo.toml`, `build.rs`, `Makefile`, `bunfig.toml`, `.github/workflows/`) are ordinary working files instead of protected paths, a variable assigned a scratch path in the same command (`TMP=$(mktemp -d); ... > "$TMP/a.txt"`) is treated as scratch, and `git reset --hard`, `git checkout --` and `git restore` are routine operations rather than justification-gated (`git clean` stays gated). Protected paths now follow Claude Code's list: `.git`, `.cargo`, `.tilde`, `.claude`, `.vscode`, `.idea`, `.husky`, `.devcontainer`, `.yarn`, `.mvn`, `.config/git` and shell/agent config files (`.bashrc`, `.zshrc`, `.profile`, `.envrc`, `.npmrc`, `.gitconfig`, `.mcp.json`, `.claude.json`). Catastrophic targets are unchanged and remain hard-blocked.
- **Path rules**: `Write(src/*)` and friends now match absolute paths inside the workspace by resolving them against the session cwd.
- **MCP**: the trust check reads the config once and parses the same verified bytes; remote HTTP endpoints require HTTPS (loopback HTTP allowed), reject embedded credentials, do not follow redirects, and cap response bodies at 8 MiB.
- **Sandbox**: bubblewrap's path is resolved once at construction and reused; unresolvable writable roots are lexically normalized instead of added verbatim.
- **Provider retries**: the default retry policy now retries (3 attempts) instead of making one attempt; a server `Retry-After` is capped at 60 s; error response bodies are read with a 64 KiB cap and the connect timeout; the SSE decoder uses a scan cursor instead of rescanning the buffer per chunk; Gemini `thoughtSignature` values are recorded and replayed on the next request.
- **Compaction**: a summarization call retries retryable failures; `CompactionFailed` is emitted on cancellation and checkpoint-write failure; a compaction failure ends the run as `RunEnd::Error` instead of `Aborted`.
- **TUI**: pasted attachment paths are sniffed and decoded off the UI thread, the session picker lists sessions off the UI thread, `display_width_from` walks graphemes without allocating, the composer caches its wrapped rows per frame, `truncate_text` uses display width, and one `active_modal()` priority drives input, rendering and footers.
- **Manual `/compact`** is cancellable: `Abort` stops it instead of blocking the host loop.
- **CI**: concurrency group, `--locked` everywhere, an MSRV job, a cargo-deny job with `deny.toml`, Windows test compilation plus main-branch tests, and nightly evals fail when their secret is missing instead of silently passing.
- **Claude thinking**: Claude 4.6 and later now receive adaptive thinking with `output_config.effort` and no `temperature`; they rejected the previous `budget_tokens` form with a 400. Older models keep the token budget.
- **Rename**: binary, crates, environment variables (`TILDE_*`), XDG config/data/cache/state paths and the project state directory (`.tilde/`) now consistently use the `tilde` name; legacy `t-agent` paths are no longer read.
- **Session recovery**: a torn, unterminated or non-UTF-8 session tail is saved to a `.jsonl.bak` backup and truncated at the last intact record instead of silently hiding later records; opening the session surfaces a recovery notice.
- **Auto-mode fast path**: `sed`, `xargs`, git pager options (`-O`, `--open-files-in-pager`) and `cd` outside the workspace are no longer auto-approved; sensitive paths are matched after normalizing `.`/`..`, `~` and duplicate slashes, and legacy `cat ...` grants are not auto-allowed.
- **Tool ordering**: consecutive parallel-safe tool calls in one assistant turn still run concurrently but no longer run ahead of earlier writes or exec calls.
- **Provider streaming**: `"error": null` no longer aborts OpenAI, Gemini or Responses streams; Responses tool deltas for unseen `item_id`s receive distinct indexes instead of merging into index 0.
- **Credential and session privacy**: model-invoked `bash` commands, background jobs and stdio MCP servers no longer inherit built-in provider/search API key environment variables (explicit MCP `env` entries still apply); session directories, logs, sidecars, catalogs and forked blobs are created and tightened owner-only (0700/0600).
- **Resume picker**: `/resume` no longer renders a preview pane under the session list; rows keep title, message count and age metadata and use the freed rows for more sessions.
- **Bash destructive-target reflection**: deleting or overwriting ordinary files inside the workspace no longer requires a `justification` retry (for example `git rm levels.js` or `rm -f src/main.rs`); outside-workspace targets, the workspace root itself, and protected metadata paths (`.git`, `.tilde`, `AGENTS.md`, build manifests) still require justification, and catastrophic/credential targets remain hard-blocked.
- **In-place undo/retry**: `/undo` and `/retry` rewind the active session leaf in the existing log instead of copying the remaining history into a sibling `*-undo-*`/`*-retry-*` session file; an explicit leaf-reset record supports undoing back to an empty history, and previous branches remain reachable in the tree.
- **Session filenames**: `/new` opens a fresh timestamped `session-<ms>.jsonl` beside the current session, and `/fork`/`/btw`/rotation fallbacks derive their names from the base stem, so repeated switches no longer chain `-new-` suffixes past the filename limit.
- **Markdown rendering**: streaming answers cache the rendered stable prefix and re-render only the last top-level block; code highlighting is cached per language and source, and blocks past the size/line cap keep a highlighted prefix instead of dropping all color. Highlighting uses Syntect's bundled TextMate grammars (228 syntaxes, including Rust, Python, JavaScript/JSX, TypeScript/TSX, Go, Bash, JSON, TOML, YAML, HTML, CSS, SQL, C/C++, Java, Ruby, PHP and C#) through one shared scope-to-palette mapping that colors keywords, strings, functions, types, properties, numbers, constants, attributes, operators, punctuation, labels and comments. Fenced code renders with a muted language label above a backgrounded block; the label is skipped and wrapped rows joined when copying; links carry OSC 8 hyperlink metadata across prose and table cells (clickable only on terminals that advertise support, keeping the visible `(url)` fallback); task lists use checkbox markers instead of bullets; narrow multi-column tables fall back to key/value records; footnotes, GFM alerts and smart punctuation are enabled, markdown fences holding a table are unwrapped, HTML comments are hidden, image alt text and H1/H2 underlines are rendered, and partial closing fences are trimmed while streaming.
- **Session maintenance**: `sessions gc` also sweeps legacy `blobs.undo-*` stores left in the data root by older releases (dry-run previews them), and the append-only session catalog compacts itself to the latest record per live session once stale or tombstoned records dominate.
- **Background jobs**: cancelling a job with `job cancel` suppresses the follow-up completion notice, since the cancel result already reports its terminal state.
- **Todo tool errors**: an invalid todo op now names its `ops[i]` index and action and hints the missing `id` for update/remove instead of returning a bare serde error.
- **Model picker**: `/models` opens with the cursor on `All models`, followed by `Authenticated` and `Not configured` provider groups; up to five recently selected models appear in a `Recent` section at the top of the picker and of model lists, persisted as `recent_models` in the user config. `All models` lists only authenticated providers' models and labels each row with `provider/model` (duplicate ids across providers stay distinct). Type to filter providers or models (multi-term match over provider, id, name and details), with Esc clearing the filter before backing out. Selecting a provider from `Not configured` opens the API key prompt inline (`Enter to connect`), returns to that provider's model list after saving (refreshing the OpenRouter catalog when needed), and returns to the scope picker on Esc cancel. Selecting a model from another authenticated provider switches the session provider in place. OpenRouter catalog models are fetched when OpenRouter is active or configured.
- `ApprovalPolicy` includes `Plan` and `AllowAll`; `ApprovalMode` cycles `manual → auto → yolo → plan → manual` (`--yes` starts in yolo mode, and `plan` is the read-only mode; the separate `readonly` mode and `--read-only` flag are removed).
- `AgentConfig` carries hooks; `ToolContext` carries LSP server configuration.
- `AuthStoreMode::default()` is `File` in library code; the CLI uses `auto` by default.
- Provider slots resolve the active provider name after runtime swaps, so the prompt model section, cost lookup, and subagent context-window selection follow the switched provider.
- **Catalog refresh notices**: automatic catalog refreshes (startup, key save) no longer print a success line, so an empty transcript stays clean; `/models refresh` output and refresh failures still show, and a clean refresh now warns when the selected model is no longer in the catalog and drops the reasoning variant set for it. The model picker, `/models`, `/doctor`, and `/usage` all describe the snapshot the TUI itself refreshed instead of the bundled one.
- **TUI rendering**: edit/write cards render parsed diffs with right-aligned line numbers, `+`/`-` gutter signs, subtle add/remove backgrounds, wrapped long lines, `⋮` hunk gaps and a single header line with `+A -R` counts; collapsed previews keep changed rows and nearby context (`… +N more lines · Ctrl+O`) instead of the first raw diff lines, and `(diff omitted)` collapses to one note. Thinking blocks render as muted italic Markdown (lists, quotes, inline code and fenced code blocks), and fenced code blocks in both answers and thinking show a language label plus Syntect syntax highlighting (200+ TextMate grammars).
