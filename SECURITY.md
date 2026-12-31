# Security policy

## Reporting a vulnerability

Report security issues privately through
[GitHub security advisories](https://github.com/makifdb/tcode/security/advisories/new)
or by email to mail@makifdb.com. Include the version (`tcode --version`), a
minimal reproduction and the impact. Do not open a public issue for an
unfixed vulnerability.

## Supported versions

`tcode` is pre-1.0. Security fixes land on `main` and in the latest tagged
release only; older releases are not maintained.

## What counts as a vulnerability

`tcode` is a coding agent: the model picks shell commands and edits, and the
approval layer decides whether they run. The following are in scope:

- a tool call that bypasses deny/ask rules, read-only `plan` mode or the
  catastrophic-command guard (see [docs/security.md](docs/security.md))
- an escape from the bash sandbox (macOS Seatbelt, Linux bubblewrap/Landlock,
  Windows job object) or from the path jail
- reading, writing or exfiltrating credentials: the OS keyring or `auth.json`,
  `api_key_helper` output, or provider keys handed to a child process
- an MCP trust bypass: connecting to an untrusted stdio server or remote
  endpoint without the pinned config hash or `--trust-mcp`
- session data exposure: logs, sidecars, blobs or checkpoints readable by
  other users, or a path traversal out of the session directory
- supply-chain or packaging issues in the released binaries

Out of scope: model output on its own, prompt injection in content the user
asked the agent to read, and clearly labelled opt-ins such as `--yes` (yolo
mode skips approval prompts but keeps deny rules and catastrophic guards) or
`--sandbox-network`.

## Scope of the sandbox guarantee

The OS sandbox is opt-in (`--sandbox`) and confines commands the approval
layer approved. Without it, bash runs with the user's own privileges. A
sandbox escape means a command that the user approved as sandboxed reaches
filesystems or the network the sandbox claims to block.
