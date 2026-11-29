# Development

```sh
nix develop                                   # Rust toolchain, cargo-deny, nixfmt
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo deny check
nix flake check
```

The tests need nothing beyond the toolchain and a POSIX shell: the `oci`
and `openstack` clients, `ssh` and the VNC servers are faked by fixtures
(a loopback RFB server, shell scripts standing in for the CLIs). No test
contacts a cloud.

## Layout

| Path | |
| --- | --- |
| `crates/console-core` | The library: configuration, providers, viewer, RFB client |
| `crates/console-core/src/vnc` | The RFB client (from desktui and vnc-rs) |
| `crates/console-core/src/viewer/graphics` | The Kitty renderer and terminal detection |
| `crates/console-cli` | The `console` binary |
| `nix/` | The package and the NixOS and Home Manager modules |
| `examples/config.toml` | An example configuration, checked by the tests |

## History

The code started in
[luks-ssh-unlock](https://github.com/pschmitt/luks-ssh-unlock), whose
dashboard shows the consoles of the hosts it unlocks, and moved here with
its history.

## Conventions

- Record user-visible changes in [CHANGELOG.md](../CHANGELOG.md).
- Secrets (passwords, console URLs, tokens) never go into an error, a log
  or a command line; tests check that they do not.
- Shared GitHub workflows come from
  [pschmitt/ci-workflows](https://github.com/pschmitt/ci-workflows).
