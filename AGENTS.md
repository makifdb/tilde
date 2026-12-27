# tcode

Rust workspace for the `tcode` coding agent CLI/TUI. Crates live under `crates/`:
`tcode-core` (agent loop, session, prompt), `tcode-tools` (tool
implementations and bash review), `tcode-providers`, `tcode-tui`,
`tcode-media`, `tcode-host`, and `tcode-cli` (the `tcode` binary).

## Development

- `cargo test -p <crate> <filter>` for the narrow check while iterating.
- `cargo build --release -p tcode` builds `target/release/tcode`.
- `cargo fmt --all` reformats sources. Rustfmt (or any shell write) changes
  files behind the edit guard, so run formatting before the final test pass or
  re-read the affected lines with `read` before editing again.

## Verify (matches `.github/workflows/ci.yml`)

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release -p tcode
./scripts/check_binary_size.sh target/release/tcode
./scripts/eval_tasks.sh deterministic
python3 scripts/eval_report_gate.py <report.json> --min-tasks 50
for script in scripts/pty_*smoke.sh; do ./"$script" target/release/tcode; done
python3 scripts/pty_latency.py target/release/tcode
```

The PTY smoke scripts accept the binary path as an optional argument.

## Local install

`./scripts/install_tcode.sh` builds the release binary, installs it under
`~/.local/share/tcode/tcode`, and writes `~/.local/bin/tcode`. This is what
"deploy" or "install" means locally.

## Notes

- Sessions are stored under `$XDG_DATA_HOME/tcode/sessions/<project>-<hash>/`
  (override with `TCODE_SESSION_DIR`).
- `crates/tcode-core/prompts/base.md` is the base system prompt; tool
  guidelines come from each tool's `prompt_guidelines`.
- Built-in web tools (`web_search`, `webfetch`) use `[web.search]` / `[web.fetch]`
  config or env overrides. `web_search` walks a keyless-first provider chain
  (`parallel`, `exa`, `firecrawl`, `searxng`, `deepseek`) and `webfetch` uses a
  direct HTTP GET with optional DeepSeek/Firecrawl backends. Env overrides:
  `TCODE_SEARCH_PROVIDER`, `TCODE_SEARCH_PROVIDERS`, `TCODE_SEARCH_KEYLESS`,
  `TCODE_SEARCH_TIMEOUT_SECS`, `TCODE_WEB_FETCH_BACKEND`,
  `TCODE_WEB_FETCH_TIMEOUT_SECS`, `TCODE_SEARCH_BASE_URL`,
  `TCODE_SEARCH_API_KEY_ENV`, `TCODE_SEARCH_API_KEY`.
