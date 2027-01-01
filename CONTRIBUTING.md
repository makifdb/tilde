# Contributing

`tilde` is a Rust workspace; [docs/architecture.md](docs/architecture.md)
describes the crates and where code belongs.

## Before you start

- Rust 1.90 or newer (`rust-version` in `Cargo.toml`; CI checks the exact
  MSRV).
- `tmux` for the PTY smoke scripts.
- Python 3.11+ for the task eval (`tomllib`).

## Checks

Run the same gates as CI before tagging a release (CI runs on `v*` tags and
manual `workflow_dispatch` only):

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --release --locked -p tilde
./scripts/check_binary_size.sh target/release/tilde
./scripts/eval_tasks.sh deterministic
for script in scripts/pty_*smoke.sh; do "./$script" target/release/tilde; done
```

`cargo deny check` enforces the advisory, license and source policy from
`deny.toml`. Unix-only test code is gated with `#[cfg(unix)]` so the Windows
job can run the suite; keep POSIX shell commands and unix filesystem APIs out
of un-gated test paths.

## Submitting a change

- Keep changes focused: one behaviour change per pull request.
- Add or update tests for behaviour changes. Bug fixes need a regression test
  when the failure reproduces deterministically.
- Update `docs/` and `CHANGELOG.md` when user-visible behaviour, flags or
  configuration change.
- Commits use `type(scope): summary` (for example
  `fix(session): ...`, `feat(tui): ...`) in the imperative mood.
- Do not add co-author trailers or tool attribution.
- Contributions are accepted under the repository's MIT OR Apache-2.0 license
  (`LICENSE-MIT`, `LICENSE-APACHE`).

## Reporting issues

Include `tilde --version`, your OS, the provider and model involved, and the
smallest command that reproduces the problem. `/doctor` output (keys are
masked) helps for provider, catalog and sandbox issues. Security problems go
through [SECURITY.md](SECURITY.md) instead of a public issue.
