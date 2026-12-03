# cute-codex contributor guide

This repository is the Native runtime fork for cutex. Read [the fork change list](CUTE-CODEX-CHANGES.md)
and follow scoped agent guides when editing their directories. The upstream mirror lives on `main`;
fork sources ship from `release`.

- Build from the Rust workspace in `codex-rs` with the pinned toolchain. The
  [Cutex install guide](https://github.com/senxiu-official/cutex-desktop/blob/release/docs/install/AGENT-INSTALL.md) gives the fork's app-server and helper build commands.
- Run `cargo fmt --all -- --check` and targeted `cargo test --locked -p <crate>` from `codex-rs`.
  The root `justfile` also exposes workspace checks.
- Preserve upstream licenses and notices. Keep compatibility with cutex's app-server protocol.
