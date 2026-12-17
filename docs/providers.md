# Providers

What each console type does, and what it needs on the machine that runs
`console`. The settings are in [configuration.md](configuration.md).

## `vnc`

A host and port that speak RFB (VNC). Supported security types: none and
VNC password authentication. Encodings: Tight (with JPEG), ZRLE, zlib, raw
and CopyRect, plus the desktop-size and QEMU extended key event extensions.

The connection goes to the address the host resolved to, and without
`allow_remote` every address has to be a loopback address, so a name that
stops pointing at this machine is refused rather than followed.

Needs: nothing.

## `rdp`

The built-in terminal viewer shows the remote desktop and sends keyboard
and mouse input. RDP supports view-only and read-only sessions. The
client connects over TLS, with either Network Level Authentication
(NLA with NTLM) or TLS security. It verifies the remote certificate before
authenticating. Configure `tls_fingerprint` or `ca_file` for a server
certificate outside the public trust roots.

The viewer scales the picture to the terminal. Set `resize_remote = true`
to have the remote desktop follow the pane when the server offers the RDP
Display Control channel.

Set `clipboard = true` for text clipboard sharing when the server allows
clipboard redirection. Paste with your
terminal's usual paste shortcut. Copying inside the remote desktop writes
to the terminal clipboard through OSC 52. The terminal must allow OSC 52
clipboard writes. Text is limited to 64 KiB per copy or paste.

## `pikvm`

Connects to kvmd over HTTPS for video and keyboard and mouse input. For a
self-signed installation, configure the certificate fingerprint or the
CA certificate. If a KVM switch is configured, console selects the port
and waits for the matching GPIO indicator before showing video. Opening the
view can select the configured port even in read-only mode.

Needs: a kvmd account with access to video and, when configured, the
switch GPIO channels.

## `openstack`

A Nova server's consoles:

- **serial**: `openstack console url show --serial` gives a single-use
  console URL; `console` opens the WebSocket to the serial proxy itself and
  relays the terminal. The URL is a credential: it is never written,
  logged or shown.
- **log**: `openstack console log show`, polled every few seconds, with the
  guest's escape sequences cleaned up (colours stay).
- **auto**: serial, and the log when the cloud has no serial console for
  the server.
- **vnc**: `openstack console url show --novnc`, then RFB over the noVNC
  proxy's WebSocket, in-process (no local port).

`wss://` proxies are checked against the bundled web PKI roots and
`ca_file`; there is no way to turn verification off. The proxy must be the
host the console URL names.

Run as root through `sudo`, the `openstack` client runs as the user who
started `sudo`, so root needs no cloud credentials.

Needs: the `openstack` client (python-openstackclient) and credentials for
it (`clouds.yaml` or `OS_*`).

## `oci`

An Oracle Cloud instance's consoles, through an instance console
connection:

- **serial**: creates a console connection with your public key, waits for
  it to become active, and runs `ssh` with the connection string checked
  against the documented shape (the provider's string is never handed to a
  shell).
- **vnc**: the same connection, with an `ssh -N -L` tunnel to the
  instance's VNC port that listens on a Unix socket in a private `0700`
  directory, never on a TCP port.

The connection is tagged and owned by a small helper process that deletes
it when `console` ends, also when it is killed. OCI allows one console
connection per instance. Console deletes conflicting connections with
`--force` and waits for OCI to confirm deletion. Recovery after a
conflict has a 60-second budget that includes OCI requests. Setup reports
elapsed time while waiting and reports listing or deletion failures directly.

Needs: the `oci` CLI and its configuration, `ssh`, and an RSA identity
(OCI does not take other key types for console connections). Without a
configured or default (`~/.ssh/id_rsa`) key, a throwaway one is made for
the session.

## `command`

Any command that gives a console on a terminal: `virsh console`, `picocom /dev/ttyUSB0 -b 115200`, `ssh -t jump screen -x`.
It runs with `sh -c` and inherits the terminal.

Needs: whatever the command needs.

## `ipmi`

A BMC, through `ipmitool`: Serial over LAN as the `serial` view
(`ipmitool sol activate`, after `sol deactivate` closes a session another
client left open), and power on, off (graceful or forced), cycle and reset as built-in extra commands
(`ipmitool chassis power`). The password reaches `ipmitool` in
`IPMI_PASSWORD` (`-E`). `ipmitool`'s own escape (`~.`) ends the session too.
The picker queries matching IPMI hosts in the background for chassis power
and sensor status, shown as `ON` or `OFF` in the host list, with a limited number of concurrent requests. The selected
host has priority, and results are refreshed roughly every 30 seconds. Non-OK sensor states
appear as a warning; unavailable readings are shown as unknown. Sensor reports
depend on what the BMC exposes and are not a complete hardware diagnosis.

The `vnc` view is the screen of the BMC's web KVM, with keyboard and mouse.
The BMC is identified by its Redfish service root first, and only vendors
console knows are driven:

- **Supermicro** (X10 and X11, ATEN firmware): a login on the web
  interface, the token of its HTML5 KVM page, then ATEN's RFB dialect on a
  WebSocket with AST2100 video. The web session is logged out when the
  console closes.

Any other BMC (iDRAC, iLO, XClarity, ...) and a Supermicro firmware without
that HTML5 KVM are refused, with what the BMC said it is. The certificate is
trusted on first use unless `tls_fingerprint` or `tls_verify` say otherwise
(see [the configuration](configuration.md#ipmi)). The password goes in the
login request and a Redfish `Authorization` header, never in a URL or the
log.

Needs: `ipmitool` (the Nix package brings it).

## `scrcpy` (alias `adb`)

An Android device's screen, in the graphical viewer with touch, keyboard and
clipboard. console talks to the adb server over TCP (`127.0.0.1:5037` by
default, `adb_server` for another; the `adb` binary is not needed), pushes the
scrcpy server (a jar that ships with scrcpy) to the device, starts it with
H.264 video and control, and connects to its socket through adb. The
`ANDROID_ADB_SERVER_ADDRESS` and `ANDROID_ADB_SERVER_PORT` variables of the adb
client are honoured.

The jar must be the one of the version it is started as: the Nix package
sets `CONSOLE_SCRCPY_SERVER` and `CONSOLE_SCRCPY_VERSION` from its own scrcpy,
elsewhere set `server_jar` and `server_version` (the version of the scrcpy
the jar came from, as in `scrcpy --version`).

The video is decoded in-process by Cisco's OpenH264, built from source by the
`openh264` crate (BSD-2-Clause; the `h264` feature of `console-core`, on in
the `console` binary). A build from source does not carry Cisco's patent
licence for their binary releases: if that matters to you, build against
a system decoder instead of enabling the feature.

| On the terminal | On the device |
| --- | --- |
| left button, drag | touch (a finger), swipes |
| right button | Back (wakes the screen when it is off) |
| middle button | Home |
| wheel | scroll |
| typed characters | text, as the local layout types them |
| Enter, Tab, Esc, arrows, Home, End, Page Up/Down, Insert, Delete, F1 to F12 | the same keys |
| Ctrl or Alt with a character | the key with that modifier (Ctrl+C, Ctrl+A, ...) |
| `Alt+H` / `Alt+B` / `Alt+S` / `Alt+P` / `Alt+M` | Home / Back / App switch / Power / Menu |
| `Alt+Up` / `Alt+Down` | Volume up / down |
| `Alt+N` / `Alt+Shift+N` | open / close the notifications |
| `Alt+R` | rotate the device |
| terminal paste | set the device clipboard and paste it |

With `clipboard = true` the device clipboard also follows the viewer's (copying
on the phone puts the text where the viewer's host application can take it).
Frames are pushed: when the terminal cannot keep up, frames are dropped, never
queued. `max_size` (default 1024) is the cheapest way to make the picture
lighter.

`console devices` lists the devices the adb server knows, and
`console scrcpy:SERIAL` (or `scrcpy://SERIAL?max_size=800`) opens one without
a configuration entry.

Needs: a running adb server and a device it lists (USB debugging or wireless
debugging); the Nix package brings the scrcpy server.

## `ssh`

An SSH session through the `ssh` client, which reads `~/.ssh/config`, uses
the agent and checks `known_hosts` as usual. Every other console type can
have one as its `ssh` view; for an OpenStack server or OCI instance the
host defaults to its floating or public address. Discovery provides the
addresses; for a host it did not list, `openstack server show` and
`openstack floating ip list`, or `oci compute instance list-vnics`, are run
read-only when the session opens.

Needs: `ssh`, and the provider's client when an address has to be looked
up.
