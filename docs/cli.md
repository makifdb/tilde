# CLI and runtime reference

Command-line recipes and the runtime behaviour behind them.

## Recipes

```sh
# Update the binary from the latest GitHub release (checksum verified)
tilde update
tilde update --check

# Deterministic mock provider (default)
tilde -p "hello"

# Recorded SSE replay
tilde --replay fixtures/mock-stream.jsonl -p "hello"

# Fullscreen TUI (bare `tilde` in an interactive terminal does the same);
# auto mode by default, no permission cards;
# wheel/PageUp scroll, drag to select+copy
tilde --tui
tilde --tui --provider deepseek --variant max

# Plan flag: inspect and plan; writes/exec are denied
tilde --plan -p "plan the refactor"

# Built-in base system prompt is always sent; --system replaces the base
# (tool guidelines, environment, context, skills, model and mode still append).
# Project context is on by default: $XDG_CONFIG_HOME/tilde/AGENTS.md
# (or ~/.config/tilde/AGENTS.md), falling back to ~/.claude/CLAUDE.md,
# then AGENTS.override.md > AGENTS.md > CLAUDE.md from the project boundary
# (nearest .git or home) down to cwd.
# @path imports expand up to 5 hops; nested files load on first access and
# edited files reload at turn boundaries.
tilde --tui

# Disable all context files for headless/wrapper runs:
tilde --no-project-context -p "hello"

# TUI with tools via recorded multi-turn stream
tilde --tui --replay fixtures/mock-write-stream.jsonl

# Auto mode: deterministic fast path + reviewer; denials continue without a prompt
tilde --tui --auto

# Fast deterministic auto, no reviewer calls; unresolved actions are denied
tilde --tui --auto --no-auto-review

# Auto-write but prompt for every exec (former accept-edits behavior)
tilde --tui --auto --ask 'Bash(*)'

# Rules are evaluated before the mode: deny > ask > allow
tilde --tui --auto \
  --allow 'Bash(cargo test:*)' --ask 'Bash(git push:*)' --deny 'Bash(rm -rf /*)'

# OS sandbox for bash is opt-in (default off)
tilde --tui --sandbox   # require a backend; fail closed

# Default-off BM25 workspace search tool (no vector index)
tilde --retrieval -p "find the cache stats formatter"

# Parallel subagents are on by default: `task` explorer + `worker` + `task_result`
tilde -p "review the error handling in this crate"
# Disable subagent tools for a session:
tilde --no-subagent -p "review the error handling in this crate"
# stdio MCP server; discovered tools are named mcp__<server>__<tool>
tilde --mcp-config fixtures/mcp-echo.json -p "use the echo tool"

# Headless tools: default print mode denies tools. Opt in explicitly.
tilde --replay fixtures/mock-tool-stream.jsonl --yes -p "run"
tilde --provider openai --model gpt-4o-mini --auto --ask 'Bash(*)' -p "edit this repo"
tilde --provider openai --model gpt-4o-mini --plan -p "inspect this repo"

# Attach an image or PDF to a print-mode prompt (repeatable)
tilde --attach shot.png -p "describe the UI in this screenshot"
tilde --attach spec.pdf -p "summarize this document"

# Real OpenAI-compatible provider
OPENAI_API_KEY=... tilde --provider openai --model gpt-4o-mini -p "hello"

# DeepSeek preset (DEEPSEEK_API_KEY is read from the environment)
DEEPSEEK_API_KEY=... tilde --provider deepseek --model deepseek-flash -p "hello"

# OpenRouter preset (any of its models; the catalog is fetched, not embedded)
OPENROUTER_API_KEY=... tilde --provider openrouter \
  --model anthropic/claude-sonnet-4.5 -p "hello"

# Fireworks Nexus preset (defaults to auto; try glm-latest or kimi-latest)
FIREWORKS_API_KEY=fw_... tilde --provider fireworks -p "hello"
FIREWORKS_API_KEY=fw_... tilde --provider fireworks --list-models

# OpenRouter catalog: context, tool/vision support and per-1M prices
OPENROUTER_API_KEY=... tilde --provider openrouter --list-models

# Long-session context compaction
# (default: model catalog window, 200k when unknown; 20k-token tail, at least 2
# whole messages kept, summary budget scaled from discarded history to 4k-8k
# output tokens)
tilde --context-window 128000 \
  --keep-recent-tokens 12000 --keep-recent 2 -p "..."
# Fixed summary budget instead of the scaled default
tilde --compact-summary-tokens 6000 -p "..."

# Model-visible tool-result budget (approx. tokens; 4 bytes ≈ 1 token)
tilde --tool-output-tokens 8000 -p "..."

# Budgets: estimated session cost and per-run wall clock
tilde --max-cost-usd 0.50 --max-wall-seconds 300 -p "..."

# Model catalog: context, tool/vision support and official pricing (no key)
tilde --provider deepseek --list-models
```

## System prompt

Every session sends a built-in base system prompt covering the harness contract,
editing rules, planning and verification discipline, and reporting style.
`--system TEXT` replaces that base. Without the flag, `.tilde/SYSTEM.md` in
the working directory is used, then `$XDG_CONFIG_HOME/tilde/SYSTEM.md`, then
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

## Retries and timeouts

Transport failures are classified instead of surfaced as strings. A connect
error, a 429 or a 5xx is retried by the provider (3 attempts, 400 ms → 800 ms
exponential backoff with ±10% jitter) and by the agent turn loop (2 more
attempts when nothing was streamed yet), so a turn makes at most 3 stream
attempts. `Retry-After` is honored but capped at 60 s and never exceeds the
attempt budget. A 400/401/404 fails immediately with the status, the response
body (bounded to 64 KiB) and one next step (`check the API key ...`,
`check --model and --base-url`). Requests time out after 30 s waiting for
headers, and a stream that delivers no bytes for 120 s fails as stalled. A retry
only happens before any text or tool call reached the transcript; later
failures end the run instead of duplicating output.

## Compaction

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
working URLs, commands and results, decisions and open work; when the cut
splits an in-progress turn, the history summary is combined with a dedicated
turn-prefix checkpoint (`Original Request`, `Progress So Far`, `Context Needed
to Continue`) so the kept tail can continue the turn without repeating work.
Later compactions update the previous checkpoint instead of restarting it, and
append cumulative `<read-files>` / `<modified-files>` lists. `[compaction]` in
the user config can route summaries through a separate `model` on the active
provider and override the compaction `threshold` globally or per model/glob via
`model_thresholds`. When a session prompt prefix is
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
invalidate the cached prefix. Near the threshold (65% of the trigger),
automatic compaction prepares the summary in the background; it is applied
only when the trigger fires or an idle host loop completes it, and is
discarded if the summarized prefix changed or the kept tail grew past the
threshold while it ran. `/compact <focus>` summarizes with that focus, and
`/context` reports the last compaction's token reduction.

## Tool output budget

The body of each model-visible tool result is bounded once by the approximate
token budget `--tool-output-tokens` (default 12000; 4 bytes ≈ 1 token, minimum
256) and a 2000-line backstop. Oversized output keeps its head and tail on line
boundaries with an omitted byte/line-count marker in the middle; tool hints (read paging,
grep/glob/index limit notices) are appended after the cut and are never
truncated. When anything is shortened, the unabridged output is stored as a
`blob://<hash>` handle after the hints, readable with `read blob://<hash>`
(offset/limit paging works). `read` pages files under the same byte budget and
spills its selected window when byte-capped.

## Session files

Sessions are append-only JSONL with a single-writer lock: a second process on
the same file is refused instead of interleaving records, the log is fsynced at
every turn boundary, and a partially written last line is truncated and saved to
`<session>.jsonl.bak` (a recovery notice is shown on open). A complete line that
cannot be parsed (corrupt JSON, a non-UTF-8 line, or an unknown record type from
a newer release) is skipped instead of truncating the log, and its raw bytes are
saved to `<session>.corrupt.jsonl`.
A rebuildable `<session>.idx` sidecar caches the entry offsets and session
metadata so resume does not rescan the log; it is validated against file-length
and head/tail fingerprints, catches up appended tails, and falls back to a full
scan (rewriting itself) when missing or stale. Metadata updates mark the sidecar
stale and flush it on the next `sync()` or structural switch instead of
rewriting it on every todo/usage update.
`--continue` opens the newest session of the current directory.

```sh
tilde --session ~/tilde/session.jsonl -p "hello"
tilde --resume ~/tilde/session.jsonl -p "continue"
tilde --fork ~/tilde/session.jsonl --at 2 \
  --session ~/tilde/branch.jsonl -p "try another path"
tilde --fork ~/tilde/session.jsonl --entry 2 \
  --session ~/tilde/entry-branch.jsonl -p "fork the exact path"
```

`--at` copies the first N visible messages (message-index fork).
`--entry` follows `id/parent` links and forks the exact root-to-entry path.
Starting the TUI without `--session`/`--resume`/`--fork` creates its default
session file lazily on the first prompt or `/rename`, and `/new` defers the next
session file until the following prompt, so opening and quitting or clearing the
screen without sending a message leaves no session log behind. Empty meta-only
logs are hidden from `/resume` and skipped by `--continue`. Session listing uses
the per-directory append-only `.tilde-session-catalog` plus per-session `.idx`
sidecars to cache title, first user message, message count and update time, so
`/resume` and `--continue` do not rescan session logs just to list them.
Sessions store `id`, `parent` and `leaf` records, plus `prompt_baseline` /
`prompt_sent` records for the cache-stable prompt state. Compactions are written
as a parentless summary message plus a `checkpoint` record that references the kept
tail by entry ID (`kept_from`, `compacted_len`), so kept messages are never
copied or given fresh IDs. Session resume, history paging, leaf switching, tree
inspection and entry forks resolve the active view through checkpoint records;
the old branch and all original entries remain intact. `/undo` and `/retry` move
the active leaf backward in the same log (including an explicit empty-leaf
reset) instead of copying the transcript into a sibling session file. Image and
file attachments larger than 1 KB base64 are stored as content-addressed files
under `<session>.blobs/` and referenced as `blob://<hash>` in the JSONL (raw
bytes, deduplicated by BLAKE3); they are hydrated transparently on load, the
same blobs are copied on forks, and blob GC keeps anything referenced by an
attachment. Older logs with inline base64 attachments still load unchanged.

## Branches

Inspect and switch branches:

```sh
tilde --tree --session ~/tilde/s.jsonl
tilde --leaf 1 --session ~/tilde/s.jsonl -p "new branch"
```

`--leaf` writes a new active-leaf record and appends from that entry, creating a
sibling branch. `--tree` prints `id/parent/role/preview`, all leaves and the
active leaf.

## Cleanup

Blob maintenance:

```sh
tilde --gc --session ~/tilde/session.jsonl
```

Session and blob cleanup across project buckets:

```sh
# Dry run: report old/empty logs, orphan sidecars/blobs/undo snapshots and blobs
tilde sessions gc
# Delete candidates and sweep unreferenced blobs from kept sessions
tilde sessions gc --apply \
  --max-age-days 30 --empty-age-hours 24 --tmp-age-hours 24
```
`tmp-*` project buckets (smoke/test runs) use the shorter `--tmp-age-hours`
retention. Active sessions locked by another process are skipped.

## Workspace search

`--retrieval` registers a default-off BM25 `search` tool over workspace files
(ignore-aware, line snippets). It has no vector embeddings or automatic context
injection; hybrid/vector retrieval stays benchmark-gated and default-off.
