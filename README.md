# tcode

Small, safe Rust coding agent with a fullscreen TUI, print mode, streaming
providers, subagents, approvals and an online model catalog.

- Docs: [getting started](docs/getting-started.md), [architecture](docs/architecture.md),
  [configuration](docs/configuration.md), [providers and catalog](docs/providers.md),
  [security](docs/security.md), [extensions](docs/extensions.md),
  [evaluation](docs/evaluation.md).
- Install: `./scripts/install.sh` or the macOS `tcode` launcher below.
- License: MIT OR Apache-2.0 (`LICENSE-MIT`, `LICENSE-APACHE`); changes in
  [CHANGELOG.md](CHANGELOG.md).

## tcode launcher (macOS)

```sh
./scripts/install_tcode.sh   # builds, installs ~/.local/share/tcode/tcode,
                             # and writes ~/.local/bin/tcode
~/.local/share/tcode/tcode auth login deepseek   # or /auth inside tcode
tcode                        # opens the TUI from the current directory
```

`tcode` defaults to the `deepseek` provider (with `deepseek-flash` from config or
its provider default) and restores the saved TUI mode (auto by default, with the
auto reviewer). It reads provider credentials from the configured auth store (OS
keyring or `auth.json`) and needs no shell environment variable.
`TCODE_PROVIDER`, `TCODE_MODEL`, `TCODE_VARIANT` and `TCODE_THINKING` override
`~/.config/tcode/config.toml` when set. Set `TCODE_MODE=manual` to start in
manual approval mode, or `TCODE_AUTO_REVIEW=0` for deterministic auto without
reviewer calls. TUI sessions
auto-save under `$TCODE_SESSION_DIR/<project>-<hash>/session-<timestamp>.jsonl`
(default: `$XDG_DATA_HOME/tcode/sessions`, then
`~/.local/share/tcode/sessions`); the project bucket is derived from the
canonical working directory. `.tcode/` in a repository is only for project
permission rules. After the first completed turn a small
provider request generates a short session title. `/resume` lists previous
sessions by title and relative age, not by file path. Pass `--no-session` to keep
a session in memory. Type `/` in the TUI to
open the command palette; `Tab` (or `→` at the end of the line) completes the highlighted
command without running it, and `Enter` runs it. The completion suffix appears in gray after
the cursor. `/models` opens the model picker (catalog and prices); choosing a
model with thinking support then opens its variant picker (`off`, `low`, `high`,
`max`). `Alt+T` cycles the current model's variant without opening a menu, and
`/variant [off|low|high|max|default]` selects one directly. The statusline shows
the effective level (for example `deepseek-flash:high`). Thinking content is
streamed and stored with the turn; `Ctrl+T` shows or hides the dim `∴` blocks,
`/thinking on|off` enables or disables model thinking, writing `thinking` to
the user config while keeping the last variant level, and
`/thinking show|hide` sets visibility directly. Visibility is saved as
`show_reasoning` and restored on the next TUI start. The variant and thinking
toggle are recorded in the session and restored on `/resume`; `--variant` / `--thinking`
(or `TCODE_VARIANT` / `TCODE_THINKING` for `tcode`) set the startup choice. The current model is marked `●`; use ↑/↓ +
Enter to select, Esc to close. You can also set `TCODE_MODEL` when
launching if you want a different default.

`tcode` opens a Claude-style **fullscreen** TUI (alternate screen, PageUp/PageDown
or mouse-wheel scroll; drag selects text and copies it on release). Scrolling up
stays put while the model streams: the viewport and the rows under the cursor keep
their position (even when the streaming message completes and moves into the
committed transcript), and the statusline shows a clickable `↓ back to bottom · Esc`
chip (`↓ new activity · Esc` once tokens arrived while you were reading), degrading to
shorter labels on narrow terminals; clicking the chip, `Esc`, or `Ctrl+End`
jumps back to the latest output (`Ctrl+Enter` does too while scrolled), as does
sending a new prompt. Long sessions
open with the latest window and page older history from the session file as you
scroll near the top, keeping the reading position anchored; loaded history pages
are kept in a bounded LRU window and reloaded on demand; tool calls default to
**quiet** cards: a one-line `●` header and a `⎿` result line with a blank line
between cards. Write and edit cards show a line-numbered diff preview with `+`/`-`
gutter signs and subtle add/remove tints: the header carries `+A -R` counts, and
the collapsed preview keeps changed rows plus nearby context (up to 8 lines,
ending with `… +N more lines · Ctrl+O`); other calls keep their body hidden.
`/settings` lets you pick the edit diff style (`default`, `gutter`, `dual`,
`inline`, `side_by_side`, `gutter_inline`) with a live preview above the picker;
it is saved as `edit_diff_style` and defaults to `default`.
`/toolcalls full` widens previews (Bash tail, Grep/Glob/Search/Index head,
Write/Edit diff up to 12 lines); failed calls always show their error tail. Long
headers and tool-output preview lines are clipped with `…` instead of hard-wrapped,
so one output line never becomes a wall of broken paths; diff rows wrap under a
hanging gutter instead. Consecutive
read-only calls in one step, including shell commands the permission layer
classifies as safe, collapse into one `● Explored · 2 reads, 2 commands` card:
reads merge into a single `⎿ Read a, b`, other actions stay one per line, and
raw output is left to `Ctrl+O`. `Ctrl+O` expands **every** tool card in place
(full output and diffs) and pressing it again collapses them all; the transcript
itself is unchanged. Slow calls append elapsed time (for example
`⎿ exit 0 · 1.2s`); fast calls omit it. While a tool runs, the statusline names it
(`⠧ Bash(cargo test) · 2s`) instead of leaving a half-written card. The composer
and finalized user messages
use a darker block background (`48;5;236`) so your input is visually distinct;
the composer itself is framed without a background fill and grows with your text.
Long input soft-wraps at the composer edge (word-aware, a word wider than the box is
split), the cursor follows the wrap onto the next visual line, and the box stops
growing at six rows: the `↑`/`↓` counters show how many rows are scrolled out of view.
Assistant Markdown renders styled: headings, bold/italic, inline and fenced code,
lists, quotes, tables and links show without raw `**`, backticks, pipe rows or
fence markers. Fenced code blocks show a dim language label and are syntax
highlighted (Rust, Python, JavaScript/JSX, TypeScript/TSX, Go and Bash).
Thinking/reasoning blocks render as muted italic Markdown, so their headings,
lists, inline code and fenced code blocks render normally (code blocks keep
their background, language label and highlighting instead of being italicized
as plain text).
`Enter` sends; `Shift+Enter` (or `Ctrl+J` where the terminal cannot report the
Shift modifier) inserts a newline. Arrow keys, `Home`/`End`, `Backspace` and
`Delete` edit the composer at the cursor. `Ctrl+Z` undoes; `Ctrl+W` and
`Alt+Backspace` delete a word; `Ctrl+Left/Right` or
`Alt+Left/Right` move by word; `Ctrl+K` / `Ctrl+U` kill to line end/start and
`Ctrl+Y` yanks. `Ctrl+C` aborts the active run; when idle it clears the composer
draft (recoverable with `Ctrl+Z`), and pressing it twice on an empty composer
quits. Multi-line paste is preserved, and ↑/↓ recall
previously sent prompts when the cursor is on the first/last composer row
(including rows created by wrapping).
While a run is active, `Enter` steers the current run: the message is delivered at
the next safe point (after the current tool call or model response, before the
next model request); queued steering also skips the remaining tool calls in the
current batch with `not executed: steered` results. `Alt+Enter` (or `Ctrl+Q`)
queues a follow-up for after the run. Setting `interrupt_on_steer = true` (or the
`Interrupt stream on steer` toggle in `/settings`) cuts an in-flight model
stream as soon as a steer arrives and re-requests immediately with the partial
answer preserved. Queued messages stay in a pending band above the composer
until the agent actually admits them, then enter the transcript at that point;
`Alt+Up` (`Shift+Up` or `Ctrl+Up`) or clicking a band row recalls a queued message
into the editor, `/queue` lists the queue (`/queue clear` drops it), and an empty
`Enter` (or `Esc`) aborts the active run so queued steering is sent next.
`/keys` lists the global bindings.
Type `@` to open the workspace file palette; Tab or Enter inserts the selected
path. Selecting an image or PDF attaches it instead of inserting the path.
`Ctrl+V` pastes an image from the clipboard as an attachment (or falls back to
clipboard text), and pasting a single existing image/PDF path — including a file
dragged into the terminal — attaches it too. The strip above the composer shows
what will be sent; Backspace in an empty composer removes the last draft
attachment. Images are normalized to PNG/JPEG/WebP/GIF (at most 2000 px per edge,
4.5 MiB base64 each); PDFs are stored inline up to 10 MiB base64; 8 attachments
and 20 MiB base64 per prompt. They are sent as `image_url` / `file` content parts
to models that accept them; known DeepSeek catalog models reject PDFs up front
and non-vision models omit images with a placeholder. Requests keep the newest
images (16 per request / 20 MiB base64, older ones replaced with placeholders),
duplicate re-reads are not resent, and a tool card warns when the current model
cannot consume an attachment. Text and code files stay on `@path` and the `read`
tool; the model can also open workspace images and PDFs itself with `read` — the
result comes back as a tool-result attachment, lowered to a follow-up user
message on Chat Completions wires. Set `TCODE_ASSISTANT_AFTER_TOOL_RESULT=1`
to insert an assistant bridge between tool results and the following user message
for strict Mistral-style hosts. `Ctrl+R` searches sent prompts backwards; Enter
accepts the match and Esc restores the draft.
Manual-mode write/exec approvals and explicit `ask` rules
use a cyan-bordered Permission modal matching the model and auth overlays. It
shows the full command (no `...` truncation), write content, or edit previews,
plus risk/tier metadata and a selectable action list (`Allow once` is preselected;
↑/↓ + Enter, or `y`/`a`/`A`/`n`). While the agent is
working, the statusline shows an animated spinner and elapsed seconds
(`⠧ running · 2s`), plus a `⠧ working…` line when no text is streaming. Token
and token/cache/cost totals are on demand via `/usage`, not in the statusline. The
TUI has no turn cap by default; print mode defaults to 100. `--max-turns N` sets a cap
(0 = unlimited).
Remove stored credentials with:

```sh
tcode auth logout deepseek
```

Re-run the installer after updating the binary.

## Run

```sh
# Deterministic mock provider (default)
cargo run -p tcode -- -p "hello"

# Recorded SSE replay
cargo run -p tcode -- --replay fixtures/mock-stream.jsonl -p "hello"

# Fullscreen TUI; auto mode by default, no permission cards;
# wheel/PageUp scroll, drag to select+copy
cargo run -p tcode -- --tui
cargo run -p tcode -- --tui --provider deepseek --variant max

# Plan flag: inspect and plan; writes/exec are denied
cargo run -p tcode -- --plan -p "plan the refactor"

# Built-in base system prompt is always sent; --system replaces the base
# (tool guidelines, environment, context, skills, model and mode still append).
# Project context is on by default: $XDG_CONFIG_HOME/tcode/AGENTS.md
# (or ~/.config/tcode/AGENTS.md), falling back to ~/.claude/CLAUDE.md,
# then AGENTS.override.md > AGENTS.md > CLAUDE.md from the project boundary
# (nearest .git or home) down to cwd.
# @path imports expand up to 5 hops; nested files load on first access and
# edited files reload at turn boundaries.
cargo run -p tcode -- --tui

# Disable all context files for headless/wrapper runs:
cargo run -p tcode -- --no-project-context -p "hello"

# TUI with tools via recorded multi-turn stream
cargo run -p tcode -- --tui --replay fixtures/mock-write-stream.jsonl

# Auto mode: deterministic fast path + reviewer; denials continue without a prompt
cargo run -p tcode -- --tui --auto

# Fast deterministic auto, no reviewer calls; unresolved actions are denied
cargo run -p tcode -- --tui --auto --no-auto-review

# Auto-write but prompt for every exec (former accept-edits behavior)
cargo run -p tcode -- --tui --auto --ask 'Bash(*)'

# Rules are evaluated before the mode: deny > ask > allow
cargo run -p tcode -- --tui --auto \
  --allow 'Bash(cargo test:*)' --ask 'Bash(git push:*)' --deny 'Bash(rm -rf /*)'

# OS sandbox for bash is opt-in (default off)
cargo run -p tcode -- --tui --sandbox   # require a backend; fail closed

# Default-off BM25 workspace search tool (no vector index)
cargo run -p tcode -- --retrieval -p "find the cache stats formatter"

# Parallel subagents are on by default: `task` explorer + `worker` + `task_result`
cargo run -p tcode -- -p "review the error handling in this crate"
# Disable subagent tools for a session:
cargo run -p tcode -- --no-subagent -p "review the error handling in this crate"
# stdio MCP server; discovered tools are named mcp__<server>__<tool>
cargo run -p tcode -- --mcp-config fixtures/mcp-echo.json -p "use the echo tool"

# Headless tools: default print mode denies tools. Opt in explicitly.
cargo run -p tcode -- --replay fixtures/mock-tool-stream.jsonl --yes -p "run"
cargo run -p tcode -- --provider openai --model gpt-4o-mini --auto --ask 'Bash(*)' -p "edit this repo"
cargo run -p tcode -- --provider openai --model gpt-4o-mini --plan -p "inspect this repo"

# Attach an image or PDF to a print-mode prompt (repeatable)
cargo run -p tcode -- --attach shot.png -p "describe the UI in this screenshot"
cargo run -p tcode -- --attach spec.pdf -p "summarize this document"

# Real OpenAI-compatible provider
OPENAI_API_KEY=... cargo run -p tcode -- --provider openai --model gpt-4o-mini -p "hello"

# DeepSeek preset (DEEPSEEK_API_KEY is read from the environment)
DEEPSEEK_API_KEY=... cargo run -p tcode -- --provider deepseek --model deepseek-flash -p "hello"

# OpenRouter preset (any of its models; the catalog is fetched, not embedded)
OPENROUTER_API_KEY=... cargo run -p tcode -- --provider openrouter \
  --model anthropic/claude-sonnet-4.5 -p "hello"

# OpenRouter catalog: context, tool/vision support and per-1M prices
OPENROUTER_API_KEY=... cargo run -p tcode -- --provider openrouter --list-models

# Long-session context compaction
# (default: model catalog window, 200k when unknown; 20k-token tail, at least 2
# whole messages kept, summary budget scaled from discarded history to 4k-8k
# output tokens)
cargo run -p tcode -- --context-window 128000 \
  --keep-recent-tokens 12000 --keep-recent 2 -p "..."
# Fixed summary budget instead of the scaled default
cargo run -p tcode -- --compact-summary-tokens 6000 -p "..."

# Model-visible tool-result budget (approx. tokens; 4 bytes ≈ 1 token)
cargo run -p tcode -- --tool-output-tokens 8000 -p "..."

# Budgets: estimated session cost and per-run wall clock
cargo run -p tcode -- --max-cost-usd 0.50 --max-wall-seconds 300 -p "..."

# Model catalog: context, tool/vision support and official pricing (no key)
cargo run -p tcode -- --provider deepseek --list-models
```

DeepSeek thinking mode replays `reasoning_content` on every assistant turn
(an empty string when a turn has none) and omits it when thinking is disabled,
so multi-turn tool calls stay valid while history bytes remain cache-stable.

Inside the TUI, type `/` to open the command palette and choose `/models`.
The picker opens with the cursor on `All models`, followed by `Authenticated`
and `Not configured` provider sections from the active catalog. `All models`
contains only models from authenticated providers; the combined list prefixes
each model with its provider (`provider/model`), so the same model id can appear
under multiple providers. Each provider list shows its models with context,
off-peak pricing, status and updated date. Type to filter the current list
(space-separated terms match provider, id, name and details); Backspace edits,
Ctrl+U clears, and Esc clears the filter before going back. Use ↑/↓ and Enter to
select and Esc to return to the provider list. Selecting a provider from
`Not configured` opens the API key prompt inline (the modal shows the provider's
key page, `Ctrl+O` opens it in a browser); saving returns to that provider's
model list and refreshes the catalog when needed, while `Esc` returns to the
scope picker. Selecting a model from another authenticated provider switches
the session provider in place.
`/models refresh` fetches the online catalog on demand. The catalog combines
models.dev v2 provider shards (`deepseek`, `openai`, `anthropic`, `gemini`),
OpenRouter and OpenGateway `GET /models` and FlyRouter `GET /api/pricing` when
that provider is active or has a configured credential, a disk cache, local overrides and a bundled fallback.
`/auth` opens the provider credential list (already authenticated providers are
grouped at the top); select a provider to paste an API key without leaving the
session, and the next turn uses it immediately.

### Providers

`--provider` selects the wire preset: `mock`, `openai`, `openai-responses`,
`deepseek`, `openrouter`, `opengateway`, `flyrouter`, `anthropic`, or `gemini`. The OpenAI-compatible
presets (`openai`, `deepseek`, `openrouter`) speak Chat Completions, so
`--base-url` reaches any compatible endpoint; `openai-responses` speaks the
Responses API, while `anthropic` and `gemini` use their native APIs.
`opengateway` and `flyrouter` pick Responses, Messages or Chat Completions per
model (see [docs/providers.md](docs/providers.md)).
`--api-key-env` names the variable that holds the key. Defaults:
`OPENAI_API_KEY`, `DEEPSEEK_API_KEY`, `OPENROUTER_API_KEY`, `ANTHROPIC_API_KEY`,
`GEMINI_API_KEY`, `OPENGATEWAY_API_KEY`, `FLYROUTER_API_KEY`; OpenRouter defaults to
`https://openrouter.ai/api/v1`, OpenGateway to `https://apis.opengateway.ai/v1`,
FlyRouter to `https://api.flyrouter.ai/v1`, and all three require an explicit
`--model`. OpenRouter and OpenGateway report the actual credit cost of
every generation (`usage.cost`); that number wins over the local per-request
catalog estimate at the peak/off-peak tier active for each call, which is
recorded when the provider returns no cost. Both feed `/usage`, the budget
check, and `--max-cost-usd`.

Provider credentials can be stored once instead of exported in every shell:

```bash
tcode auth login deepseek          # opens the key page, hidden paste, verifies, saves
tcode auth login openai --with-api-key < key.txt   # stdin, no prompt
tcode auth login openrouter --no-browser --no-verify
tcode auth status                  # or --json; never prints the full key
tcode auth logout deepseek         # or --all
```

A non-empty environment variable still wins over the stored key. The credential
backend is selected by `--auth-store`, `TCODE_AUTH_STORE`, or `auth_store` in
config: `auto` (default) uses the OS keyring when available and falls back to
`$XDG_CONFIG_HOME/tcode/auth.json` (falling back to
`~/.config/tcode/auth.json`, mode 0600); `file` uses `auth.json` only;
`keyring` requires the OS store (macOS Keychain, Linux `secret-tool`) and fails
closed if unavailable; `ephemeral` keeps keys in memory for the process only.
Legacy v1 `auth.json` files migrate on read. Multiple accounts per provider can
be saved with `--label`, listed with `auth accounts`, activated with
`auth use <provider> <label>`, and removed with `auth logout <provider> --label
<label>`. Verification is best-effort: 401/403 rejects without saving;
network/5xx/`--no-verify` saves with a warning. Inside the TUI, `/auth` opens the
provider list modal (authenticated providers first), `/auth login [provider]`
and `/auth logout [provider]` manage keys; for the active provider a saved key
takes effect on the next turn.

### Configuration, auth helper and model catalog

User settings live in `$XDG_CONFIG_HOME/tcode/config.toml` (fallback
`~/.config/tcode/config.toml`). A project may only narrow behavior in
`.tcode/config.toml` (`model`, `variant`, `thinking`, `catalog.offline = true`);
provider, auth, helper, mode, visibility and catalog URL fields in a project
file are ignored with a warning.

```toml
provider = "deepseek"        # mock | openai | openai-responses | deepseek | openrouter | opengateway | flyrouter | anthropic | gemini
model = "deepseek-flash"
variant = "high"             # off | low | high | max (model-dependent)
thinking = true              # false disables model thinking; last variant kept
mode = "auto"                # manual | auto | yolo | plan (TUI, saved by /mode)
show_reasoning = true        # show dim reasoning blocks in the TUI
interrupt_on_steer = false   # cut an in-flight model stream when a steer arrives
max_goal_token_budget = 200000  # optional cap for /goal budget
edit_diff_style = "default"  # default | gutter | dual | inline | side_by_side | gutter_inline
auth_store = "auto"          # auto | file | keyring | ephemeral
api_key_helper = "op read op://dev/deepseek-key"   # stdout is the key; 10s timeout

[catalog]
url = "https://models.dev/experimental/v2.0"       # models.dev v2 base
ttl_secs = 21600
offline = false
```

Precedence: explicit CLI flags > environment > project config > user config >
defaults. `api_key_helper` sits between the provider's environment variable and
stored credentials; a failing helper is reported and never logs its output.
The key helper can also be set with `TCODE_API_KEY_HELPER`.

Every session sends a built-in base system prompt covering the harness contract,
editing rules, planning and verification discipline, and reporting style.
`--system TEXT` replaces that base. Without the flag, `.tcode/SYSTEM.md` in
the working directory is used, then `$XDG_CONFIG_HOME/tcode/SYSTEM.md`, then
the built-in default. `APPEND_SYSTEM.md` in the same locations adds further
instructions; project files take precedence over user files and matching files
are not combined. The prompt is assembled in stable order: base instructions,
`# Tool guidelines` contributed by active tools, appended instructions,
`# Environment` (working directory and platform), `# Project context` (each
file in a `<project_instructions path="...">` block), `# Available skills`
(`<available_skills>` XML), `# Model` (current model and provider), and active
auto/plan mode guidance. When a runtime section changes mid-session (model,
mode, context, skills, or active tool set), the system prompt stays pinned to
the session-start sections and the change is appended to the conversation as a
framed system prompt update message (hidden from the transcript), so the cached
prefix is preserved. The pinned baseline and last-delivered sections are saved
in the session log and restored on resume (and copied into forks and side
forks), so a resumed conversation keeps the same system-prompt prefix without
re-sending updates already present in its history. OpenAI Responses requests
also carry a stable per-session `prompt_cache_key`.

The online model catalog is fetched with conditional requests (`ETag`/304),
retries transient failures, verifies each models.dev shard's size and SHA-256
prefix, and caches the merged result under
`$XDG_CACHE_HOME/tcode/models.json` (fallback `~/.cache/tcode/models.json`).
Several providers are merged into one cache; a failed or missing provider keeps
the previous/bundled models. Refresh runs in the background on TUI startup when
the cache is stale, on `/models refresh`, and on `--list-models` unless
`--offline`/`TCODE_OFFLINE=1`/`catalog.offline` is set. Catalog network access
never sends API keys; OpenRouter, OpenGateway and FlyRouter models come from their
public lists when that provider is active or has a configured credential.
Override files add, patch or disable models (`disabled: true`) and can live at
`$XDG_CONFIG_HOME/tcode/models.json`, `.tcode/models.json` in the project, or
be passed with `--model-catalog-file`:

```json
{
  "models": [
    {
      "provider": "deepseek",
      "id": "deepseek-flash",
      "context_window": 1048576,
      "supports_pdf": false
    },
    {
      "provider": "openrouter",
      "id": "vendor/model",
      "name": "Custom model",
      "off_peak": {"input": 1.0, "cached_input": 0.1, "output": 2.0}
    },
    {"provider": "deepseek", "id": "old-model", "disabled": true}
  ]
}
```

Environment overrides: `TCODE_MODEL_CATALOG_URL`,
`TCODE_MODEL_CATALOG_TTL_SECS`, `TCODE_MODEL_CATALOG_CACHE`,
`TCODE_OFFLINE`. CLI flags: `--model-catalog-url`, `--model-catalog-file`,
`--offline`, `--auth-store`. When `--max-tokens` is omitted, each request uses
the catalog's output limit clamped to the remaining context window (models
outside the catalog keep the provider default). `/doctor` reports the catalog
source, fetch age, staleness, cache path, override files and warnings; `/usage`
shows cost recorded per request (provider-reported when available, otherwise
the catalog estimate at that call's peak/off-peak tier); older sessions without
recorded costs still fall back to an estimate labeled with the catalog source
and age.

Transport failures are classified instead of surfaced as strings. A connect
error, a 429 or a 5xx is retried up to 4 attempts with 400 ms → 8 s exponential
backoff (±10% jitter); `Retry-After` is honored but never exceeds the 8 s cap or
the attempt budget. A 400/401/404 fails immediately with the status, the response
body and one next step (`check the API key ...`, `check --model and --base-url`).
Requests time out after 30 s waiting for headers, and a stream that delivers no
bytes for 120 s fails as stalled. A retry only happens before any text or tool
call reached the transcript; later failures end the run instead of duplicating
output.

Compaction keeps a verbatim tail bounded by `--keep-recent-tokens` (default 20k)
and never shorter than `--keep-recent` whole messages (default 2), so a tool call
and its results are never split. Threshold, context-overflow and
`stop_reason=length` each trigger one pass; a guard keeps a fresh summary from
re-compacting on the next turn. Summary output budget scales at roughly one
token per six discarded tokens, clamped to 4k-8k, and can be fixed with
`--compact-summary-tokens`; a summary cut off by the output limit is rejected
and the deterministic fallback is used instead. Summaries are structured
checkpoints (Goal, Constraints & Preferences, Progress, Key Decisions, Critical
Context, Next Steps) that preserve exact file paths and `path:line` references,
working URLs, commands and results, decisions and open work; later compactions
update the previous checkpoint instead of restarting it, and append cumulative
`<read-files>` / `<modified-files>` lists. When a session prompt prefix is
already pinned, compaction replays that same system prompt, tool catalog and
unpruned history prefix and appends the summary instruction, so the provider's
prefix cache serves the discarded history at cached-input rates; cache-relevant
request fields (system, tools, temperature, thinking effort) stay identical to
ordinary turns and only the output limit changes (with extra headroom when
thinking is enabled). If the model calls a tool, returns a truncated reply, or
the full-history request fails, chunked transcript summarization is used
instead. Old tool output is stubbed
to a head plus a `blob://` handle only when no prefix can be replayed (fresh or
resumed session, or nothing compactable), because mutating old messages would
invalidate the cached prefix. `/compact <focus>` summarizes with that focus,
and `/context` reports the last compaction's token reduction.
The body of each model-visible tool result is bounded once by the approximate
token budget `--tool-output-tokens` (default 12000; 4 bytes ≈ 1 token, minimum
256) and a 2000-line backstop. Oversized output keeps its head and tail on line
boundaries with an omitted byte/line-count marker in the middle; tool hints (read paging,
grep/glob/index limit notices) are appended after the cut and are never
truncated. When anything is shortened, the unabridged output is stored as a
`blob://<hash>` handle after the hints, readable with `read blob://<hash>`
(offset/limit paging works). `read` pages files under the same byte budget and
spills its selected window when byte-capped.

Sessions are append-only JSONL with a single-writer lock: a second process on
the same file is refused instead of interleaving records, the log is fsynced at
every turn boundary, and a partially written last line is ignored on load.
A rebuildable `<session>.idx` sidecar caches the entry offsets and session
metadata so resume does not rescan the log; it is validated against file-length
and head/tail fingerprints, catches up appended tails, and falls back to a full
scan (rewriting itself) when missing or stale.
`--continue` opens the newest session of the current directory.

Permission modal keys: ↑/↓ select an action, Enter confirm the selected action
(`Allow once` is preselected), `y` allow once, `a` allow this exact command for the
session, `A` append an exact allow rule to the user permissions file, `n` deny
this call, `Esc` or `Ctrl+C` deny + cancel the run.
`Esc` also
cancels a running turn without an approval prompt.
Session grants are in memory only; `/permissions` lists rules, session grants and
recent auto-review blocks; `/permissions clear` revokes session grants and blocks
but keeps persistent rules.
Four modes: `manual`, `auto`, `yolo`, `plan`. `plan` is the read-only mode:
reads are allowed and the `plan` tool can write `.tcode/plans/plan.md`, while
other writes and exec are denied. `--plan` starts in plan mode; `--yes` starts
in `yolo` mode, which allows every tool call without prompting while deny rules
and the catastrophic guard still block. `--tui` starts in `auto` like Claude
Code; headless `-p` runs stay `manual` unless `--auto` is passed.
`--auto` allows reads, normal in-workspace writes and a narrow set of dev
commands (`cargo test`, `pytest`, `npm test`, `mkdir`, `touch`, safe read-only
shell). Exec calls and protected-path writes the deterministic layer did not
resolve go to a small second model call, the auto reviewer. Auto mode never
opens a permission card: a reviewer deny becomes a tool-result denial with the
reason, and the model is expected to try a safer path and continue. The
reviewer requests a JSON object (`response_format: json_object`); a malformed
reply is retried once with an explicit correction, then denied together with
timeouts and provider errors. Explicit `--ask` rules still prompt.
The reviewer follows Claude Code's auto-mode classifier: only recent user
messages authorize an action (`do it`, `fix it`, and `run the tests` are
directives; questions are not), recent tool calls are
shown for context, and assistant prose/tool output are withheld. Read-only
inspection anywhere, in-workspace edits, builds/tests/linters/formatters,
dependencies declared in a manifest or lockfile, and pushes to the current
repo's branches are allowed. Destructive resets/force pushes, credential
handling, download-and-execute, production deploys, database migrations and
cloud/IAM changes, shared infrastructure, and exfiltration are denied.
Auto mode also appends a system instruction that keeps the model working
instead of stopping to ask "shall I proceed?".
`--no-auto-review` keeps the deterministic fast path and skips the reviewer;
replay/record/mock runs disable it automatically, and unresolved actions are
then denied rather than prompted. `--auto-review-model` defaults to the
session model; `--auto-review-timeout-ms` defaults to 5000 and
`--auto-review-max-calls` defaults to 0 (unlimited; set a positive N to cap
reviewer calls per session). Reviewer tokens appear in `/usage` and count
toward `--max-cost-usd`. Read-only chains (`ls`, `cat`, `find`, `grep`, `git
status/log/diff`, `sed -n`, read-only `xargs`, `cargo ... --check`, with `cd`,
`&&`, `;` and pipes) stay on the deterministic path even outside the
workspace. Credential paths such as `~/.ssh` remain gated, outside
writes/deletes are denied, and `cargo fmt` without `--check` is not
auto-allowed. `--plan` is the read-only mode: reads plus the `plan` tool.
Session grants apply to exact bash commands and to MCP tools
(`tool:mcp__<server>__<tool>`); `/permissions` lists the keys.

Permission rules use a small Claude-style syntax: `Bash(prefix:*)`,
`Bash(git push *)`, `Read(src/*)`, `Write(src/*)`, or a tool name such as
`mcp__echo__say`. Precedence is deny > ask > allow. User rules live in
`$XDG_CONFIG_HOME/tcode/permissions.json` (or `~/.config/tcode/permissions.json`);
project rules live in `.tcode/permissions.json`. Project files may only add
`ask`/`deny`; project `allow` entries are ignored with a warning so a checked-in
repository cannot grant itself permission.

```json
{
  "allow": ["Bash(cargo test:*)", "Write(src/*)"],
  "ask": ["Bash(git push *)"],
  "deny": ["Bash(rm -rf /*)"]
}
```

`--retrieval` registers a default-off BM25 `search` tool over workspace files
(ignore-aware, line snippets). It has no vector embeddings or automatic context
injection; hybrid/vector retrieval stays benchmark-gated and default-off.

Subagent tools are enabled by default; `--no-subagent` disables them for a
session. They share one task registry and concurrency limit (20 concurrent child
runs, matching Claude Code's documented default of at least 20; extra calls
queue and cancellation releases queued waiters):
- `task`: read-only explorer with `read`/`glob`/`grep`/`index`/`search`/
  `web_search`/`webfetch`.
- `worker`: write-capable worker with the read tools plus
  `write`/`edit`. It has no `bash`, `todo`, or nested subagent tools and is a
  `Write`-tier tool: plan mode denies it, manual mode asks once per
  worker, and protected project/build/CI files stay coordinator-only.
- `task_result`: inspect or wait for a subagent by id, returning its findings,
  trailer and (once) background child usage.

Both `task` and `worker` run in the background by default: the call returns a
task id immediately so the coordinator can keep working on other tasks, and the
child report is delivered automatically as an automated event when it finishes
(OpenCode-style `<background-result>` / Claude-style completion notification).
If the coordinator is idle the event wakes it for a new turn; if it is busy the
event queues behind the current turn. Pending reports already delivered at a
turn boundary are batched into one synthetic turn (OpenCode inbox batching, no
artificial debounce timer), so N finished background tasks do not cause N
separate wake turns. Delivery text starts with `[background-task-result]` and
includes the report, summary, trailer and resume hint; the TUI shows it as a
notice rather than a user message. Automatic delivery counts the child's usage
into the session total exactly once (matching Claude's total-cost accounting);
a later `task_result` does not double count it. Pass `background: false` to
wait inline; foreground calls execute concurrently and results return in
source order, and `task_result` with `wait: true` waits inline (suppressing a
duplicate wake-up for that result). They accept optional `model` and `variant`
overrides (otherwise they inherit the session and follow live `/models` and
`/variant` changes). Each child uses its own model's context window and the
normal auto-compaction settings; there is no separate fixed subagent context
cap.

There is no default turn cap. `max_turns` is optional; when set, the final
allowed turn disables tools and asks the child for a text-only summary (like
OpenCode's final step), then marks the result `partial` instead of failing.
Partial and completed runs keep their full child transcript and can be resumed
by calling `task`/`worker` again with `resume: <task_id>` plus the follow-up
`prompt`; the resumed run continues under the same task id with all previous
messages and tool results, and a new prompt resets the turn allowance. Child records and transcripts persist under
`<session>.blobs/subagents/agent-<id>.json`. Resuming a session restores the
`/tasks` history, including tasks that were still queued/running when the
previous process exited: those are loaded as `interrupted` and are **never
restarted automatically**; an interrupted/partial child only runs again when
you explicitly resume it (`/tasks send <id> <message>` or `task`/`worker`
`resume: <task_id>`). This intentionally avoids OpenCode's restart recovery
behavior where unknown background agents keep mutating the repository.
Switching sessions (`/resume`, `/new`, `/fork`, `/undo`, `/retry`, `/leaf`)
cancels in-flight children from the old session, rebases blobs/undo snapshots
to the new session and rebuilds `/tasks` for that session. `/resume` and
`/leaf` reload the session's persisted task list without starting any of them;
`/new`, `/fork`, `/undo` and `/retry` start with a clean task view.

Shared-workspace coordination is optimistic:
- individual writes are serialized per path by the file lock; peer changes
  arrive as `[workspace notice]` messages.
- `worker` accepts `scope` glob patterns (for example `["src/parser/**",
  "tests/parser.rs"]`); writes/edits outside the scope are denied before
  touching disk while reads stay unrestricted.
- A bounded shared activity log tracks reads/writes with line ranges. When
  another agent edits lines you read, a `[workspace notice]` with an overlap
  marker is injected before your next model turn (and shown as a TUI notice);
  non-overlapping changes are noted without claiming overlap.
- Worker writes join the coordinator's undo snapshot, so `/undo` restores every
  file changed in the turn; worker results end with a `files changed:` trailer.

The TUI status bar shows `tasks: N` while background children are active.
`task_result` keeps its inline wait/snapshot semantics, but background reports
are delivered automatically, so the prompt guides the coordinator not to poll
or wait immediately after launching. The TUI shows a live task strip above the
status bar (`tasks: N · Ctrl+B`) with each active child's icon, label, elapsed
time, turn, tokens and current tool; `Ctrl+B` or `/tasks` opens a large
interactive task modal. The list supports ↑/↓ selection, `Enter` for the full
subagent transcript, `a` to include finished tasks, `x`/`s` to stop, `m` to
prefill `/tasks send <id>`, and `Esc` to close; `/tasks all` and `/tasks <id>`
open the corresponding modal directly. The detail modal shows the child prompt,
model, progress, result/trailer/error state and a live, scrollable timeline of
user/assistant messages, tool calls with arguments and outputs, and errors
(↑/↓/PgUp/PgDn, Home/End). `/tasks send <id> <message>` still steers a running
child or resumes a partial/completed/interrupted child in the background with
its saved history, and `/tasks stop <id>` cancels only that task. Interrupted
tasks remain visible in the task list and are marked "not restarted". Headless
print mode keeps the host alive until background children finish and their
wake-up turns complete.

`worker` also supports `isolation: "worktree"`: it runs in a detached temporary
git worktree branched from `HEAD` (under `tcode-worktrees`), leaving the main
checkout untouched. Dirty worktrees stay on disk and the result trailer reports
`worktree:`, `base:` and the changed files for manual integration via git/bash;
clean worktrees are removed automatically. Uncommitted main-checkout changes
are not copied into the worktree.

Bash sandbox is opt-in with `--sandbox`: macOS Seatbelt, Linux bubblewrap or
Landlock (write-confinement, ABI v3+), and Windows Job Object process
containment. The capability probe runs a real sandboxed command; `--sandbox`
requires the backend and fails closed without one. Without the flag, bash runs
unsandboxed and approval is the only gate. Reads stay available and writes are
limited to the workspace, `--add-dir` roots, temp and `/dev`. Network is denied
by default on Seatbelt/bubblewrap; pass `--sandbox-network` to allow it.
Landlock only restricts writes; the Windows backend bounds the process tree but
does not confine filesystem writes or network (file tools still use the path
jail). The statusline shows `sandbox: seatbelt (bash, network denied)`,
`sandbox: bubblewrap (bash, network denied)`, etc.

MCP configs are pinned by SHA-256 (`tcode mcp trust FILE`, `tcode mcp list`,
or `--trust-mcp` on first use/change); stdio MCP servers are wrapped by the same
sandbox when `--sandbox` is active. See [docs/security.md](docs/security.md).

Sessions:

```sh
cargo run -p tcode -- --session ~/tcode/session.jsonl -p "hello"
cargo run -p tcode -- --resume ~/tcode/session.jsonl -p "continue"
cargo run -p tcode -- --fork ~/tcode/session.jsonl --at 2 \
  --session ~/tcode/branch.jsonl -p "try another path"
cargo run -p tcode -- --fork ~/tcode/session.jsonl --entry 2 \
  --session ~/tcode/entry-branch.jsonl -p "fork the exact path"
```

`--at` copies the first N visible messages (message-index fork).
`--entry` follows `id/parent` links and forks the exact root-to-entry path.
Starting the TUI without `--session`/`--resume`/`--fork` creates its default
session file lazily on the first prompt or `/rename`, and `/new` defers the next
session file until the following prompt, so opening and quitting or clearing the
screen without sending a message leaves no session log behind. Empty meta-only
logs are hidden from `/resume` and skipped by `--continue`. Session listing uses
the per-directory append-only `.tcode-session-catalog` plus per-session `.idx`
sidecars to cache title, first user message, message count and update time, so
`/resume` and `--continue` do not rescan session logs just to list them.
Sessions store `id`, `parent` and `leaf` records, plus `prompt_baseline` /
`prompt_sent` records for the cache-stable prompt state. Compactions are written
as a parentless summary message plus a `checkpoint` record that references the kept
tail by entry ID (`kept_from`, `compacted_len`), so kept messages are never
copied or given fresh IDs. Session resume, history paging, leaf switching, tree
inspection and entry forks resolve the active view through checkpoint records;
the old branch and all original entries remain intact.

Inspect and switch branches:

```sh
cargo run -p tcode -- --tree --session ~/tcode/s.jsonl
cargo run -p tcode -- --leaf 1 --session ~/tcode/s.jsonl -p "new branch"
```

`--leaf` writes a new active-leaf record and appends from that entry, creating a
sibling branch. `--tree` prints `id/parent/role/preview`, all leaves and the
active leaf.

Blob maintenance:

```sh
cargo run -p tcode -- --gc --session ~/tcode/session.jsonl
```

Session and blob cleanup across project buckets:

```sh
# Dry run: report old/empty logs, orphan sidecars/blobs/undo snapshots and blobs
cargo run -p tcode -- sessions gc
# Delete candidates and sweep unreferenced blobs from kept sessions
cargo run -p tcode -- sessions gc --apply \
  --max-age-days 30 --empty-age-hours 24 --tmp-age-hours 24
```
`tmp-*` project buckets (smoke/test runs) use the shorter `--tmp-age-hours`
retention. Active sessions locked by another process are skipped.

In the TUI, typing `/` opens the command palette. `/models` selects a model and
then its thinking variant; `/variant` changes only the variant. `/thinking`
toggles the dim reasoning blocks and persists the choice (Ctrl+T does the same),
while `/thinking on|off` toggles model thinking and persists it to the user
config. `/mode` lists/selects approval modes (`manual`, `auto`, `yolo`, `plan`);
Shift+Tab cycles them and both persist the choice to the user config. `--tui`
restores the saved mode (default `auto`); `--plan` starts in plan mode,
`--yes` in yolo mode and `--manual` in manual mode; explicit flags win. The
mode and effective variant are always visible in the status bar (for example
`deepseek-flash:high  ● ready · auto`), followed by the current folder and,
inside a git work tree, the branch as `folder:branch` (`*` marks uncommitted
changes; detached HEAD shows `@<short-sha>`).
`/permissions` lists rules, session grants and recent auto-review blocks;
`/permissions clear` revokes session grants and blocks but keeps persistent
rules. `/usage` shows session input/output/cache totals, cache hit rate, the
per-request recorded cost at each call's peak/off-peak tier, the configured
cost cap and an estimated per-tool
output breakdown for the current transcript (calls, estimated tokens, truncated
and spilled counts); the same modal includes prompt-cache read/write, hit rate,
uncached input and cached-vs-uncached input rates (`/cache` opens it too,
`/cache clear` resets cache diagnostics); `/doctor` shows version, provider,
model, mode, base URL, effective auth source (masked, never the raw key),
config/auth paths, context window and tool output budget; `/context` shows the
context window, last request size, compaction threshold, wall-time cap and
message count, while `/context files` lists the loaded AGENTS.md/CLAUDE.md
files, imports and warnings.
`/toolcalls quiet|full` sets the tool-card density; `/keys` lists global bindings
and `/help` lists local commands grouped by category. `--max-cost-usd` warns at 80% and stops with a budget
error when the estimated session cost reaches the cap; `--max-wall-seconds` does
the same for one run. Cost caps need embedded model pricing (DeepSeek today);
unknown models get a notice and the cost cap is ignored.

Session commands in the TUI:
- `/resume` lists sessions newest-first with title, message count and age
  details. Type to filter by title or first message, navigate with
  arrows/PgUp/PgDn/Home/End, press `Enter` to open, or press `Delete` twice to
  remove the selected session.
- `/new` clears the screen and resets the conversation; the next message
  starts a new session. With an active session it creates a sibling
  `*-new-<timestamp>.jsonl` only when that message is sent.
- `/undo` removes the latest user turn and everything after it, and restores
  the workspace to the checkpoint captured at the start of that turn: files
  modified or deleted by `write`, `edit` or `bash` are restored, newly created
  files and empty directories are removed, and symlinks are restored.
  Gitignored files fall back to `write`/`edit` pre-images. Only the latest 20
  turn checkpoints are kept. With an active session it writes the remaining
  messages to a sibling `*-undo-<timestamp>.jsonl`.
- `/retry` removes the latest turn, restores its workspace checkpoint, and
  reruns its user prompt in a fresh sibling session; the old answer is not
  duplicated in the transcript.
- `/fork` copies the current conversation into a sibling `*-fork-<timestamp>.jsonl`
  session and switches to it; the title gets a `(fork)` suffix.
- `/btw [question]` opens a large side-fork modal that shows the inherited
  conversation above the side turns. The modal loads the recent inherited
  history and pages older messages on demand; the fork gets the current
  conversation as model context and runs with the same model, tools,
  permissions and sandbox, so it can read files/search/run commands without
  adding anything to the main transcript. The fork session records only its
  own turns until promotion or save. `/btw` without a question opens the modal
  composer; `/btw <question>` starts immediately. Follow-up questions continue
  the same fork, `Esc` cancels a running side fork (the main run keeps going),
  `Ctrl+P` promotes the fork into the main conversation (deferred until an
  active main run finishes, materializing the inherited history into the
  promoted session then), and `Ctrl+S` saves the current side fork as a
  standalone sibling `*-btw-*` session — materializing inherited history,
  side turns, blobs and undo turns without switching the main conversation; it
  then appears in `/resume` (also deferred while the main run is active).
  Closing the modal without saving or promoting discards the fork and its
  session files. Nested `task`/`worker` tools are excluded so subagent state
  cannot leak into the main `/tasks` view. Workspace writes or shell side
  effects already made by the fork remain if it is discarded.
- `/tree` prints the active session's id/parent/role/leaf tree.
- `/leaf <entry-id>` switches to that entry and starts a new branch from it.
- `/diff` opens a hunk review palette (`a`/Enter accept, `r` reverse-apply the
  hunk with `git apply --reverse`, Esc close); `/diff raw` prints the previous
  status/stat/diff text summary.
- `/search <query>` (or `Ctrl+F`) searches history, live and pending transcript
  cells, including commands and recent tool output.
- `/goal <objective>` starts an autonomous session goal persisted in the
  session log; the objective is free-form (including multiple lines). Running
  `/goal <objective>` again replaces the goal with a fresh one; session-level
  usage is preserved while goal-local tokens/time/budget reset. `/goal` shows
  the current summary; `/goal pause`, `/goal resume`, `/goal drop` and
  `/goal budget <N|off>` control the lifecycle. While active, tcode keeps
  starting goal turns until the model marks the goal complete or blocked via
  the `goal` tool, the token budget is exhausted, the goal is paused/aborted,
  or the no-progress guard stops the loop. `--goal <objective>` (plus optional
  `--goal-budget <tokens>`) starts a goal from the CLI; goals are paused on
  cold resume and incompatible with plan mode.
- `/plan <task>` enters plan mode, the read-only mode (the `plan` tool writes
  `.tcode/plans/plan.md`); `/plan review` opens the plan review modal (Enter
  approve and seed todos, `a` annotate, `r` refine, `d` discard); `/plan
  approve` restores the previous mode and implements the saved plan, `/plan
  discard` removes it, `/plan off` exits.
- `/skills` lists discovered `SKILL.md` files and `/skill <name> [args]` loads
  one; `/commands` lists custom `.tcode/commands/*.md` commands and `/name
  args` expands them. Hooks, skills, commands and custom `agent_<name>` profiles
  are documented in [docs/extensions.md](docs/extensions.md).
- `/copy` copies the last assistant response to the clipboard; confirmation is a
  two-second toast above the composer, not a transcript line.
- `/resume` opens a model-style picker with the other `.jsonl` sessions in the
  current session's project bucket (or the current directory's bucket when no
  session is active). Each row
  shows the AI-generated session title (or the first user message as fallback)
  and a relative age; file paths are not shown.
- `/rename <title>` stores a title in the session JSONL; it appears in the
  resume picker and `/usage`.
- `/compact` manually compacts the conversation (the manual command is a no-op
  with a "nothing to compact" notice when there are too few messages).
- `/init` asks the model to inspect the repository and create or update the
  effective instruction file in the current directory (`AGENTS.override.md`
  when present, otherwise `AGENTS.md`). It needs write access (`manual`, `auto`
  or `yolo`; not `--plan`).
- `/export [path]` writes a Markdown transcript; the default is
  `tcode-export-<timestamp>.md`.
- `/bg <command>` starts a background shell command (max 8 running jobs; the
  opt-in sandbox wraps it when `--sandbox` is active). `/jobs` lists the running
  jobs, `/jobs all` adds finished ones, `/jobs <id>` shows capped stdout/stderr,
  and `/jobs kill <id>` kills the process group. The status bar shows `jobs: N`
  only while N jobs are still running; finished jobs keep their output readable
  but are pruned to the 8 newest. Jobs are kept across `/new` and `/resume`
  because they are real processes, and are killed when the TUI exits.
- `!<command>` opens an interactive shell modal in the workspace without
  waking the agent and without an approval prompt; the opt-in sandbox wraps it
  like `/bg`. Commands run on a PTY sized to the modal body so prompts that
  need a terminal (`brew update`/`brew upgrade` confirmation, `sudo`/`ssh`
  passwords, `read`) accept keyboard input. Output streams live (ANSI/OSC
  stripped, CRLF normalized) into a scrollback with the command, its output
  and non-zero exit codes; while a command runs, keys go to the child and
  `Esc` cancels the process group, `Ctrl+C` is sent to the child. When idle,
  the modal returns to the command prompt: use `↑/↓` history, `cd` (persists
  across commands in the modal), `clear`/Ctrl+L to clear the scrollback, and
  `exit` to close. `Ctrl+S` shares the last completed command's bounded,
  sanitized result with the model for its next prompt (default is local-only).
  Full-screen terminal applications (`vim`, `htop`) are not supported yet.
  The status bar shows `!<command> · Ns` while it runs, and the initial
  command is recorded in input history for Up-arrow recall.
- `/tasks` lists active subagents with live turn/tool/token progress; `/tasks
  all` adds recent finished tasks (kept up to 16), `/tasks <id>` shows details
  and result, `/tasks send <id> <message>` injects a steering
  message at the child's next turn, and `/tasks stop <id>` cancels
  only that subagent. The status bar shows `tasks: N` while N tasks are active.
- `/usage` opens the session report: usage from assistant and
  tool-result messages including child subagents, cache hit rate and cost,
  estimated tool-output tokens per tool with truncated/spilled counts, plus
  prompt-cache read/write totals, uncached input, cached-vs-uncached input
  rates, cached-input savings versus uncached pricing, the current
  system/tools prefix fingerprint, drift since the previous request, and
  per-turn miss/low-hit diagnostics that label compaction requests and name
  prefix changes such as compaction rewrites or shortened histories (`/cache`
  opens the same modal, `/cache clear` resets diagnostics).
- `/doctor` shows provider/model/mode, sandbox, auto-review, subagent
  availability, base URL, auth source without revealing the key, config/auth
  paths, catalog source/age/cache/errors, logging level/path, context window,
  tool output budget and session.
- `--verbose` (or `--log-level info|debug --log-file FILE`) writes JSONL
  diagnostics; `TCODE_LOG_LEVEL`/`TCODE_LOG_FILE` configure it.
- `/context` shows context window usage, compaction threshold and message count;
  `/context files` lists loaded instruction files, imports and warnings.
Session-changing commands require an idle agent; press `Esc` to cancel an active run first.

## Verify

```sh
cargo fmt --all -- --check
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
./scripts/pty_smoke.sh
./scripts/pty_approval_smoke.sh
./scripts/approval_eval.sh
# optional, network + DEEPSEEK_API_KEY:
# DEEPSEEK_API_KEY=... cargo test -p tcode --test real_reviewer -- --ignored --nocapture
./scripts/pty_auto_smoke.sh
./scripts/pty_guard_smoke.sh
./scripts/pty_diff_smoke.sh
./scripts/pty_spinner_smoke.sh
./scripts/pty_permission_card_smoke.sh
./scripts/eval_smoke.sh
./scripts/eval_tasks.sh deterministic
./scripts/openai_smoke.sh
./scripts/sandbox_smoke.sh
./scripts/large_session_bench.sh
./scripts/bench.sh
```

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
binary-size budget (`scripts/check_binary_size.sh`, 20 MiB). See
[docs/evaluation.md](docs/evaluation.md).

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
50-task eval on every push and pull request alongside fmt, clippy, tests and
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

Benchmark snapshots (2026-12-11): [`bench/`](bench/) — `phase0`,
`phase1a`–`phase1z`, `phase2a`–`phase2i`.

## Layout

```
crates/tcode-core       loop, events, tool/approval contracts, JSONL session
crates/tcode-media      attachment sniffing, image/PDF normalization, clipboard access
crates/tcode-providers  mock, scripted, recorded SSE, OpenAI Chat, OpenRouter catalog, retry policy
crates/tcode-tools tools + path jail + bash risk guard + blob recall + multi-language index
crates/tcode-host       LocalHost session task + prompt queue
crates/tcode-tui        fullscreen TUI, tool cards, approval dialog
crates/tcode-cli        tcode binary (print/JSON/TUI)
scripts/                  PTY smoke, approval smoke, PTY latency, benchmark
eval/tasks/ seed + check + deterministic replay task eval
eval/multi_agent/ real-model parallel/subagent workflow eval scenarios
fixtures/ deterministic provider streams
bench/                    benchmark snapshots (2026-12-11 … 2026-12-14)
```

Agent background jobs: `bash(background: true)` starts a job (sandboxed only
when `--sandbox` is active); `job` lists/inspects jobs, pages output with
`tail` + `offset`, waits on one or more ids (`wait_mode: any|all|first_failure`),
cancels with `action: cancel`, and cleans old finished jobs with `cleanup`.
Finished jobs wake the agent with a `[background-job-result]` synthetic event
unless an inline `job wait` consumes them. The TUI
`/bg` and `/jobs` share the same manager, so user-started and model-started jobs
are visible to both. At most 8 jobs run at once and only running jobs count
against that cap; finished jobs stay readable for `job output` and are pruned to
the 8 newest. The status bar only shows the running count. Jobs are killed when
the app exits.
Web research: built-in `web_search` and `webfetch` tools call the DeepSeek
Search/Fetch APIs (`POST {base}/tools/search` and `POST {base}/tools/fetch`,
default base `https://api.deepseek.com/v1`). Both are Read-tier and use the
`deepseek` credential: `DEEPSEEK_API_KEY`, `tcode auth login deepseek`, or
`TCODE_SEARCH_API_KEY`. Override the key env var with
`TCODE_SEARCH_API_KEY_ENV` and the base URL with `TCODE_SEARCH_BASE_URL`.
`web_search` supports `query` (<=128 chars, `site:`/`lang:`/`after:`/`before:`
operators), `count` (1-50, default 8) and `need_content` (default false).
`webfetch` returns Markdown; without a DeepSeek key it falls back to a direct
HTTP GET with HTML-to-text stripping (2 MiB cap, http/https only). The direct
fetch resolves the host, rejects private/loopback/link-local/reserved
addresses, validates every redirect hop (max 10, http/https, no credentials),
and pins the connection to the resolved IP. Search results and fetched pages
are wrapped in `<untrusted-web-content>` and the model is told to treat them as
untrusted data. MCP servers can still add other search/fetch tools.
MCP: `--mcp-config <file>` loads stdio or Streamable HTTP servers. Their tools are
registered lazily as `mcp__<server>__<tool>`: call `tool_search` to find and expose
the needed tools on the next turn. HTTP servers may return JSON or
`text/event-stream`; `Mcp-Session-Id` and custom headers are forwarded. MCP tools
use Exec approval, have a 60s call timeout and are called serially per server.
```json
{
  "servers": {
    "echo": {"command": "python3", "args": ["fixtures/mcp_echo.py"]},
    "remote": {
      "url": "https://example.test/mcp",
      "headers": {"Authorization": "Bearer ..."}
    }
  }
}
```
MCP OAuth supports discovery, dynamic client registration (DCR), authorization
code + PKCE, device code, refresh tokens, and a 0600 token store at
`~/.config/tcode/oauth.json`. Explicit endpoints are optional:
```json
"oauth": {
  "client_id": "my-client",
  "authorization_url": "https://auth.example/authorize",
  "token_url": "https://auth.example/token",
  "scopes": ["mcp"]
}
```
For discovery, omit endpoints/client_id: a 401 `resource_metadata` header and
well-known protected-resource/authorization-server metadata are followed; DCR is
used when the AS advertises `registration_endpoint`. Device flow can be forced:
```json
"oauth": {"flow": "device", "no_browser": true}
```
The browser/code URL is always printed; `no_browser` skips launching it. For
authorization-code DCR, provide a loopback `redirect_uri` so the registered client
has a callback URI. Anonymous DCR and `client_secret_post` are supported; mTLS and
private_key_jwt are not. `redirect_uri` must be loopback. MCP configs require a
pinned SHA-256 trust record (`tcode mcp trust`, `mcp list`, or `--trust-mcp`);
changed configs are rejected until re-trusted. Stdio servers run under the bash
sandbox when `--sandbox` is active; without a sandbox they run as trusted
processes. Remote URLs/headers are trusted too — do not load untrusted configs.
Lazy MCP tools are intentionally absent from the provider tool list until
`tool_search` activates them; direct calls before activation are rejected.
Activated schemas are appended after the existing tool list so the old schema
prefix stays cache-stable, and they are restored from the session log on resume
so stored tool calls remain valid.

Implemented: 9 core tools + multi-language tree-sitter `index` (Rust/Python/
TypeScript/TSX/JavaScript/Go), parallel read-only batch, approval policy + TUI dialog,
protected writes, path jail, 1-based read offsets with a continue
hint, JSONL session/resume,
multi-turn replay, tree-sitter bash risk review, catastrophic guard, plan mode,
cache-stable tool specs, tree-aware checkpoint compaction, TUI diff cards,
blob recall for oversized tool outputs (`read blob://<hash>`), cache usage status,
entry-ID/parent session tree, active-leaf switching, `--tree` view, message-index
and exact-path forks, deterministic eval smoke, seed/check/replay task-success
harness (50 deterministic tasks across Rust/Python/JS/shell/Make/JSON/TOML/YAML,
plus real-model OpenAI/DeepSeek/OpenRouter modes), deterministic OpenAI-compatible provider
smoke, opt-in OS sandbox for bash (macOS Seatbelt / Linux bubblewrap or
Landlock) with a capability probe and workspace-write confinement, Claude-style
auto mode with a deterministic dev-command allowlist and a prompt-free
classifier for unresolved exec and protected writes, permission rules
(`--allow/--ask/--deny` plus user/project JSON), persistent exact grants,
session command grants, yolo and TUI status, turn-based workspace checkpoints for `write`/`edit`/bash side effects, default-off BM25 workspace search (no vector index),
default-on parallel subagents (`task` explorer, write-capable `worker`, `task_result`; `--no-subagent` disables) with scoped writes, line-overlap workspace notices, optimistic conflict errors, background/steerable tasks, `/tasks`, optional git worktree isolation, per-call model/variant overrides, a shared concurrency cap and coordinator undo snapshots,
`config.toml` defaults with project narrowing, keyring/auto/file/ephemeral credential
store with labeled accounts and `api_key_helper`, online models.dev/OpenRouter catalog
with disk cache, ETag/304 revalidation, hash verification, local overrides and offline
fallback, Anthropic/Gemini/OpenAI Responses providers, hooks with project trust,
`SKILL.md` skills, custom slash commands and subagent profiles, runtime plan mode,
LSP post-edit diagnostics, MCP hash pinning and sandboxed stdio, Windows Job Object
sandbox, bash output minimizers, diff hunk review, transcript search, prompt-cache
drift diagnostics, structured JSONL logging, DeepSeek preset with real-model tool
loop, real TUI streaming, eval v2 metrics, nightly real-model evals, binary-size
gate, 1M-token RSS benchmark, all-tree blob GC, `/usage` and `/context` local commands,
token-budgeted tool results with never-cut paging/limit trailers and automatic blob spill.
Next: hybrid/vector retrieval only if benchmark clears the plan thresholds.
