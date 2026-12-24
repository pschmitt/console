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
type = "ipmi"
host = "bmc-3.example.com"
username = "admin"
password_command = "rbw get bmc-3"
```

- `[consoles.NAME]` is one console. A name is letters, digits and
  `. _ - @ +`, and does not start with `-`.
- `type` is required: `vnc`, `rdp`, `pikvm`, `openstack`, `oci`, `command`, `ssh` or `ipmi`. See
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
| `group` | The picker lists the consoles of a group together, under its name | the type (and discovery section) |
| `metadata` | Anything else about the console, as a table (see [Metadata](#metadata)) | |
| `views` | The views offered, the first is opened by default | per type |
| `read_only` | Never send keyboard or mouse input | `false` |
| `start_command` | Run before opening a console session | |
| `stop_command` | Run after the session ends or startup fails | |
| `wait_for` | After `start_command`, wait until this accepts TCP connections: `host:port` or a URL (`https://kvm.example.com`) | |
| `wait_timeout` | Seconds to wait for `wait_for` | `120` |
| `extra_commands` | More commands the picker offers for the console (see [Extra commands](#extra-commands)) | |
| `power_commands` | `openstack`, `oci` and `ipmi`: offer the built-in power commands (see [Extra commands](#extra-commands)) | `true` |
| `ssh` | An SSH session to the host, as its `ssh` view (see [SSH](#ssh)) | |

### Metadata

`metadata` is a table of your own labels: a role, an inventory link, a
rack. The values are strings, numbers, booleans, dates, or lists of those
(shown joined with `, `). The picker shows them, in the order written,
under Metadata in its Details pane, and its search matches them, like the
`group`:

```toml
[consoles.bmc-1]
type = "ipmi"
host = "192.0.2.10"
password_command = "rbw get bmc-1"
group = "edge-1"

[consoles.bmc-1.metadata]
role = "compute"
netbox = "https://netbox.example.com/dcim/devices/1/"
tags = ["gpu", "rack-4"]
```

The views of each type:

| Type | Views | Default |
| --- | --- | --- |
| `vnc`, `pikvm` | `vnc` | `["vnc"]` |
| `rdp` | `rdp` | `["rdp"]` |
| `openstack` | `auto`, `serial`, `log`, `vnc` | `["auto", "vnc"]` |
| `oci` | `serial`, `vnc` | `["serial", "vnc"]` |
| `command` | `serial` | `["serial"]` |
| `ssh` | `ssh` | `["ssh"]` |

`auto` is the serial console, or the console log when the server has none.
Every type can also have an `ssh` view: a console with an `ssh` section gets
it after its default views. A console that sets `views` lists it itself.

### Lifecycle commands

The commands run locally with `sh -c` and no terminal input or output.
The start command must finish successfully before the view opens. If it
fails, the stop command still runs so it can undo partial setup. Switching
views with F6 keeps the same session. The stop command also runs when a
session returns an error. In the picker, the start command runs behind a
loading screen (Ctrl+C or Esc stops it) that shows what it prints in a box
following its last lines; when it fails, that stays on screen until a key
is pressed (outside the TUI it is not shown). The stop command runs in the
background while the picker is back: its status line says so, and reports
a stop command that fails. A stop command still running when Console exits
goes on. Terminating the console process can prevent cleanup. Keep credentials in files or credential helpers.

This SSH forward uses a dedicated control socket in an existing private
`~/.ssh` directory. Open this entry once at a time because sessions share
the local port and control socket.

```toml
[consoles.workstation]
type = "rdp"
host = "127.0.0.1"
port = 13389
username = "operator"
password_command = "rbw get workstation-rdp"
# Set tls_fingerprint to the remote certificate's SHA-256 fingerprint for the tunnel.
start_command = 'ssh -fNM -S ~/.ssh/console-workstation -o BatchMode=yes -o ExitOnForwardFailure=yes -L 127.0.0.1:13389:workstation.example.com:3389 jump.example.com'
stop_command = 'if ssh -S ~/.ssh/console-workstation -O check jump.example.com; then ssh -S ~/.ssh/console-workstation -O exit jump.example.com; fi'
```

For a PiKVM, point `start_command` at a local power-control script and set
`wait_for` to its URL: Console waits (with a cancellable loading screen in the
picker) until the PiKVM answers before it opens the session.

### Extra commands

`extra_commands` lists commands the picker offers for a console beside its
views, for example to power the machine on or off. Each has a `name` (shown
in the picker), a `command` and, optionally, a `key` that runs it from the
picker directly. `Ctrl+K` (`commands` under `[tui.keys]`) opens a palette of
the selected console's extra commands; its key hint shows only for a console
that has some.

```toml
[consoles.lab-kvm]
type = "pikvm"
url = "https://kvm.example.com"
password_command = "rbw get lab-kvm"

[[consoles.lab-kvm.extra_commands]]
name = "Power on"
command = "kvm-power lab on"
key = "alt-o"

[[consoles.lab-kvm.extra_commands]]
name = "Power off"
command = "kvm-power lab off"
```

The commands run like the [lifecycle commands](#lifecycle-commands): `sh -c`,
in the background, without terminal input or output, with `CONSOLE_NAME` set
to the console's name (handy for `extra_commands` in `[defaults]`, which a
console's own list replaces). The picker's status line shows them while they
run and reports how they ended. They do not run under `console tui
--read-only`.

`openstack`, `oci` and `ipmi` consoles also get built-in **Power on** and
**Power off** commands. Power off is graceful (`openstack server stop`, OCI
`SOFTSTOP`, `ipmitool chassis power soft`). `ipmi` consoles also get **Force
off**, **Power cycle** and **Reset** (`ipmitool chassis power off|cycle|reset`),
which do not ask the operating system. No power command asks for confirmation.
A command of the console's own with the same name
replaces a built-in one (to give it a key, or to switch off hard), and
`power_commands = false` leaves them out. They run with the console's
credentials, like its views; the IPMI password goes to `ipmitool` in its
environment, never on its command line.

A `key` is written like the ones under `[tui.keys]`. It must not be one the
picker uses itself (an action's key, Tab, Backspace, a bare `←` or `→`); a
key that types a character (`P`) works only outside the filter, so prefer
`alt-` or `ctrl-` chords. No two commands of a console share a name or a key.
A console URI cannot set `extra_commands`.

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

### `rdp`

| Setting | | Default |
| --- | --- | --- |
| `host` | A host name or an IP address | required |
| `port` | RDP port | `3389` |
| `username` | Account name, optionally `DOMAIN\user` | required |
| `password_file`, `password_command` | Password source | |
| `tls_fingerprint` | Pin the remote certificate by its SHA-256 fingerprint | |
| `ca_file` | Extra PEM CA certificates | |
| `view_only`, `keymap` | Terminal viewer input settings | |
| `resize_remote` | Fit the remote desktop to the pane when the server supports Display Control | `false` |
| `clipboard` | Share text with the terminal clipboard | `false` |

Use either `tls_fingerprint` or `ca_file`. A fingerprint also works when
an SSH tunnel exposes the server as `127.0.0.1`. Supply credentials using
a password source or the CLI's `CONSOLE_PASSWORD` environment variable.
With no password source, Console prompts in the terminal before running
the session's start command, including when opened from the picker.
See [the RDP provider](providers.md#rdp).

### `pikvm`

| Setting | |
| --- | --- |
| `url` | HTTPS origin, optionally with a port |
| `username` | kvmd username, defaults to `admin` |
| `password_file`, `password_command` | Exactly one password source is required |
| `tls_fingerprint` | SHA-256 fingerprint of the DER leaf certificate, 64 hex digits with optional colons |
| `ca_file` | Extra PEM CA certificates. Mutually exclusive with `tls_fingerprint` |
| `tls_verify` | `false` accepts any certificate: still encrypted, no longer authenticated. Not with `tls_fingerprint` or `ca_file` |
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
| `project_id` | Project to work in, when not the cloud's own | |

### `oci`

| Setting | | Default |
| --- | --- | --- |
| `instance` | Instance display name or OCID | the console's name |
| `identity` | RSA private key; `IDENTITY.pub` must exist | `~/.ssh/id_rsa`, else a throwaway key |
| `identity_command` | Command that prints the public key for an RSA identity in the SSH agent | |
| `rsa_bits` | Size of the throwaway key, 2048 to 16384 | `4096` |
| `config_file` | `oci --config-file` | `~/.config/oci/config` if there |
| `cli_rc_file` | `oci --cli-rc-file` | `~/.config/oci/cli_rc` if there |
| `profile` | `oci --profile` | |
| `compartment_id` | Compartment for the lookup by name | the CLI's |
| `keep` | Keep the console connection on exit | `false` |
| `close_others` | Legacy setting, accepted and ignored. Console replaces conflicting connections. | |

Without either setting, and with no `~/.ssh/id_rsa` and `.pub` pair,
Console makes a throwaway RSA key (`rsa_bits`) with `ssh-keygen` in a private (mode
0700) directory and removes it afterwards. The directory is in
`$XDG_RUNTIME_DIR` (memory), else in `$XDG_CACHE_HOME/console`
(`~/.cache/console`), never in `/tmp`. A connection kept with `keep` cannot
be reused once that key is gone.

OCI's audit log records `console/VERSION` as the user agent of the requests
that open and close a connection. To let a watcher verify that it was really
Console, put a random key of at least 32 characters (for example
`openssl rand -hex 32`) in `~/.config/console/oci-signing-key`, or name its
file in `CONSOLE_OCI_SIGNING_KEY_FILE` (empty: off). The tag then carries the
time and an HMAC over the instance and the time. A key that is missing,
unreadable or too short never stops a console from opening; its requests are
only not signed.

Set either `identity` or `identity_command`. For an RSA SSH key
stored in Bitwarden, point OpenSSH at rbw's SSH agent and select the key
by item name or UUID. The private key stays with the agent.

```toml
[consoles.workload]
type = "oci"
identity_command = 'rbw get --field public_key --exact -- "OCI console key"'
```

```sh
rbw unlock
export SSH_AUTH_SOCK="$XDG_RUNTIME_DIR/rbw/ssh-agent-socket"
console workload
```

SSH hooks inherit the same agent. Password sources can use
`password_command = 'rbw get --exact -- "RDP login"'`. Use a UUID to
select an item when several have the same name.

### `command`

| Setting | | |
| --- | --- | --- |
| `command` | Run with `sh -c` on the terminal | required |

### `ipmi`

| Setting | | Default |
| --- | --- | --- |
| `host` | The BMC | required |
| `port` | Its RMCP port | `623` |
| `username` | The BMC user | `ipmitool`'s |
| `password_file`, `password_command` | The BMC password | required |
| `interface` | `lanplus` (IPMI 2.0) or `lan` (IPMI 1.5) | `lanplus` |
| `cipher_suite` | The RMCP+ cipher suite, 0 to 17 (`ipmitool -C`), for BMCs that refuse the default; `lanplus` only | `ipmitool`'s |
| `tls_fingerprint` | `vnc` view: pin the BMC's web certificate by its SHA-256 fingerprint | |
| `tls_verify` | `vnc` view: `false` accepts any certificate (encrypted, not authenticated). Not with `tls_fingerprint` | `true` |

The `serial` view is Serial over LAN. The `vnc` view is the BMC's web KVM
(HTTPS on port 443 of `host`), for the BMCs console knows (see
[the IPMI provider](providers.md#ipmi)); it needs `username`, and is one of
the default views only when `username` is set. The web certificate is
remembered on first use in `$XDG_STATE_HOME/console/known_bmcs`
(`~/.local/state/console/known_bmcs`), one `HOST:443 FINGERPRINT` line per
BMC, and a different one later is refused: delete the line when a BMC really
got a new certificate. A console of this type has no `ssh` view of its own
host (`host` is the BMC): set `host` in its `ssh` section to give it one.

### `scrcpy`

| Setting | | Default |
| --- | --- | --- |
| `serial` | The adb serial (`console devices`); the only attached device when not set | |
| `adb_server` | `HOST:PORT` of the adb server | `127.0.0.1:5037` |
| `server_jar` | The scrcpy server jar | `$CONSOLE_SCRCPY_SERVER`, else a well-known path |
| `server_version` | The version of the scrcpy that jar belongs to | `$CONSOLE_SCRCPY_VERSION` |
| `max_size` | The longer side of the picture, in pixels | `1024` |
| `bit_rate` | Video bit rate, bits per second | scrcpy's |
| `max_fps` | Frame rate limit | scrcpy's |
| `clipboard` | Keep the device clipboard and the viewer's in step | `false` |
| `view_only` | Start without sending input (`Ctrl+T` toggles) | `false` |

The type may also be written `adb`. The `vnc` view is the device's screen
(see [the scrcpy provider](providers.md#scrcpy-alias-adb)); there is no
password.

```toml
[consoles.phone]
type = "scrcpy"
serial = "R58M123ABC"
max_size = 1280
clipboard = true
```

### SSH

A console of type `ssh` is an SSH session. Every other console can have one
too, as its `ssh` view, configured in its `ssh` section:

```toml
[consoles.shell]
type = "ssh"
host = "shell.example.com"
username = "admin"

# An OpenStack server: the serial console log, the graphical console, and
# an SSH session to its floating IP.
[consoles.web-1]
type = "openstack"
cloud = "prod"
views = ["log", "vnc", "ssh"]

[consoles.web-1.ssh]
user = "ubuntu"

# A PiKVM's host, reached by its name in ~/.ssh/config.
[consoles.rack-1]
type = "pikvm"
url = "https://kvm.example.com"
password_command = "rbw get kvm"
ssh = { host = "{name}" }
```

| Setting (in `ssh`) | | Default |
| --- | --- | --- |
| `host` | Host name, address or template (below) | see below |
| `port` | Port | `ssh`'s own |
| `user` | Login name (`ssh -l`) | `ssh`'s own |
| `identity` | Private key (`ssh -i`), absolute or `~/` | |
| `jump` | Jump hosts (`ssh -J`), `[user@]host[:port]` separated by commas | |
| `options` | More `ssh -o` options, each `Key=Value` | `[]` |

A console of type `ssh` may also set `host`, `port`, `username` and
`identity` outside the section.

The host may use placeholders, filled when the session opens:

| Placeholder | |
| --- | --- |
| `{fip}` | The first floating (OpenStack) or public (OCI) address |
| `{ip}` | The first fixed or private address (IPv4 first) |
| `{address}` | A floating or public address, else a fixed or private one |
| `{name}` | The console's name |

Without `host`, an OpenStack server or OCI instance is reached at
`{address}`; a `vnc` or `rdp` console at its `host`, and a PiKVM at the host
of its `url`. A `command` console needs `host`.

The addresses come from [discovery](#discovery) when it lists the host,
else the provider's client is asked (`openstack server show`, `oci compute
instance list-vnics`) when the session opens. The session runs the `ssh`
client, so `~/.ssh/config`, the agent and `known_hosts` apply. In the picker
it runs inside the TUI; it cannot be opened read-only.

`[defaults.ssh]` fills in the settings the `ssh` section of a console leaves
out (for example a common `user`). It does not give a console an `ssh` view
by itself. In a `[discover.NAME]` section, `ssh` and `views` apply to every
host found.


## Discovery

A `[discover.NAME]` section adds the servers or instances a provider reports
as consoles, without writing each of them down.

```toml
[discover.cloud]
type = "openstack"
cloud = "prod"
projects = ["infra", "ci"]
include = ["web-*"]

[discover.oracle]
type = "oci"
views = ["serial", "vnc"]
```

| Setting | | Default |
| --- | --- | --- |
| `type` | `openstack` or `oci` | required |
| `include` | Names to list; `*` and `?` are wildcards | all |
| `exclude` | Names to leave out | none |
| `max_age` | Seconds before the cached answer is asked for again | `3600` |
| `projects` | OpenStack project names or IDs, `["*"]` for all of the user's. Needs a login that is not tied to one project (a password, not an application credential). With `*`, projects that cannot be listed are skipped | the cloud's own |
| `compartments` | OCI compartment OCIDs | all with instances |

Every other setting of the type applies to the consoles found (`cloud`,
`profile`, `views`, `identity`, ...), and so does `[defaults]`.

- A console is named after the server or instance; characters a name cannot
  have become `-`. When different ones share a name, each gets `@PROJECT`, or `@SECTION`
  without `projects`.
- To find hosts that no section covers, use the picker's
  [global search](usage.md#global-search).
- No server is listed twice, so written-down consoles and discovery mix. A
  `[consoles.NAME]` entry of the same type wins over the discovered server it
  names (by `server` or `instance`, or its own name) and shows its details.
  A name only matches within the same cloud or profile (or when one side sets
  none); an ID or OCID always matches. A server that several sections find is
  taken from the first one by name.
- Deleted servers are left out, stopped ones are listed.
- OCI instances are found with a resource search, which covers the region of
  the profile.

Discovery only runs the providers' listing commands.

## TUI

The graphical viewer uses the whole terminal by default. To keep its top row,
set `fullscreen = false` under `[tui]`. Override the configured preference
for one launch with `--fs` or `--no-fs`.

### Key bindings

An action listed under `[tui.keys]` replaces its default keys. A list can
contain several bindings or be empty. These settings affect the picker and
built-in graphical viewer. `Shift+Alt+Q` is reserved in the picker, viewer
and terminal consoles.

```toml
[tui.keys]
quit = ["shift-alt-q"]
open = ["enter", "o"]
graphical = ["v"]
text = ["s"]
detach = ["ctrl-]", "ctrl-5"]
restart = ["f5"]
next_view = ["f6"]
```

The remaining action names are `back`, `up`, `down`, `first`, `last`,
`filter`, `new_connection`, `refresh` (ask the discovery sources and IPMI hosts again,
`r`, `ctrl-r` and `f5`), `global_search` (search every cloud login, `ctrl-o`), `commands` (the
palette of a console's [extra commands](#extra-commands), `ctrl-k`), `help`, and `toggle_input`. Use a character, a named key such as
`up`, `esc` or `f5`, or a chord with `ctrl-`, `alt-`, or `shift-`.
