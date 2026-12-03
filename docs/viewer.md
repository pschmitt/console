# Viewer

The graphical consoles are shown in the terminal with the
[Kitty graphics protocol](https://sw.kovidgoyal.net/kitty/graphics-protocol/).

## Terminals

The viewer draws in kitty, WezTerm, Ghostty, Konsole and TermuxPP. In a terminal it
does not recognise, it says so instead of connecting.
`CONSOLE_GRAPHICS=kitty` makes it draw anyway; `CONSOLE_GRAPHICS=off`
turns pictures off.

## tmux

Inside tmux, the pictures pass through to the terminal tmux is attached
to. That needs passthrough enabled:

```sh
tmux set -g allow-passthrough on
```

The viewer asks tmux which terminal the client runs in (its name, its
`XTVERSION` answer and its environment), so the terminal decides, not
`TERM`. After changing `allow-passthrough` or moving the session to
another terminal, `Ctrl+R` checks again. Run as root through `sudo`, the
viewer only talks to a tmux server that belongs to root or to the user who
started `sudo`.

A picture placed through tmux belongs to the terminal, not to the pane.
When the pane goes away under Console (closed, killed with its window),
Console deletes its pictures on the terminals that showed the pane last,
then exits with status 129.

## Keyboard and mouse

Keys go to the remote desktop as X keysyms. When the server takes QEMU
extended key events (QEMU, libvirt, OpenStack and OCI guests), they go as
scancodes typed on the guest's layout instead, so `keymap` (`de` or `us`)
has to match the guest. Without `keymap`, the local console's layout is
assumed.

The mouse works while the viewer has the keyboard. In view-only mode
(`view_only`, `Ctrl+T`) nothing is sent; a read-only console
(`read_only`, `--read-only`) cannot leave view-only mode.

## Size

The picture is scaled to the terminal. With `resize_remote`, the remote
desktop is asked to take the terminal's size (servers that support the
extended desktop size extension follow, others ignore it).

## Security

- A direct VNC connection that leaves the machine is unencrypted; the
  title says `UNENCRYPTED` (see `allow_remote` in
  [configuration.md](configuration.md)).
- Passwords are read when a session starts and kept in zeroized memory;
  they never appear in a message.
- What the server sends is bounded: queued pixel data, decoded images and
  messages have size limits, so a misbehaving server cannot exhaust
  memory.
