# Security and trust boundaries

## Credentials

- `auth_store = "auto"` uses the OS credential store when available (macOS
  Keychain via `security`, Linux Secret Service via `secret-tool`) and falls
  back to `auth.json` (directory 0700, file 0600, atomic temp+fsync+rename,
  symlink refusal).
- `keyring` fails closed when the OS store is unavailable; `file` uses
  `auth.json` only; `ephemeral` keeps keys in memory.
- `api_key_helper` stdout is validated as a single token, has a 10-second
  timeout and is never included in error logs.
- `/auth`, `/doctor` and `/model` surfaces mask keys (`••••1234`).
- Model-invoked child processes (`bash`, background jobs, stdio MCP servers)
  do not inherit the built-in provider/search API key environment variables; a
  stdio MCP server's explicit `env` entries still apply.
- Session directories, logs, sidecar indexes, catalogs and forked blobs are
  created and tightened owner-only (0700 dirs, 0600 files).
- A session log ending in a malformed, unterminated or non-UTF-8 record is
  truncated at the last intact record; the removed tail is saved to
  `<session>.jsonl.bak` (0600) and a recovery notice is shown on open.

## Approval and sandbox

Modes: `manual` (prompt), `auto` (deterministic safe allowlist + reviewer),
`yolo` (allow everything without prompting; deny rules and catastrophic
commands still block), and `plan` (the read-only mode: reads plus the `plan`
tool under `.tcode/plans/`). `--yes` starts in yolo mode.

`--sandbox` enables the OS bash sandbox:

- macOS: Seatbelt (`sandbox-exec`) workspace-write profile, **network denied by default**.
- Linux: bubblewrap (if available; `--unshare-all`) or Landlock (write-only restriction).
- Windows: Job Object process containment via hidden `__tcode_winjob__` helper. This bounds the process tree and kills it on helper exit; **it does not confine filesystem writes or network** on Windows — `write`/`edit` still use the workspace path jail. The sandbox label and `--sandbox` probe detail state this limitation.
- `--sandbox-network` opts into network access on Seatbelt/bubblewrap.

File tools (`write`/`edit`) canonicalize paths, enforce workspace roots
(`--add-dir`) and per-subagent write scopes, snapshot pre-images for `/undo`,
and protect agent/build/CI paths (`AGENTS.md`, `package.json`, `Cargo.toml`,
`.github/workflows/`, `.tcode/`, etc.) from auto approval. Each user turn
also captures a gitignore-respecting workspace checkpoint (files, symlinks and
directories, excluding `.git`/`.hg`/`.svn`) under the owner-only session undo
root, so `/undo` and `/retry` restore bash side effects too; ignored files and
workspaces over the size limits use the `write`/`edit` pre-images only.

Worker subagents may use `bash` only for commands accepted by the
deterministic safe-command allowlist; risky commands are denied.

Auto mode's read-only fast path only covers fixed read-only commands parsed
with bash word splitting. `sed`, `xargs`, git pager options (`-O`,
`--open-files-in-pager`) and `cd` outside the workspace are never auto-approved;
path checks normalize `.`/`..`, `~` and duplicate slashes before matching
sensitive fragments, and legacy `cat ...` approvals are not auto-allowed.

## MCP trust

MCP configs must be pinned by SHA-256 before servers connect. First use or a
changed config fails with an actionable error unless explicitly trusted:

```sh
tcode mcp trust path/to/mcp.json
tcode mcp list
tcode --mcp-config path/to/mcp.json --trust-mcp ...
```

Pins live in `$XDG_CONFIG_HOME/tcode/mcp-trust.json` (or
`TCODE_MCP_TRUST_FILE`). When `--sandbox` is active, stdio MCP servers are
launched through the same sandbox wrapper. MCP tools are lazy, `Exec` tier and
require approval outside yolo mode (`--yes`).

## Hooks and project files

Hooks execute shell commands and therefore follow the same trust rule as MCP:
user config hooks are trusted; project `.tcode/config.toml` hooks are ignored
with a warning unless `trust_project_hooks = true` in user config or
`--trust-project-hooks` is passed. Hook output is bounded, timeouts kill the
process, and hook failures are reported as notices.

LSP server definitions are user-config only; project config cannot start
language servers. Skills, custom commands and agent profiles are Markdown data
(no code execution by themselves); custom agents still run through the same
tool registry and approval boundary. Project `.tcode/SYSTEM.md`,
`.tcode/APPEND_SYSTEM.md`, `AGENTS.md` and `CLAUDE.md` are prompt/instruction
data loaded from the workspace; review them before running in an untrusted
checkout.

## Logging

Structured logs are opt-in (`--verbose` or `--log-level`). Records avoid
secrets, are written to a user-only log file and can be redirected with
`--log-file`.
