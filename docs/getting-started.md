# Getting started

`tcode` is a local coding agent with a fullscreen TUI, print mode, streaming
providers, subagents, approvals and a model catalog.

## Install

Release binary with checksum verification:

```sh
# macOS and Linux
curl -fsSL https://raw.githubusercontent.com/makifdb/tcode/main/scripts/install.sh | sh
```

```powershell
# Windows (PowerShell)
irm https://raw.githubusercontent.com/makifdb/tcode/main/scripts/install.ps1 | iex
```

The installers support Linux x86_64, macOS arm64/x86_64 and Windows x86_64, and
place the binary in `~/.local/bin` (`%USERPROFILE%\.local\bin` on Windows). Set
`TCODE_VERSION`, `TCODE_REPO` or `TCODE_BIN_DIR` to override defaults. Release
archives and `.sha256` sidecars are also on the
[releases page](https://github.com/makifdb/tcode/releases/latest).

From a checkout (Rust 1.90 or newer):

```sh
cargo build --release -p tcode
./target/release/tcode --help
./scripts/install_tcode.sh   # local dev install with a launcher
```

## First run

```sh
# Store an API key (OS keyring when available, auth.json fallback)
tcode auth login deepseek
# or use an environment variable: DEEPSEEK_API_KEY=... tcode

tcode                          # opens the TUI in the current directory
tcode --tui --provider mock    # offline demo against the mock provider
```

In the TUI, `/` opens the command palette. Useful first commands:

- `/models` — choose a model from the active catalog; `/models refresh` fetches it online.
- `/auth` — connect or inspect provider credentials.
- `/mode` — choose `manual`, `auto`, `yolo` or `plan` (`plan` is the read-only mode).
- `/plan <task>` — produce a plan in `.tcode/plans/plan.md`; approve with `/plan approve`.
- `/diff` — review working-tree hunks (`a` stage, `r` revert hunk).
- `/review` — find bugs in uncommitted changes; `/review <branch>` or `/review commit <ref>` for others.
- `/search <query>` or `Ctrl+F` — search the transcript.
- `/doctor` — provider, auth, sandbox, catalog, logging and session diagnostics.
- `/usage` — session tokens, cost and prompt-cache hit rate, prefix fingerprint and drift diagnostics (`/cache` opens the same report, `/cache clear` resets diagnostics).

## Print mode

```sh
tcode -p "Summarize this repository"               # default provider: mock
tcode --provider deepseek --model deepseek-flash -p "Fix the failing test"
tcode --provider openai --model gpt-4o-mini --json -p "List risky files"
```

Approval flags: `--yes` (yolo), `--auto` (reviewer-backed), `--plan`
(read-only). `--allow`, `--ask`, `--deny` accept rules such as
`Bash(cargo test:*)` or `Write(src/*)`.

## Sessions

TUI sessions are saved automatically under the project session directory.
Use `--session FILE`, `--resume FILE`, `--continue`, `--fork`, `--leaf [ENTRY]`
or `--tree` to manage branches. `/undo` restores file snapshots from the last
turn; `/retry` reruns the last prompt.

## Checks

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
./scripts/eval_tasks.sh deterministic
./scripts/check_binary_size.sh target/release/tcode
```
