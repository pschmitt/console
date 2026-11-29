# Library

`console-core` is the library behind the `console` binary. Other tools
(such as [luks-ssh-unlock](https://github.com/pschmitt/luks-ssh-unlock))
use it to read the same configuration and to embed the viewer.

```toml
[dependencies]
console-core = { git = "https://github.com/pschmitt/console" }
```

| Feature | |
| --- | --- |
| `viewer` (default) | The ratatui VNC pane and the Kitty renderer |

## Modules

| Module | |
| --- | --- |
| `config` | Read the configuration, resolve a console by name |
| `endpoint` | Checked graphical endpoints, `Secret` |
| `serial` | Run an OpenStack serial console or console log on the terminal |
| `oci` | Run an OCI serial console; `oci::vnc` opens the graphical tunnel |
| `openstack` | Console URLs and the WebSocket transport |
| `viewer` | `Viewer`, the ratatui pane for a graphical console |
| `progress` | The progress protocol between a console command and a dashboard |
| `vnc` | The RFB client |

## Resolving a console

```rust
use console_core::{Config, Target};

let config = Config::load(None)?;
let console = config.console("web-1")?;
match &console.view(None)?.target {
    Target::Vnc(endpoint) => { /* show it in a Viewer */ }
    Target::Rdp(endpoint) => { /* open it with FreeRDP */ }
    Target::OpenstackSerial { console: os, mode } => {
        console_core::serial::run_openstack(os, *mode, console.read_only)?;
    }
    Target::OciSerial(opts) => {
        console_core::oci::run(opts)?;
    }
    Target::Command(command) => { /* sh -c command */ }
}
```

`config::Entry` is one entry as written; `Entry::resolve` checks it.
A tool that keeps its own configuration can store entries of the same
shape (TOML or JSON) and resolve them the same way. Resolution only reads
the lifecycle command settings. The CLI runs the commands around its own
sessions.

## Embedding the viewer

`viewer::Viewer` owns a session and its picture. In the host's event loop:

```rust
use console_core::viewer::{PaneOptions, Viewer};

let mut viewer = Viewer::new(endpoint);
loop {
    viewer.start();                         // connects once graphics are known
    viewer.pump();                          // take what the session produced
    terminal.draw(|f| {
        viewer.draw(f, area, &PaneOptions { title: " web-1 ", ..Default::default() });
    })?;
    viewer.draw_image();                    // after the frame's text
    // keys: viewer.send_key(code, mods); mouse: viewer.mouse(event)
    // terminal resize: viewer.resized(); losing focus: viewer.release()
}
viewer.shutdown(true);                      // closes OCI tunnels, removes images
```

The session runs on its own thread with bounded queues, so a slow or
stalled desktop never blocks the host's loop.

## Progress protocol

Console commands started by a dashboard report their progress in private
OSC sequences when the dashboard sets `CONSOLE_TUI=1`:
`ESC ] 777 ; console ; status ; TEXT BEL`, `… ; ready BEL` and
`… ; readonly BEL`. `progress::scan` takes them out of the output and
reports them. Run by hand, the steps are plain lines on stderr.
