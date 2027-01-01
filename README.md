# tilde

A small, safe coding agent for your terminal, written in Rust.

[![CI](https://github.com/makifdb/tilde/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/makifdb/tilde/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/makifdb/tilde?display_name=tag&sort=semver)](https://github.com/makifdb/tilde/releases/latest)
[![Rust 1.90+](https://img.shields.io/badge/rust-1.90%2B-orange)](Cargo.toml)
[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue)](LICENSE-MIT)

<p align="center">
  <img src="docs/assets/tui.png" alt="tilde TUI" width="840">
</p>

## Why tilde

- **One Rust binary.** No Node or Python runtime to install or keep updated;
  Linux, macOS and Windows builds ship from GitHub Releases.
- **Explicit approvals, defense in depth.** Four modes (`manual`, `auto`,
  `yolo` and read-only `plan`), allow/ask/deny rules that hold in every mode,
  and an opt-in OS bash sandbox (Seatbelt on macOS, bubblewrap/Landlock on
  Linux, Job Object containment on Windows).
- **Background subagents that deliver their results.** Explorers and workers
  run in parallel with write scopes, optional git worktree isolation and
  results that wake the parent agent when they finish.
- **Sessions you can inspect and rewind.** JSONL logs with resume, fork
  branches, `/undo` snapshots, side questions (`/btw`), autonomous goals and
  cache-preserving compaction.
- **Any model, including none.** DeepSeek, OpenAI (Chat and Responses),
  Anthropic, Gemini, OpenRouter, OpenGateway, FlyRouter, OpenCode, Fireworks
  and any OpenAI-compatible endpoint; a live model catalog; a mock provider
  drives the TUI, tests and evals without an API key.
- **Tested in the open.** The repository ships 1,100+ tests, a 50-task
  deterministic eval suite (`eval/tasks`) and PTY smoke tests for the TUI.
- **Extensible.** MCP servers (stdio and HTTP), skills, custom commands,
  subagent profiles, hooks, LSP diagnostics and a tree-sitter code index.

> [!NOTE]
> `tilde` is at **0.2.1** and under active development; flags and configuration
> may change between minor releases. See [CHANGELOG.md](CHANGELOG.md).

## Install

**Homebrew (macOS and Linux):**

```sh
brew install makifdb/tap/tilde
```

**macOS and Linux:**

```sh
curl -fsSL https://raw.githubusercontent.com/makifdb/tilde/main/scripts/install.sh | sh
```

**Windows (PowerShell):**

```powershell
irm https://raw.githubusercontent.com/makifdb/tilde/main/scripts/install.ps1 | iex
```

The installers verify the release archive against its published SHA-256
checksum and install to `~/.local/bin` (`%USERPROFILE%\.local\bin` on Windows).
Set `TILDE_VERSION`, `TILDE_REPO` or `TILDE_BIN_DIR` to override the release,
repository or install directory.

**Updating:**

```sh
tilde update           # download, verify and install the latest release
tilde update --check   # only report whether a newer release exists
```

Re-running the install script also updates in place, and Homebrew installs
update with `brew upgrade tilde`. Inside the TUI, `/update` installs the latest
release and restarts into it while resuming the current session. On startup
`tilde` checks GitHub for a newer
release at most once a day and prints a one-line notice when one exists; set
`TILDE_NO_UPDATE_CHECK=1` to disable that check.

Prefer a manual download? Every [release](https://github.com/makifdb/tilde/releases/latest)
ships archives with `.sha256` sidecars:

| Platform | Archive |
| --- | --- |
| macOS (Apple Silicon) | `tilde-<version>-aarch64-apple-darwin.tar.gz` |
| macOS (Intel) | `tilde-<version>-x86_64-apple-darwin.tar.gz` |
| Linux (x86_64) | `tilde-<version>-x86_64-unknown-linux-gnu.tar.gz` |
| Windows (x86_64) | `tilde-<version>-x86_64-pc-windows-msvc.zip` |

From a checkout (Rust 1.90 or newer):

```sh
cargo build --release -p tilde     # target/release/tilde
./scripts/install_tilde.sh         # local dev install with a launcher
```

## Quick start

```sh
tilde auth login deepseek          # stores the key in the OS keyring when available
# or: export DEEPSEEK_API_KEY=...
tilde                              # opens the TUI in the current directory
```

Print mode and other entry points:

```sh
tilde -p "Fix the failing test" --auto
tilde --plan -p "plan the refactor"            # read-only
tilde --provider openai --model gpt-4o-mini -p "Explain src/main.rs"
tilde --list-models
```

No API key handy? The mock provider drives the TUI, tests and demos offline:

```sh
tilde --provider mock -p "hello"
tilde --provider mock              # interactive TUI against the mock model
```

In the TUI, `/` opens the command palette, `@` inserts a workspace file,
`Shift+Tab` cycles the approval mode, and `/keys` and `/help` list the rest.

## Features

- **Tools:** read, write, edit, grep, glob, bash, a tree-sitter code index, web
  search and fetch, background jobs, and MCP servers over stdio or HTTP.
- **Approval modes:** `manual`, `auto` (safe allowlist plus a reviewer model),
  `yolo` and read-only `plan`, with allow/ask/deny rules and an optional OS
  sandbox for bash.
- **Sessions:** resumable, forkable JSONL logs with undo, branch switching,
  side questions (`/btw`), autonomous goals and cache-preserving compaction.
- **Subagents:** parallel background explorers and workers with write scopes and
  optional git worktree isolation.
- **Extensions:** skills, custom commands, subagent profiles, hooks and LSP
  diagnostics.

## Documentation

| Document | Contents |
| --- | --- |
| [Getting started](docs/getting-started.md) | install, first run, print mode, sessions |
| [TUI reference](docs/tui.md) | screen, keys, model picker, slash commands |
| [CLI and runtime reference](docs/cli.md) | recipes, sessions, compaction, retries |
| [Configuration](docs/configuration.md) | files, precedence, environment, hooks |
| [Providers and model catalog](docs/providers.md) | provider setup and catalog overrides |
| [Security and approvals](docs/security.md) | modes, rules, sandbox, MCP trust |
| [Subagents and background jobs](docs/subagents.md) | task tools, budgets, worktrees |
| [Extensions](docs/extensions.md) | skills, commands, profiles, web tools, MCP |
| [Evaluation and CI](docs/evaluation.md) | eval suites, gates, benchmarks |
| [Architecture](docs/architecture.md) | workspace crates and data flow |

## Security and privacy

- Credentials live in the OS keyring when available, otherwise in
  `$XDG_CONFIG_HOME/tilde/auth.json` (fallback `~/.config/tilde/auth.json`,
  mode `0600`). See [docs/security.md](docs/security.md).
- Sessions and blobs are stored under `$XDG_DATA_HOME/tilde/sessions/`
  (fallback `~/.local/share/tilde/sessions/`; override with
  `TILDE_SESSION_DIR`).
- There is no telemetry. `tilde` only talks to the provider endpoints you
  configure and the model catalog at `models.dev` (disable with `--offline`).
- Report vulnerabilities privately as described in [SECURITY.md](SECURITY.md).

## Development

Contributions are welcome — read [CONTRIBUTING.md](CONTRIBUTING.md) and
[AGENTS.md](AGENTS.md) (workspace map and conventions) first.

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release -p tilde
./scripts/eval_tasks.sh deterministic
```

The deterministic eval suite needs Python 3.11+ (for `tomllib`). The other
local checks (smoke scripts, benchmarks, PTY smoke tests and the
`real_reviewer` test) are listed in [CONTRIBUTING.md](CONTRIBUTING.md) and
[docs/evaluation.md](docs/evaluation.md).

## License

MIT OR Apache-2.0 ([`LICENSE-MIT`](LICENSE-MIT),
[`LICENSE-APACHE`](LICENSE-APACHE)).
