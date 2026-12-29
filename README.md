# tcode

Small, safe Rust coding agent with a fullscreen TUI, print mode, streaming
providers, subagents, approvals and an online model catalog.

## Install

Release binary, with checksum verification:

```sh
curl -fsSL https://raw.githubusercontent.com/makifdb/tcode/main/scripts/install.sh | sh
```

From a checkout, `./scripts/install_tcode.sh` builds the release binary,
installs it as `~/.local/share/tcode/tcode` and writes the `~/.local/bin/tcode`
launcher. Re-run it after updating the source.

## Quick start

```sh
tcode auth login deepseek      # or export DEEPSEEK_API_KEY
tcode                          # launcher: opens the TUI in the current directory
```

The launcher adds `--tui` for you. When running the binary directly (a release
install or `cargo run -p tcode --`), pass the flags yourself:

```sh
tcode --tui --provider deepseek
tcode --provider openai --model gpt-4o-mini -p "Fix the failing test" --auto
tcode --plan -p "plan the refactor"            # read-only
tcode --provider deepseek --list-models
```

In the TUI, `/` opens the command palette, `@` inserts a workspace file,
`Shift+Tab` cycles the approval mode, and `/keys` and `/help` list the rest.

## Features

- **Tools**: read, write, edit, grep, glob, bash, a tree-sitter code index, web
  search and fetch, background jobs, and MCP servers over stdio or HTTP.
- **Providers**: DeepSeek, OpenAI (Chat and Responses), Anthropic, Gemini,
  OpenRouter, OpenGateway, FlyRouter, OpenCode, Fireworks Nexus and any
  OpenAI-compatible endpoint.
- **Approval modes**: `manual`, `auto` (safe allowlist plus a reviewer model),
  `yolo` and read-only `plan`, with allow/ask/deny rules and an optional OS
  sandbox for bash.
- **Sessions**: resumable, forkable JSONL logs with undo, branch switching,
  side questions (`/btw`), autonomous goals and cache-preserving compaction.
- **Subagents**: parallel background explorers and workers with write scopes and
  optional git worktree isolation.
- **Extensions**: skills, custom commands, subagent profiles, hooks and LSP
  diagnostics.

## Documentation

- [Getting started](docs/getting-started.md)
- [TUI reference](docs/tui.md): screen, keys, model picker, slash commands
- [CLI and runtime reference](docs/cli.md): recipes, sessions, compaction, retries
- [Configuration](docs/configuration.md): files, precedence, environment, hooks
- [Providers and model catalog](docs/providers.md)
- [Security and approvals](docs/security.md): modes, rules, sandbox, MCP trust
- [Subagents and background jobs](docs/subagents.md)
- [Extensions](docs/extensions.md): skills, commands, profiles, web tools, MCP
- [Evaluation and CI](docs/evaluation.md)
- [Architecture](docs/architecture.md)

## Development

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release -p tcode
./scripts/eval_tasks.sh deterministic
for script in scripts/pty_*smoke.sh; do "./$script" target/release/tcode; done
```

More checks:

- `scripts/approval_eval.sh`, `scripts/eval_smoke.sh`, `scripts/sandbox_smoke.sh`
  and `scripts/openai_smoke.sh` run locally without API credits.
- `scripts/bench.sh` and `scripts/large_session_bench.sh` measure performance.
- `DEEPSEEK_API_KEY=... cargo test -p tcode --test real_reviewer -- --ignored --nocapture`
  exercises the auto reviewer against the real model.

Repository layout:

```
crates/             workspace crates (see docs/architecture.md)
docs/               reference documentation
scripts/            install, smoke tests, evals and benchmarks
eval/tasks/         50 tasks: seed, check and deterministic replay
eval/hard/          8 harder tasks with hidden tests
eval/multi_agent/   real-model subagent scenarios
fixtures/           recorded provider streams and mock servers
bench/              evaluation reports
```

## License

MIT OR Apache-2.0 (`LICENSE-MIT`, `LICENSE-APACHE`). Changes are listed in
[CHANGELOG.md](CHANGELOG.md).
