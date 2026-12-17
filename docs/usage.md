# Usage

```sh
console [OPTIONS] [TARGET]
console open [OPTIONS] TARGET
console ls [--names | --json]
console tui [--read-only]
console completions bash|zsh|fish|elvish|powershell
```

Without a target, `console` opens the [picker](#the-picker). With one, it
opens that console's first view (or the one `--mode` names) and returns its
exit status.

## Targets

A target is one of:

- **The name of a console** in the [configuration](configuration.md).
- **A URI**, for a console that is not configured:
  - `vnc://[USER@]HOST[:PORT]`
  - `rdp://[USER@]HOST[:PORT]`
  - `openstack://SERVER?cloud=NAME`
  - `oci://INSTANCE?profile=NAME`
  - `ssh://[USER@]HOST[:PORT]`

  Query parameters are settings of the configuration
  (`?views=["log"]&cloud=prod`). A password in the URI is refused.
- **Anything, with `--type`**: the host (`vnc`, `rdp`, `ssh`), server (`openstack`),
  instance (`oci`), HTTPS origin (`pikvm`) or command (`command`).

Bash, Zsh and Fish complete provider types, console names, views and settings.
View and setting suggestions narrow to the target or provider when known.

A console named like a subcommand (`ls`) is opened with `console open ls`.

## Options

| Option | |
| --- | --- |
| `-c, --config FILE` | Use FILE instead of the system's and the user's configuration (also `$CONSOLE_CONFIG`) |
| `-r, --read-only` | Never send keyboard or mouse input |
| `-m, --mode MODE` | The view to open: `vnc` (`pikvm` for a PiKVM), `rdp`, `serial`, `log`, `auto` or `ssh` (default: the console's first view) |
| `--vnc`, `--pikvm`, `--rdp`, `--serial`, `--log` (`--logs`), `--ssh` | Shorthands for `--mode MODE`; completion then offers only the consoles that have that view. `--pikvm` is a PiKVM's graphical view, and `--vnc` completes every other graphical console |
| `-t, --type TYPE` | Open TARGET as an ad-hoc console of this type |
| `--port PORT` | The VNC or RDP port |
| `--fullscreen`, `--full`, `--fs` | Hide the graphical viewer top row (default) |
| `--no-fullscreen`, `--no-full`, `--no-fs` | Show the graphical viewer top row |
| `--insecure` | Accept an unencrypted VNC connection to a host that is not on loopback |
| `-u, --username NAME` | User name, for the consoles that take one |
| `-p, --password PASSWORD` | The password itself (also `$CONSOLE_PASSWORD`) |
| `--password-file FILE` | A file whose first line is the password |
| `--password-command CMD` | A command that prints the password |
| `-o, --option KEY=VALUE` | Any other [setting](configuration.md#settings), repeatable |

`--password` on the command line is visible to every user in the process
list; prefer `--password-file`, `--password-command` or
`CONSOLE_PASSWORD`. A password given on the command line replaces the
configured one.

`-o` values are read as TOML when they are valid TOML (`-o quality=6`,
`-o 'views=["vnc"]'`) and as strings otherwise (`-o cloud=prod`).

```sh
console --type vnc --insecure -u admin --password-command 'rbw get kvm' 10.0.0.2
console --type command 'virsh console vm1'
console -o cloud=staging web-1
```

## Text consoles

Serial consoles, console logs and commands run in the current terminal.

- **OpenStack**: `Ctrl+]` detaches. With `--read-only`, nothing typed is
  sent except the detach key. The `auto` view falls back to the console
  log when the server has no serial console.
- **OCI**: an SSH session. Inside the TUI, `Ctrl+]` returns to the picker,
  `F6` switches views, and `F5` reconnects. In a standalone SSH session,
  `~.` disconnects. OCI serial cannot be opened read-only.
- **SSH**: runs the `ssh` client. Inside the TUI, `Ctrl+]` or `Esc` twice
  returns to the picker, `F6` switches views, and `F5` reconnects. A
  session that fails stays on screen until a key is pressed, so its error
  can be read. When the host's address has to be asked from the provider,
  `Ctrl+C` or `Esc` cancels. SSH cannot be opened read-only.
- **IPMI**: `ipmitool sol activate`, after closing a session left open.
  Inside the TUI, `Ctrl+]` or `Esc` twice returns to the picker, `F6`
  switches views, and `F5` reconnects; on its own, `~.` disconnects.
  It cannot be opened read-only. Its `vnc` view (KVM in the picker) is the
  BMC's web KVM in the graphical viewer, for Supermicro BMCs.
- **Command**: runs with `sh -c` until it exits. It cannot be opened read-only because the command controls the terminal.

From the picker, `Ctrl+C` or `Esc` during OCI setup returns immediately.
Console cleans up a pending connection in the background.
Open the graphical OCI console with `console --vnc NAME` or press `v` on
the OCI entry in the picker.

An explicit OpenStack `log` view stays in the TUI and refreshes every three
seconds. Scroll with the arrow keys, Page Up and Page Down, or the mouse.
`r`, `Ctrl+R` or `F5` refreshes immediately, `Ctrl+]` or `Esc` goes back, and `F6` switches views.

Direct `rbw get …` commands used for a password or OCI identity trigger an interactive
`rbw unlock` if the vault is locked.

## The graphical viewer

| Key | |
| --- | --- |
| `Ctrl+]`, `Esc` twice | Leave the viewer (quit, or back to the picker) |
| `Ctrl+T` | Toggle view-only (not for read-only consoles) |
| `F5` | Reconnect |
| `F6` | Switch to the console's next view |
| `q`, `Esc` | Leave, while view-only |

A single `Esc` goes to the remote desktop after 350 ms, or immediately before the next key.
The mouse and other guest keys go to the remote desktop. See
[viewer.md](viewer.md) for the terminals it works in.

## The picker

`console` (or `console tui`) lists the configured consoles, with entries
that do not check out marked as invalid.

`console -q TEXT` (`--query`) opens it with TEXT already typed into the
filter, so only the matching consoles are listed: `console -q edge-001`.
`console -g GROUP` (`--group`) lists only the consoles whose `group` is
GROUP (case does not matter); the filter then searches within them.

### One OpenStack project

```sh
console --os-project lab
console tui --os-project lab --os-cloud prod
```

`--os-project PROJECT` (a name or an ID) lists the servers of that project
only: the configured consoles and `[discover]` sections are ignored. The cloud
is `--os-cloud`, else `$OS_CLOUD`, else that of the configured OpenStack
discovery or defaults. `[defaults]`, key bindings and the settings of an
OpenStack `[discover]` section (views, ...) still apply. The list is cached
and refreshed like [discovered hosts](#discovered-hosts). The login must be
able to reach the project.

Shell completion offers the clouds of `clouds.yaml` for `--os-cloud`, and for
`--os-project` the projects the last [global search](#global-search) found
(of the `--os-cloud` cloud, else of `$OS_CLOUD`). Open the global search once
to fill that list; it is refreshed whenever the search runs again.

| Key | |
| --- | --- |
| `↑` `↓`, `j` `k`, `g` `G` | Move |
| `Enter` | Open the console's first view |
| `Tab`, `Shift+Tab` | Switch between the host list and the views pane |
| `←`, `→` | Focus the host filter or the Details pane, respectively |
| `↑`, `↓`, then `Enter` in the views pane | Select and open a specific view |
| `v` | Open its graphical view |
| `s` | Open its text view |
| `Ctrl+P` | Focus the filter field below the host list |
| `r`, `Ctrl+R`, `F5` | Refresh discovery and IPMI status (`r` types while the filter has the keys) |
| `Ctrl+N` | Open a one-off connection |
| `Ctrl+K` | Open the palette of the console's [extra commands](configuration.md#extra-commands) (`Enter` runs one); a command's own `key` runs it directly |
| `q` outside the filter, `Esc` with an empty filter, `Ctrl+C` | Quit |
| `Shift+Alt+Q` | Quit Console from the picker or a console view |
| `?` | Show the current key bindings |

Click a host or view to select it. Double-click a host to open its default
view or double-click a view to open it directly. The picker puts the panels side by
side in short terminals and lets Tab switch panels when only one fits.
The host list starts at 24 columns when space permits and grows to fit
longer names. Drag the divider to resize the panes.
The selected-console pane shows the
provider type. The filter field starts focused and narrows the list as you
type. Use the arrow keys and Enter to open a match. Esc clears the filter.
The hosts are grouped by type, configured ones first, then those of each
`[discover]` section; a dot after a discovered host shows its state (green:
running, grey: stopped, red: failed). The bottom row shows the main keys
when space permits. Press `?` for the full key guide.

For a one-off connection, enter a host or `host:port` for VNC, or a URI such
as `rdp://example.com`, `oci://web-1`, or `openstack://web-1?cloud=lab`.
Use an HTTPS origin for PiKVM. Enter connects and Esc closes the dialog.
For unencrypted remote VNC, explicitly add `?allow_remote=true`.

OCI serial, SSH and OpenStack log views stay inside the picker terminal.
`console tui --read-only` opens consoles that support read-only mode.

## Discovered hosts

The consoles of the [`[discover]` sections](configuration.md#discovery) come
from a cache, `$XDG_CACHE_HOME/console/discovery.json`
(`~/.cache/console/...`), so nothing waits for a cloud:

- The picker opens at once and asks the sources that are older than their
  `max_age`, or failed, in the background. Each one shows up when it
  answers. `r`, `Ctrl+R` or `F5` (`refresh`) asks all of them again.
- At most two provider clients run at once, at the lowest CPU priority.
  Closing the picker stops them.
- `console ls` and shell completion only read the cache.
  `console ls --refresh` asks every source and waits.
- `console NAME` asks the providers, and waits, only when NAME is not known.

The Details pane shows what the provider reports about a server: status,
floating and fixed addresses, flavor or shape, disks, volumes, image, zone
and project. This also applies to a configured console that names a
discovered server. The picker's filter searches these values too. A source
that cannot be reached keeps its cached hosts, marked as outdated.

## Global search

`Ctrl+O` (`global_search`) opens a view of the hosts that the picker does
**not** list. It searches everything your logins can see, whatever the
configuration says:

- every cloud of `clouds.yaml`, and each project its user has (a project
  reached by several clouds is listed once; a login tied to one project
  lists that one);
- every profile of the OCI configuration file, with a resource search (the
  profile's region).

Type to filter by name, project, cloud or ID. Hosts appear as each project
answers. `Enter` opens the selected host, `Tab` picks another connection,
`Ctrl+R` searches again and `Esc` goes back, which stops the search. Details
are asked for the host you rest on. A host gets the settings (views, keys,
...) of a `[discover]` section of its type, preferably one for its account.

Results are cached (`search.json` next to the discovery cache); opening the
view again shows them at once and only searches again after an hour. At most
two provider clients run at a time, at the lowest CPU priority.

## Listing

`console ls` prints a table of the configured consoles and exits with 1
when one of them is invalid. `--names` prints the names only, `--json` one
JSON object per console (`name`, `type`, `views`, `read_only`,
`description`, or `error`).

Provider icons appear in the list, picker, and completion menus that
support display labels. Set `CONSOLE_ICONS=0` or `NO_NERD_FONTS=1` for
plain labels. `ls --names`, `ls --json`, and inserted completion values
use plain names.

The `ls` table uses color in a terminal. Set `NO_COLOR=1` for plain text,
or `FORCE_COLOR=1` to keep the table colors when piping it.

## Environment

| Variable | |
| --- | --- |
| `CONSOLE_CONFIG` | The configuration file (like `--config`) |
| `CONSOLE_PASSWORD` | The password (like `--password`) |
| `CONSOLE_GRAPHICS` | `kitty` to draw pictures in a terminal that is not recognised, `off` never to |
| `CONSOLE_VNC_TRACE` | Report what the viewer learns about the server on stderr |
