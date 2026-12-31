# tilde

Rust workspace for the `tilde` coding agent CLI/TUI. Crates live under `crates/`:
`tilde-core` (agent loop, session, prompt), `tilde-tools` (tool
implementations and bash review), `tilde-providers`, `tilde-tui`,
`tilde-media`, `tilde-host`, and `tilde-cli` (the `tilde` binary).

## Development

- `cargo test -p <crate> <filter>` for the narrow check while iterating.
- `cargo build --release -p tilde` builds `target/release/tilde`.
- `cargo fmt --all` reformats sources. Rustfmt (or any shell write) changes
  files behind the edit guard, so run formatting before the final test pass or
  re-read the affected lines with `read` before editing again.

## Verify (matches `.github/workflows/ci.yml`)

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release -p tilde
./scripts/check_binary_size.sh target/release/tilde
./scripts/eval_tasks.sh deterministic
python3 scripts/eval_report_gate.py <report.json> --min-tasks 50
for script in scripts/pty_*smoke.sh; do ./"$script" target/release/tilde; done
python3 scripts/pty_latency.py target/release/tilde
```

The PTY smoke scripts accept the binary path as an optional argument.

## Local install

`./scripts/install_tilde.sh` builds the release binary, installs it under
`~/.local/share/tilde/tilde`, and writes `~/.local/bin/tilde`. This is what
"deploy" or "install" means locally.

## Notes

- Sessions are stored under `$XDG_DATA_HOME/tilde/sessions/<project>-<hash>/`
  (override with `TILDE_SESSION_DIR`).
- `crates/tilde-core/prompts/base.md` is the base system prompt; tool
  guidelines come from each tool's `prompt_guidelines`.
- Built-in web tools (`web_search`, `webfetch`) use `[web.search]` / `[web.fetch]`
  config or env overrides. `web_search` walks a keyless-first provider chain
  (`parallel`, `exa`, `firecrawl`, `searxng`, `deepseek`) and `webfetch` uses a
  direct HTTP GET with optional DeepSeek/Firecrawl backends. Env overrides:
  `TILDE_SEARCH_PROVIDER`, `TILDE_SEARCH_PROVIDERS`, `TILDE_SEARCH_KEYLESS`,
  `TILDE_SEARCH_TIMEOUT_SECS`, `TILDE_WEB_FETCH_BACKEND`,
  `TILDE_WEB_FETCH_TIMEOUT_SECS`, `TILDE_SEARCH_BASE_URL`,
  `TILDE_SEARCH_API_KEY_ENV`, `TILDE_SEARCH_API_KEY`.
