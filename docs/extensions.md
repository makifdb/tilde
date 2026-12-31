# Extensions

## Skills (`SKILL.md`)

Skills are Markdown instruction files discovered from project and user
directories:

- `.tcode/skills/<name>/SKILL.md`
- `.claude/skills/<name>/SKILL.md`
- `.agents/skills/<name>/SKILL.md`
- `$XDG_CONFIG_HOME/tcode/skills/<name>/SKILL.md`
- `~/.claude/skills/<name>/SKILL.md`, `~/.agents/skills/<name>/SKILL.md`

Frontmatter is a `key: value` block between `---` lines; supported keys are
`name` and `description`. Project skills shadow same-named user skills.

```markdown
---
name: review
description: Review a diff for bugs
---
Inspect the changed files and report concrete defects with file:line references.
```

The system prompt lists available skills in an `<available_skills>` XML block.
The model loads one with the `skill` tool; the loaded prompt includes the
skill's directory so relative references resolve correctly. In the TUI,
`/skills` lists them and `/skill review src/lib.rs` submits the skill body with
arguments as a prompt.

## Custom slash commands

Markdown files in `.tcode/commands/`, `$XDG_CONFIG_HOME/tcode/commands/` or
`~/.claude/commands/` become `/name` commands. Frontmatter supports `name` and
`description`. Placeholders: `$ARGUMENTS`, `$@`, `$1`..`$9`.

```markdown
---
description: Fix one issue and summarize it
---
Fix issue $1. Read the relevant files first. Arguments: $ARGUMENTS
```

Use `/commands` to list them. Built-in commands take precedence, except that a
custom `review` replaces the built-in `/review`; unknown
`/name args` invokes the matching custom command.

## Custom subagent profiles

Markdown files in `.tcode/agents/`, `$XDG_CONFIG_HOME/tcode/agents/` or
`~/.claude/agents/` define `agent_<name>` tools:

```markdown
---
name: tester
description: Runs tests and fixes failures
tools: read, glob, grep, edit, bash
model: deepseek-flash
variant: high
thinking: on
max_turns: 40
turn_budget: 200
---
You run the test suite and fix failures inside your scope. Report changed files.
```

- `tools` is a comma/space-separated list: `read`, `glob`, `grep`, `index`,
  `search`, `write`, `edit`, `bash`, `skill`, `todo`, `plan`, or `*`.
- Profiles without write/edit/bash are read-only and run with the read-only
  approver; others use the worker boundary (protected paths denied, bash limited
  to safe commands).
- `model`, `variant` and `thinking` set defaults when the tool call does not
  override them.
- `max_turns` is an optional hard turn cap (the final turn is a text-only
  summary) and `turn_budget` is the soft budget (default 200 requests: wrap-up
  prompt at the budget, forced partial summary at 1.5×; `0` disables it).

A built-in `reviewer` profile (`read`, `glob`, `grep`, `index`, `bash`) backs
`/review` and is available to the model as `agent_reviewer`. A profile of your
own named `reviewer` replaces it, for example to set a different model or add
project rules; keep `bash` in its tools so it can read the diff.

The built-in `worker` also has `bash` for safe build/test/lint commands and is
sandboxed when `--sandbox` is active. Both `task` and `worker` remain available
unless `--no-subagent` is passed.

## Runtime plan mode (read-only mode)

`plan` is the read-only approval mode: read tools and the `plan` tool are
allowed; all other writes and exec are denied. `/plan <task>` switches to
`plan` mode, sends the planning instruction and lets the model write
`.tcode/plans/plan.md` through the `plan` tool.

- `/plan` — status and usage.
- `/plan approve` — reads the saved plan, restores the previous mode and starts
  implementation with the approved plan.
- `/plan discard` — removes the plan file and exits plan mode.
- `/plan off` — exits plan mode without touching the file.
- `/mode` or Shift+Tab cycles `manual → auto → yolo → plan → manual`.

Headless `--plan -p ...` starts in plan mode and allows only read tools plus the
`plan` tool.

## TUI review, search, cache and logs

- `/diff` opens a hunk review palette (`Enter`/`a` stage the hunk with
  `git apply --cached`, `r` reverse-apply the hunk with `git apply --reverse`,
  `Esc` close). `/diff raw` prints the previous text summary.
- `/search <query>` and `Ctrl+F` search history, live and pending transcript
  cells. Recent tool outputs and commands are included.
- `/cache` shows cache hit rates, prefix fingerprints, drift detection and the
  latest request diagnostics inside the `/usage` modal; `/cache clear` resets
  the diagnostics.
- `/doctor` shows logging state; `--verbose` writes JSONL logs.
- `bash` output is minimized per command (cargo, git status, pytest, go test,
  JS test runners) and the raw output is spilled to a `blob://` handle when
  minimized.

## Edit and diagnostics

`edit` matches exact text first, then whole lines ignoring trailing whitespace,
then whole lines ignoring leading/trailing indentation; ambiguous matches list
line numbers and missing text shows the closest region. After `write`/`edit`,
configured `[lsp.<name>]` servers append diagnostics to the tool result.

## Web research

Built-in `web_search` and `webfetch` are Read-tier tools.

`web_search` walks an ordered provider chain and returns the first successful
provider's results. The default chain tries keyless providers first
(`parallel`, `exa`, `firecrawl`), then a configured SearXNG endpoint, then the
DeepSeek Search API (`POST {base}/tools/search`, default base
`https://api.deepseek.com/v1`). Keyless providers call their hosted MCP or
public search endpoints without a credential; set `EXA_API_KEY`,
`PARALLEL_API_KEY` or `FIRECRAWL_API_KEY` to use configured credentials. Set
`TCODE_SEARCH_KEYLESS=0` to skip keyless providers.

Provider selection is controlled by `[web.search]` in the user config:

```toml
[web.search]
provider = "auto"   # auto | parallel | exa | firecrawl | searxng | deepseek
providers = ["parallel", "exa", "firecrawl", "searxng", "deepseek"]
keyless = true
timeout_secs = 15
max_results = 8

[web.fetch]
backend = "direct"  # direct | deepseek | firecrawl
timeout_secs = 45
```

A named provider does not fail over; `auto` advances to the next available
provider on errors. Rate-limited providers cool down for `Retry-After` (or 60s),
quota/auth failures for 15 minutes, and other failures for 60s. Env overrides:
`TCODE_SEARCH_PROVIDER`, `TCODE_SEARCH_PROVIDERS`, `TCODE_SEARCH_KEYLESS`,
`TCODE_SEARCH_TIMEOUT_SECS`, `TCODE_WEB_FETCH_BACKEND`,
`TCODE_WEB_FETCH_TIMEOUT_SECS`. The DeepSeek adapter uses the `deepseek`
credential: `DEEPSEEK_API_KEY`, `tcode auth login deepseek`, or
`TCODE_SEARCH_API_KEY`; override the key env var with
`TCODE_SEARCH_API_KEY_ENV` and the base URL with `TCODE_SEARCH_BASE_URL`.

`web_search` supports `query` (<=128 chars, `site:`/`lang:`/`after:`/`before:`
operators), `count` (1-50, default 8) and `need_content` (default false).
`webfetch` uses a direct HTTP GET by default and strips HTML to text (2 MiB cap,
http/https only). The direct fetch resolves the host, rejects
private/loopback/link-local/reserved addresses, validates every redirect hop
(max 10, http/https, no credentials), and pins the connection to the resolved
IP. Optional `deepseek` and `firecrawl` fetch backends are tried first and fall
back to the direct GET when they have no key or fail. Search results and
fetched pages are wrapped in `<untrusted-web-content>` and the model is told to
treat them as untrusted data. MCP servers can still add other search/fetch
tools.

## MCP servers

MCP servers load from three places: the user config
`$XDG_CONFIG_HOME/tcode/mcp.json` (trusted as your own config), `.mcp.json` in
the working directory (trust-gated like any project file; untrusted configs are
listed by `/mcp` but not connected), and an explicit `--mcp-config <file>`. All
three use the same JSON shape. Their tools are registered lazily as
`mcp__<server>__<tool>`: call `tool_search` to find and expose the needed tools;
matching tools become callable immediately, including sibling calls in the same
assistant message. HTTP servers may return JSON or `text/event-stream`;
`Mcp-Session-Id` and custom headers are forwarded. MCP tools use Exec approval,
have a 60s call timeout and are called serially per server. MCP tool results
with `image` content blocks (or embedded image resources) are normalized into
model attachments, so screenshot/browser MCP servers work with vision models.
Inside the TUI, `/mcp` lists servers, trust/OAuth status and tools, `/mcp
<name>` shows one server, `/mcp reconnect [name]` reconnects connected servers,
and `/mcp trust <path>` pins a config file (`tcode mcp trust|list` does the same
from the CLI).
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
pinned SHA-256 trust record (`tcode mcp trust`, `mcp list`, `--trust-mcp`, or
`/mcp trust`); changed project configs are rejected until re-trusted, while the
user-level `mcp.json` is trusted by ownership. Stdio servers run under the bash
sandbox when `--sandbox` is active; without a sandbox they run as trusted
processes. Remote URLs/headers are trusted too — do not load untrusted configs.
Lazy MCP tools are intentionally absent from the provider tool list until
`tool_search` activates them; direct calls before activation are rejected
unless a `tool_search` call in the same batch activates them first.
Activated schemas are appended after the existing tool list so the old schema
prefix stays cache-stable, and they are restored from the session log on resume
so stored tool calls remain valid.
