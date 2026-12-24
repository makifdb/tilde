# Getting started

`tcode` is a local coding agent with a fullscreen TUI, print mode, streaming
providers, subagents, approvals and a model catalog.

## Build from source

```sh
cargo build --release -p tcode
./target/release/tcode --help
```

Or install a release binary with checksum verification:

```sh
curl -fsSL https://raw.githubusercontent.com/makifdb/tcode/main/scripts/install.sh | sh
```

The installer supports Linux x86_64, macOS arm64/x86_64 and Windows x86_64.
Set `TCODE_VERSION`, `TCODE_REPO` or `TCODE_BIN_DIR` to override defaults.

## First run

```sh
# Store an API key (OS keyring when available, auth.json fallback)
tcode auth login deepseek
# or use an environment variable: DEEPSEEK_API_KEY=... tcode --tui

tcode --tui
```

In the TUI, `/` opens the command palette. Useful first commands:

- `/models` — choose a model from the active catalog; `/models refresh` fetches it online.
- `/auth` — connect or inspect provider credentials.
- `/mode` — choose `manual`, `auto`, `yolo` or `plan` (`plan` is the read-only mode).
- `/plan <task>` — produce a plan in `.tcode/plans/plan.md`; approve with `/plan approve`.
- `/diff` — review working-tree hunks (`a` accept, `r` revert hunk).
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
