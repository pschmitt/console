# Agent instructions

This repository opens remote consoles (VNC, OpenStack, OCI, commands) and
holds the `console-core` library that other tools embed. Treat console
URLs, passwords, keys and cloud details as sensitive; use placeholders
(`example.com`, `web-1`) in docs, tests and examples.

## Working and validation

- Read `README.md`, `docs/` and the affected modules together before
  changing configuration, provider or viewer behaviour. Keep the docs in
  step with the code (settings in `docs/configuration.md`, flags and keys
  in `docs/usage.md`).
- Validate with `cargo fmt --check`, `cargo clippy --all-targets -- -D
  warnings`, `cargo test`, `cargo deny check` and `nix flake check` (on a
  build host, not locally). Test against fixtures (loopback RFB servers,
  fake `oci`/`openstack` scripts); never contact a real cloud or console in
  a test.
- Record user-visible behaviour changes in `CHANGELOG.md`.
- Never print secret-bearing configuration or commit credentials. Secrets
  must not reach errors, logs or command lines; add a test when touching
  that path.
- `crates/console-core/src/vnc/` and `.../src/viewer/graphics/` contain code adapted from desktui
  and vnc-rs (MIT, Apache-2.0); keep their notices. Everything else is
  GPL-3.0-only.
- Before changing GitHub Actions, check whether
  [pschmitt/ci-workflows](https://github.com/pschmitt/ci-workflows)
  provides a reusable workflow or action, and use `@main` for it.
