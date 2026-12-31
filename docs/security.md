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
- The account-scoped Fireworks serverless catalog is the only catalog source
  that sends a key: it goes only to `api.fireworks.ai`, only when a Fireworks
  credential exists, and is redacted from debug output and cache files.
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
tool under `.tilde/plans/`). `--yes` starts in yolo mode. Deny and ask rules
apply in every mode, including `yolo`/`--yes`; a headless run has no prompt, so
an ask rule denies (Claude Code blocks deny rules in every mode, including
`bypassPermissions`, and codex applies `Decision::Forbidden` regardless of the
approval policy).

`--sandbox` enables the OS bash sandbox:

- macOS: Seatbelt (`sandbox-exec`) workspace-write profile, **network denied by default**.
- Linux: bubblewrap (if available; `--unshare-all`) or Landlock (write-only restriction).
- Windows: Job Object process containment via hidden `__tilde_winjob__` helper. This bounds the process tree and kills it on helper exit; **it does not confine filesystem writes or network** on Windows — `write`/`edit` still use the workspace path jail. The sandbox label and `--sandbox` probe detail state this limitation.
- `--sandbox-network` opts into network access on Seatbelt/bubblewrap.

File tools (`write`/`edit`) canonicalize paths, enforce workspace roots
(`--add-dir`) and per-subagent write scopes, snapshot pre-images for `/undo`,
and protect repository state and agent configuration from auto approval:
`.git`, `.cargo`, `.tilde`, `.claude`, `.vscode`, `.idea`, `.husky`,
`.devcontainer`, `.yarn`, `.mvn`, `.config/git` and the shell/agent config files
(`.bashrc`, `.zshrc`, `.profile`, `.envrc`, `.npmrc`, `.gitconfig`, `.mcp.json`,
`.claude.json`). That list follows Claude Code's protected paths: project files
such as `AGENTS.md`, `package.json`, `Cargo.toml` or `.github/workflows/` are
ordinary working files in Claude Code, codex, pi, omp and jcode, so they are not
gated here either. Each user turn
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

## Destructive command reflection

A destructive command (`rm`, `find -delete`, `git clean`, `chmod -R`, `dd`,
overwrites) that targets the workspace root, protected metadata or a runtime
expansion the shell cannot resolve is refused until the model re-issues it with a
substantive `justification`. Ordinary workspace files, concrete paths elsewhere
(jcode's `classify_target` returns `Low` for those), project manifests such as
`Cargo.toml`, and variables assigned a scratch path in the same command
(`TMP=$(mktemp -d); ... > "$TMP/a.txt"`) do not need a justification. `git
reset --hard`, `git checkout --` and `git restore` are routine workspace
operations and are not gated; `git clean` still is. Catastrophic commands
(`rm -rf /`, `~`, credential stores, block devices, fork bombs, `sudo reboot`)
are hard-blocked and cannot be unlocked by a justification.

## MCP trust

The user-level `$XDG_CONFIG_HOME/tilde/mcp.json` is trusted as your own config.
Project `.mcp.json` and explicit `--mcp-config` files must be pinned by SHA-256
before servers connect; untrusted project configs are listed by `/mcp` but not
connected. First use or a changed config fails with an actionable error unless
explicitly trusted:

```sh
tilde mcp trust path/to/mcp.json
tilde mcp list
tilde --mcp-config path/to/mcp.json --trust-mcp ...
# or from the TUI:
/mcp trust path/to/mcp.json
```

Pins live in `$XDG_CONFIG_HOME/tilde/mcp-trust.json` (or
`TILDE_MCP_TRUST_FILE`). The config is read once: the hash is verified against
the exact bytes that are then parsed and executed, so a swap between verification
and use cannot run an unverified config. Remote HTTP MCP endpoints must use
HTTPS (loopback HTTP is allowed), URLs must not embed credentials, redirects are
not followed, and response bodies are capped at 8 MiB. When `--sandbox` is
active, stdio MCP servers are launched through the same sandbox wrapper. MCP
tools are lazy, `Exec` tier and require approval outside yolo mode (`--yes`).

## Hooks and project files

Hooks execute shell commands and therefore follow the same trust rule as MCP:
user config hooks are trusted; project `.tilde/config.toml` hooks are ignored
with a warning unless `trust_project_hooks = true` in user config or
`--trust-project-hooks` is passed. Hook output is bounded, timeouts kill the
process, and hook failures are reported as notices.

LSP server definitions are user-config only; project config cannot start
language servers. Skills, custom commands and agent profiles are Markdown data
(no code execution by themselves); custom agents still run through the same
tool registry and approval boundary. Project `.tilde/SYSTEM.md`,
`.tilde/APPEND_SYSTEM.md`, `AGENTS.md` and `CLAUDE.md` are prompt/instruction
data loaded from the workspace; review them before running in an untrusted
checkout.

## Logging

Structured logs are opt-in (`--verbose` or `--log-level`). Records avoid
secrets, are written to a user-only log file and can be redirected with
`--log-file`.

## Permission prompts and auto mode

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
reads are allowed and the `plan` tool can write `.tilde/plans/plan.md`, while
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

## Permission rules

Permission rules use a small Claude-style syntax: `Bash(prefix:*)`,
`Bash(git push *)`, `Read(src/*)`, `Write(src/*)`, or a tool name such as
`mcp__echo__say`. Precedence is deny > ask > allow. User rules live in
`$XDG_CONFIG_HOME/tilde/permissions.json` (or `~/.config/tilde/permissions.json`);
project rules live in `.tilde/permissions.json`. Project files may only add
`ask`/`deny`; project `allow` entries are ignored with a warning so a checked-in
repository cannot grant itself permission.

```json
{
  "allow": ["Bash(cargo test:*)", "Write(src/*)"],
  "ask": ["Bash(git push *)"],
  "deny": ["Bash(rm -rf /*)"]
}
```

Path rules match both the raw spelling and the workspace-relative spelling of an
absolute path, so `Write(src/*)` still denies `/abs/repo/src/main.rs`. Allow
rules never match a launcher (`sudo`, `env`, ...) or an opaque program (`awk`,
`eval`, `xargs`, interpreters with `-c`), because those can run arbitrary
commands.

## Bash sandbox details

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
