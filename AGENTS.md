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
  and vnc-rs (MIT, Apache-2.0), and `.../src/bmc/ast2100*.rs` code ported
  from smkvm (MIT); keep their notices. Everything else is GPL-3.0-only.
- Before changing GitHub Actions, check whether
  [pschmitt/ci-workflows](https://github.com/pschmitt/ci-workflows)
  provides a reusable workflow or action, and use `@main` for it.

## Deploy

Other tools embed `console-core` and read the same configuration, so a
console change is not deployed until they have it too. After pushing:

1. In [luks-ssh-unlock](https://github.com/pschmitt/luks-ssh-unlock), run
   `scripts/bump-console-core.sh` (the head of `main`, or a full commit
   hash). It moves the `console-core` pin in `Cargo.toml`/`Cargo.lock`, the
   source hash and the `console` flake input together. Test, commit, push.
   Its daily `console-core` workflow catches a missed bump, but only a day
   later.
2. In nixos-config, bump both inputs in one commit:
   `nix flake update console luks-ssh-unlock`. luks-ssh-unlock follows
   nixos-config's `console` input, so its Nix build compiles that
   `console-core`; a new crates.io dependency of `console-core` breaks that
   build until step 1 has landed.
3. Deploy to the hosts that run them (`deploy` skill).

Never add a configuration key that the embedded readers would reject
without doing all three steps: luks-ssh-unlock reads
`/etc/console/config.toml`, and an unknown key used to stop it from
starting (`wait_for`, 2026-12-04).
