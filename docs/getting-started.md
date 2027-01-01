# Getting started

`tilde` is a local coding agent with a fullscreen TUI, print mode, streaming
providers, subagents, approvals and a model catalog.

## Install

**Homebrew (macOS and Linux):**

```sh
brew install makifdb/tap/tilde
```

Release binary with checksum verification:

```sh
# macOS and Linux
curl -fsSL https://raw.githubusercontent.com/makifdb/tilde/main/scripts/install.sh | sh
```

```powershell
# Windows (PowerShell)
irm https://raw.githubusercontent.com/makifdb/tilde/main/scripts/install.ps1 | iex
```

The installers support Linux x86_64, macOS arm64/x86_64 and Windows x86_64, and
place the binary in `~/.local/bin` (`%USERPROFILE%\.local\bin` on Windows). Set
`TILDE_VERSION`, `TILDE_REPO` or `TILDE_BIN_DIR` to override defaults. Release
archives and `.sha256` sidecars are also on the
[releases page](https://github.com/makifdb/tilde/releases/latest).

From a checkout (Rust 1.90 or newer):

```sh
cargo build --release -p tilde
./target/release/tilde --help
./scripts/install_tilde.sh   # local dev install with a launcher
```

## Updating

```sh
tilde update           # download, verify and install the latest release
tilde update --check   # only report whether a newer release exists
```

Re-running the install script updates in place, and Homebrew installs update
with `brew upgrade tilde`. Inside the TUI, `/update` installs the latest release
and restarts into it while resuming the current session. On startup `tilde`
checks GitHub for a newer release
at most once a day and prints a one-line notice when one exists; set
`TILDE_NO_UPDATE_CHECK=1` to disable the check.

## First run

```sh
# Store an API key (OS keyring when available, auth.json fallback)
tilde auth login deepseek
# or use an environment variable: DEEPSEEK_API_KEY=... tilde

tilde                          # opens the TUI in the current directory
tilde --tui --provider mock    # offline demo against the mock provider
```

In the TUI, `/` opens the command palette. Useful first commands:

- `/models` — choose a model from the active catalog; `/models refresh` fetches it online.
- `/auth` — connect or inspect provider credentials.
- `/mode` — choose `manual`, `auto`, `yolo` or `plan` (`plan` is the read-only mode).
- `/plan <task>` — produce a plan in `.tilde/plans/plan.md`; approve with `/plan approve`.
- `/diff` — review working-tree hunks (`a` stage, `r` revert hunk).
- `/review` — find bugs in uncommitted changes; `/review <branch>` or `/review commit <ref>` for others.
- `/search <query>` or `Ctrl+F` — search the transcript.
- `/doctor` — provider, auth, sandbox, catalog, logging and session diagnostics.
- `/usage` — session tokens, cost and prompt-cache hit rate, prefix fingerprint and drift diagnostics (`/cache` opens the same report, `/cache clear` resets diagnostics).

## Print mode

```sh
tilde -p "Summarize this repository"               # default provider: mock
tilde --provider deepseek --model deepseek-flash -p "Fix the failing test"
tilde --provider openai --model gpt-4o-mini --json -p "List risky files"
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
./scripts/check_binary_size.sh target/release/tilde
```
