# Configuration

## Files

`console` reads, in this order, and later entries win:

1. `/etc/console/config.toml` (written by the [NixOS module](nix.md))
2. `$XDG_CONFIG_HOME/console/config.toml` (`~/.config/console/config.toml`)

`--config FILE` or `$CONSOLE_CONFIG` name one file to use instead of both.
A file ending in `.json` is read as JSON with the same structure, which
suits generated configurations.

## Structure

```toml
[defaults]
keymap = "de"
cloud = "prod"

[consoles.web-1]
type = "openstack"
description = "the web frontend"

[consoles.db-1]
type = "oci"
profile = "prod"
identity = "~/.ssh/oci_rsa"
views = ["vnc", "serial"]

[consoles.lab]
type = "vnc"
port = 5901
password_command = "rbw get lab-vnc"

[consoles.bmc-3]
type = "command"
command = "ipmitool -I lanplus -H bmc-3.example.com -U admin -E sol activate"
```

- `[consoles.NAME]` is one console. A name is letters, digits and
  `. _ - @ +`, and does not start with `-`.
- `type` is required: `vnc`, `pikvm`, `openstack`, `oci` or `command`. See
  [providers.md](providers.md).
- `[defaults]` takes every setting except `type`. A default applies to each
  console that does not set it and whose type takes it (`cloud` above does
  not reach `lab`).
- A setting that does not belong to the console's type, or that is unknown,
  is an error.

## Settings

### Every type

| Setting | | Default |
| --- | --- | --- |
| `description` | Shown by `console ls` and the picker | |
| `views` | The views offered, the first is opened by default | per type |
| `read_only` | Never send keyboard or mouse input | `false` |

The views of each type:

| Type | Views | Default |
| --- | --- | --- |
| `vnc`, `pikvm` | `vnc` | `["vnc"]` |
| `openstack` | `auto`, `serial`, `log`, `vnc` | `["auto", "vnc"]` |
| `oci` | `serial`, `vnc` | `["serial", "vnc"]` |
| `command` | `serial` | `["serial"]` |

`auto` is the serial console, or the console log when the server has none.

### Graphical consoles (`vnc`, and the `vnc` view of `openstack` and `oci`)

| Setting | | Default |
| --- | --- | --- |
| `password_file` | Absolute path (or `~/…`); the first line is the password | |
| `password_command` | Run with `sh -c`; the first line of its output is the password | |
| `username` | For consoles that take one | |
| `view_only` | Start without sending input (`Ctrl+T` toggles) | `false` |
| `quality` | Tight JPEG quality, 0-9 | server's |
| `compression` | Tight compression level, 0-9 | server's |
| `resize_remote` | Ask the remote desktop to take the size of the terminal | `false` |
| `keymap` | The guest's keyboard layout: `de` or `us` | the local one |

A password is never part of the configuration itself. A `password_file`
must be a regular file, mode `0600`, owned by the user (or root), and
outside the Nix store. A `password_command` gets 60 seconds; its output
never shows up in an error.

### `vnc`

| Setting | | Default |
| --- | --- | --- |
| `host` | A host name or an IP address | `127.0.0.1` |
| `port` | | `5900` |
| `allow_remote` | Accept a host that is not on loopback | `false` |

RFB is not encrypted and its password authentication is weak, so the host
has to resolve to a loopback address (an SSH tunnel, a local proxy) unless
`allow_remote` is set. The viewer marks such a connection `UNENCRYPTED`.

### `pikvm`

| Setting | |
| --- | --- |
| `url` | HTTPS origin, optionally with a port |
| `username` | kvmd username, defaults to `admin` |
| `password_file`, `password_command` | Exactly one password source is required |
| `tls_fingerprint` | SHA-256 fingerprint of the DER leaf certificate, 64 hex digits with optional colons |
| `ca_file` | Extra PEM CA certificates. Mutually exclusive with `tls_fingerprint` |
| `switch_output`, `switch_input` | Optional pair of kvmd GPIO channels for selecting a KVM switch port and confirming its selection |

PiKVM also supports `keymap`, `view_only` and `read_only`. Video comes from kvmd.

### `openstack`

| Setting | | Default |
| --- | --- | --- |
| `server` | Server name or ID | the console's name |
| `cloud` | An entry of `clouds.yaml`; the `OS_*` variables apply without it | |
| `clouds_file` | The `clouds.yaml` to use | the client's |
| `ca_file` | Extra PEM CA certificates for the console proxy | |
| `allow_insecure` | Accept a plain `ws://` console proxy that is not on loopback | `false` |
| `openstack_bin` | The `openstack` client | from `PATH` |

### `oci`

| Setting | | Default |
| --- | --- | --- |
| `instance` | Instance display name or OCID | the console's name |
| `identity` | RSA private key; `IDENTITY.pub` must exist | `~/.ssh/id_rsa` |
| `config_file` | `oci --config-file` | `~/.config/oci/config` if there |
| `cli_rc_file` | `oci --cli-rc-file` | `~/.config/oci/cli_rc` if there |
| `profile` | `oci --profile` | |
| `compartment_id` | Compartment for the lookup by name | the CLI's |
| `keep` | Keep the console connection on exit | `false` |
| `close_others` | Delete other console connections of the instance when they are in the way | `true` |

### `command`

| Setting | | |
| --- | --- | --- |
| `command` | Run with `sh -c` on the terminal | required |
