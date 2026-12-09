<p align="center">
  <img src=".github/logo.svg" width="160" alt="console">
</p>

<h1 align="center">console</h1>

<p align="center">
  Open remote consoles by name: VNC and RDP desktops, OpenStack and OCI serial and
  graphical consoles, and anything else that runs in a terminal.
</p>

<p align="center">
  <a href="https://github.com/pschmitt/console/actions/workflows/test.yaml"><img src="https://github.com/pschmitt/console/actions/workflows/test.yaml/badge.svg" alt="test"></a>
  <a href="https://github.com/pschmitt/console/actions/workflows/lint.yaml"><img src="https://github.com/pschmitt/console/actions/workflows/lint.yaml/badge.svg" alt="lint"></a>
  <a href="https://build.brkn.lol/badge/console"><img src="https://build.brkn.lol/badge/console.svg" alt="circus"></a>
</p>

Every cloud and every lab has its own way to reach a machine's console:
`openstack console url show`, an OCI console connection plus an SSH tunnel,
a VNC port behind a jump host, `ipmitool sol activate`. `console` keeps the
connection details of all of them in one configuration file and opens any
of them with `console NAME`. VNC, RDP, and PiKVM use the Kitty graphics
protocol to draw in your terminal.

## Features

- **One configuration for all consoles**: a TOML file with named entries
  and shared defaults; passwords come from a file or a command such as
  `rbw get`. See [docs/configuration.md](docs/configuration.md).
- **In-terminal VNC viewer** with keyboard, mouse, remote resizing and
  layout-correct keys for QEMU guests, in kitty, WezTerm, Ghostty and
  Konsole, also inside tmux. See [docs/viewer.md](docs/viewer.md).
- **RDP** shares the terminal viewer with VNC. See [docs/providers.md](docs/providers.md#rdp).
- **Lifecycle commands** can start and stop equipment or an SSH tunnel. See
  [docs/configuration.md](docs/configuration.md#lifecycle-commands).
- **OpenStack**: the serial console over the console proxy's WebSocket,
  the console log when there is no serial console, and the noVNC console.
- **OCI**: the serial console over SSH and the graphical console through a
  private tunnel; the console connection is always deleted afterwards.
- **PiKVM** brings kvmd video, keyboard and mouse into the same viewer. See
  [docs/providers.md](docs/providers.md#pikvm).
- **Read-only mode** for watching a console without sending a key.
- **Ad-hoc consoles** from a URI (`vnc://`, `rdp://`, `openstack://`, `oci://`) or
  `--type`, without a configuration entry. See [docs/usage.md](docs/usage.md).
- **A picker** that lists the configured consoles and opens one.
- **A Rust library**, `console-core`, for embedding the consoles and the
  viewer in other tools. See [docs/library.md](docs/library.md).

## Install

With Nix:

```sh
nix run github:pschmitt/console -- --help
```

NixOS and Home Manager modules write the configuration for you, see
[docs/nix.md](docs/nix.md). Without Nix, build with Cargo:

```sh
cargo install --locked --git https://github.com/pschmitt/console console-cli
```

## Quick start

```sh
mkdir -p ~/.config/console
cat > ~/.config/console/config.toml <<'EOF'
[consoles.web-1]
type = "openstack"
cloud = "prod"
EOF

console ls                          # list the configured consoles
console web-1                       # serial console (Ctrl+] detaches)
console web-1 --mode vnc            # the graphical console instead
console --read-only web-1           # watch without typing
console vnc://127.0.0.1:5901        # an ad-hoc VNC desktop
console rdp://operator@desktop.example.com  # an ad-hoc RDP desktop
console                             # pick one from a list
```

For RDP, supply a password source such as `--password-command', or set
`CONSOLE_PASSWORD`.

[docs/usage.md](docs/usage.md) has every option and key binding, and
[examples/config.toml](examples/config.toml) a fuller configuration.

## Documentation

| Topic | |
| --- | --- |
| [Usage](docs/usage.md) | Command line, targets, the picker and the keys |
| [Configuration](docs/configuration.md) | The configuration file and every setting |
| [Providers](docs/providers.md) | What each console type needs and does |
| [Viewer](docs/viewer.md) | The graphical viewer: terminals, tmux, keyboard |
| [Nix](docs/nix.md) | The flake, the NixOS and Home Manager modules |
| [Library](docs/library.md) | Using `console-core` from Rust |
| [Development](docs/development.md) | Building, testing and the code layout |
| [Changelog](CHANGELOG.md) | Release notes |

## License

[GPL-3.0-only](LICENSE). The RFB client and the Kitty renderer are adapted
from [desktui](https://github.com/mishushakov/desktui) and
[vnc-rs](https://github.com/HsuJv/vnc-rs) and keep their MIT (and
Apache-2.0) notices next to their sources. The AST2100 video decoder of the
BMC web KVM is ported from [smkvm](https://github.com/glennswest/smkvm)
(MIT, notice in `crates/console-core/src/bmc/`).
