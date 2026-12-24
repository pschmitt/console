# Changelog

## Unreleased

- OCI consoles name themselves in the user agent of their requests, which OCI's audit log records. With a key in `~/.config/console/oci-signing-key` (or `CONSOLE_OCI_SIGNING_KEY_FILE`) the tag is signed, so a watcher such as maoline can tell your consoles from someone else's.

- IronRDP 0.19: building Console and `console-core` now needs Rust 1.94 (was 1.89). RDP connections negotiate as before.

- IPMI consoles also have built-in **Force off**, **Power cycle** and **Reset** commands, and the `ON`/`OFF` marker is checked again after a power command.

- `r` refreshes the picker (also `Ctrl+R` and `F5`; while typing in the filter `r` is text) and the OpenStack log view. A refresh now also asks the IPMI hosts for their status again. `r` can no longer be an extra command's key.

- IPMI hosts show a green `ON` or a red `OFF` in the host list and in Details.

- Prefetch power and sensor status for matching IPMI hosts in parallel, prioritizing the selected host.

- Show IPMI chassis power and sensor warnings in the selected host's details.

- Add the `scrcpy` console type (alias `adb`): an Android device's screen in the graphical viewer, with touch, keyboard and clipboard, through the adb server (spoken to directly over TCP) and scrcpy's server, decoded with OpenH264 (the `h264` feature of `console-core`). `console scrcpy:SERIAL` opens one ad hoc, `console devices` lists them, and `console-core` embedders get `VncSource::Scrcpy` and the `scrcpy` module. The new type and its settings (`serial`, `adb_server`, `server_jar`, `server_version`, `max_size`, `bit_rate`, `max_fps`) are unknown to older readers of the configuration, such as luks-ssh-unlock.

- Add `-q`/`--query TEXT`: open the picker with TEXT typed into its filter.
- Add `-g`/`--group GROUP`: the picker lists only the consoles of that group.
- `ipmi` consoles get a `vnc` view (KVM): the BMC's web KVM in the graphical viewer, with keyboard and mouse. The BMC is identified through Redfish and only Supermicro (X10/X11, ATEN HTML5 iKVM, AST2100 video) is driven; others are refused by name. The view needs `username`. Its certificate is trusted on first use (`known_bmcs` in console's state directory) unless `tls_fingerprint` pins one.
- Add `tls_verify = false` for `pikvm` and the `ipmi` web KVM: accept any certificate.
- TLS connections (PiKVM, RDP, the BMC web KVM) accept TLS 1.2 servers too; only TLS 1.3 was built in.
- Reconnect (`restart`) is `F5` only: `Ctrl+R` reached the remote shell's history search too often. Set `restart = ["ctrl-r", "f5"]` under `[tui.keys]` to get it back.
- IPMI Serial over LAN runs in a pane of the TUI, like SSH: Esc Esc (or the detach key) goes back to the picker.
- Consoles take `group`, which the picker lists them under, and `metadata`, a table of your own labels (strings, numbers, booleans, lists) that the Details pane shows and the search matches.
- `ipmi` consoles take `cipher_suite` (`ipmitool -C`), for BMCs that refuse `ipmitool`'s default cipher suite.
- The loading screen shows what the start command prints, in a box that follows its last lines, and keeps it on screen when the command fails.
- Colour the server status (running, stopped, failed, in between) in the Details pane, and show its dot in the global search list too.
- Add the `ipmi` console type: Serial over LAN through `ipmitool` (`host`, `port`, `username`, a password source, `interface`), and `ipmi://USER@BMC:PORT` URIs.
- OpenStack, OCI and IPMI consoles get built-in extra commands: Power on and Power off (graceful). `power_commands = false` leaves them out.
- Add `extra_commands`: named commands per console (power on, power off, …), run in the background from the picker, from a palette on `Ctrl+K` (`commands` in `[tui.keys]`) or with a key of their own.
- Add `wait_for` and `wait_timeout`: after `start_command`, wait until a `host:port` or URL accepts connections (for a machine that was just powered on) before the session opens.
- `console NAME` shows the start command, the `wait_for` wait and the stop command on the loading screen of the viewer instead of plain lines.
- Fix `console NAME --ssh` (and `--mode ssh`) saying a configured console has no ssh view: the `[consoles.NAME.ssh]` section was lost when the command-line options were applied. A user `[defaults]` likewise no longer drops the system's `[defaults.ssh]`.

- `--os-project` completes the projects the last global search found, of the `--os-cloud` (or `$OS_CLOUD`) cloud.
- `--os-cloud` and `-o cloud=` complete the clouds of `clouds.yaml` (the configured `clouds_file`, `$OS_CLIENT_CONFIG_FILE` and the standard locations).

- Closing or killing the tmux pane Console runs in no longer leaves its picture on the terminal.

- Rename `--view` to `--mode` (`-m`).

- Add `--pikvm` (and `--view pikvm`) for a PiKVM's graphical view; `--vnc` no longer completes PiKVMs.

- Add `--rdp`, `--serial`, `--log` (`--logs`) and `--ssh`, like `--vnc`; with one of them (or `--view`), name completion offers only the consoles that have that view.
- In the picker, start commands run behind the loading screen instead of freezing it (Ctrl+C or Esc cancels them), and stop commands run in the background while the picker is back, with a "cleaning up" note in its status line. Ctrl+C while a graphical console connects goes back to the picker instead of quitting Console.

- Restyle the TUI: framed, rounded panes; hosts grouped by type and discovery section with counts and state dots; a Details pane with the host's state, section rules and a ▶ on the chosen connection; key hints on the bottom row; and matching header and key bars on the serial, SSH and log panes and in the global search.

- Add SSH sessions: the `ssh` console type, and an `ssh` view for every other console (an `ssh` section with `host`, `port`, `user`, `identity`, `jump` and `options`). OpenStack servers and OCI instances are reached at their floating or public address by default; `{fip}`, `{ip}`, `{address}` and `{name}` build other hosts. In the picker the session runs inside the TUI, and `ssh://USER@HOST:PORT` opens one ad hoc.
- A failed embedded terminal session (OCI serial, SSH) stays on screen until a key is pressed, so its last output can be read.

- Add `--os-project` (with `--os-cloud`) to list the servers of one OpenStack project in the picker, ignoring the configured consoles.

- Fix discovery using up the CPU: run at most two provider clients, at the lowest priority, and stop them when the picker closes.

- Add a global search view on `Ctrl+O`: hosts the picker does not list, from every cloud in `clouds.yaml`, all their projects and every OCI profile.
- Long host names no longer squeeze the Details pane.

- Add `[discover]` sections: list OpenStack servers (also across projects) and OCI instances as consoles, cached and refreshed in the background.
- Show addresses, flavor or shape, disks and other server details in the picker’s Details pane; `Ctrl+R` or `F5` refreshes them.
- Add `console ls --refresh` and the OpenStack `project_id` setting.

- Add the OCI `rsa_bits` setting for the throwaway key size, 4096 by default.

- Use a throwaway RSA key for OCI consoles when no identity is configured and `~/.ssh/id_rsa` is missing.

- Give the picker a slate and teal palette, with a host count and styled shortcut keys.

- Show picker shortcuts at the bottom of Details when space permits.

- Show colored provider icons before hostnames in the picker.
- Label PiKVM’s graphical connection KVM in the picker.

- Add Left and Right pane navigation and restore the Hosts and Details titles.

- Open a one-off connection from the picker with Ctrl+N.
- Give the host list and filter at least 24 columns by default when space permits.
- Group the selected host’s views under Connections, with a blank line above the heading when space permits.
- Color the provider icon in Type and render its label in the normal text color.

- Add `--vnc` as shorthand for `--view vnc`.
- Use Shift+Alt+Q to quit the picker or any console view.
- Keep OCI serial and OpenStack log views inside the TUI.
- Return to the host list immediately when cancelling OCI setup.
- Open the default view by double-clicking a host, or double-click a specific view. Tab and Enter also work.
- Remove picker borders and show details beside the host list in short terminals.
- Let the mouse resize the picker panes and show provider type in the details pane.
- Start the picker with its inline host filter focused. Ctrl+P returns focus to the filter.

- Always replace conflicting OCI console connections, bound recovery time and report deletion failures directly.

- Recognize TermuxPP interactive sessions as Kitty graphics terminals.
- Give rbw the terminal to unlock before opening a console that uses a direct `rbw get` command.

- Press Escape twice to leave a graphical console and return to the picker.
- Show cancellable OCI serial setup progress inside the picker before handing off to SSH.

- RDP prompts for a password when the entry has no configured password source.
- Publish the initial RDP desktop size so the viewer can draw the first frame.
- Ctrl+C cancels a graphical console while its first frame is pending.

- OCI console identities can use an SSH agent and a public key command, including rbw.

- Color the terminal console table by provider and highlight read-only and invalid entries.

- Show Nerd Font provider icons in listings, the picker, and supported shell completion menus.
- Select and open picker rows with the mouse, scroll the list, and click the search field.

- RDP supports opt-in text clipboard sharing and remote desktop resizing.

- Graphical views hide the top row by default. Set `tui.fullscreen` or pass `--fs` / `--no-fs`.
- Shell completions offer provider types and context-aware views and settings.
- `--insecure` replaces `--allow-remote` for direct VNC. The older flag remains an alias.

- The console picker shows provider labels, search, selected console details and a keybinding guide.
- Configure picker and viewer keys in `[tui.keys]`.
- Interactive progress uses compact provider labels and shorter OCI messages.

- Open RDP desktops in the built-in terminal viewer from named consoles, the picker or an
  `rdp://` URI.
- Run optional `start_command` and `stop_command` hooks around a console
  session to power equipment on and off or manage an SSH tunnel.

- First version, extracted from
  [luks-ssh-unlock](https://github.com/pschmitt/luks-ssh-unlock): the
  `console` binary and the `console-core` library.
- One configuration file (`~/.config/console/config.toml`, after
  `/etc/console/config.toml`) with named consoles of type `vnc`,
  `openstack`, `oci` and `command`, and `[defaults]`.
- `console NAME`, `console ls`, the picker, ad-hoc consoles from
  `vnc://`, `openstack://` and `oci://` URIs or `--type`, `--read-only`,
  `--view` and `-o KEY=VALUE`.
- Passwords from `password_file`, `password_command`, `--password` or
  `CONSOLE_PASSWORD`.
- `CONSOLE_GRAPHICS` replaces `LUKS_SSH_UNLOCK_GRAPHICS`, which still
  works.
- NixOS and Home Manager modules (`programs.console`).
- PiKVM video and HID over HTTPS, including optional GPIO switch selection.
- New OCI connections use the `console` tag. The supervisor still recognizes connections bearing the legacy tag.
- Bash and Zsh complete configured console names.
