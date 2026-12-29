# Contributing to RCP

Thanks for your interest. RCP is small on purpose: a wire contract, one
reference runtime, and thin adapters. Contributions that keep it fast, local
and honest about what it knows are very welcome.

## Ground rules

* **The spec is the contract.** Anything visible on the wire belongs in
  [SPEC.md](SPEC.md) and [schemas/](schemas). Change the spec in the same PR
  as the code, and keep storage details out of it.
* **Unknown stays unknown.** RCP never infers a missing reason, never claims
  unsaved work was saved, and reports gaps instead of guessing lineage.
* **Only the user creates authority.** Agent-facing paths (bridge role,
  adapters) can propose but never confirm, revise or revoke.
* **Local first.** No network calls, accounts or model APIs in the core
  path. Sync is opt-in per project.
* **Keep it fast.** No async runtime in the hook path. Hooks spawn per event,
  so startup time matters; check `scripts/bench.sh` for hook-path changes.
* **Claims need evidence.** When you describe a client's behaviour (hooks,
  sandbox, limits), say which version you verified it on.

## Getting started

```bash
git clone https://github.com/getpier-dev/rcp && cd rcp
cargo build --workspace
cargo test --workspace
```

The tests spawn a real `rcpd` with a fake clock and drive the real adapter
binaries; they need no network and no API keys. You need a recent stable
Rust on Linux, macOS or Windows. Anything that differs between them goes in
`crates/rcp/src/sys/` or `crates/rcp/src/setup/`.

Live demos (`demo/claude/run.sh`, `demo/codex/run.sh`) call real model CLIs,
need you to be signed in, and consume usage. They run in temporary
directories and do not modify your global agent config. They are not
required for most PRs.

## Project layout

| Path | What lives there |
|---|---|
| `SPEC.md`, `schemas/` | wire protocol (JSON-RPC 2.0 over a Unix socket) |
| `crates/rcp/src/store.rs` | SQLite implementation of every method |
| `crates/rcp/src/server.rs` | socket server, roles, peer checks |
| `crates/rcp/src/adapter/` | lifecycle adapters: shared behaviour in `hook.rs`, one translation file per app that needs it |
| `crates/rcp/src/bin/` | `rcpd`, `rcpw` (Windows), `rcp`, `rcp-claude`, `rcp-codex`, `rcp-cursor`, `rcp-antigravity`, `rcp-opencode` |
| `crates/rcp-probe/` | independent client built only from the spec; keep it free of `rcp_core` |
| `crates/rcp/tests/` | end-to-end behaviour tests |

## Adding a new agent client

1. Capture the client's real hook payloads (a capture script that dumps stdin
   is enough) and note the version.
2. If it matches the existing hook contract, add a `Profile` in
   `crates/rcp/src/adapter/mod.rs` and a small binary. Otherwise add a
   translation layer (see `cursor.rs`), not special cases inside the store.
3. Add tests in `crates/rcp/tests/` using the captured payload shapes.
4. Document the boundary in the README: which events fire, what can be
   injected, and sandbox or trust limits.

## Pull requests

* Keep PRs focused; one logical change per commit, with a message that
  explains what and why.
* Run `cargo test --workspace` and `cargo clippy --workspace --all-targets`.
* Use the PR template to say how you tested and what you did not test.

## Releasing

Raise `version` in `Cargo.toml`, run `cargo update --workspace` and merge. The
[release workflow](.github/workflows/release.yml) builds each platform on GitHub and publishes
`v<version>` when that version has no release yet.

## Reporting issues

Use the issue templates. For security problems, follow [SECURITY.md](SECURITY.md). Everyone taking part is expected to follow the [Code of Conduct](CODE_OF_CONDUCT.md).

## License

By contributing you agree that your contributions are licensed under the
[Apache License 2.0](LICENSE), the same as the project.
