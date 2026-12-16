//! The built-in VNC viewer as a ratatui pane: starting and stopping the
//! session, turning its events into pixels, drawing the picture, and
//! forwarding the keyboard and the mouse.
//!
//! The network side lives in [`session`] and runs on its own thread; the
//! picture is drawn by [`graphics`] with the terminal's graphics protocol,
//! after the text of each frame ([`Viewer::draw_image`]).
//!
//! A host application keeps one [`Viewer`] per graphical console and calls,
//! in its event loop:
//!
//! * [`Viewer::start`] when the pane is shown, [`Viewer::stop`] when not;
//! * [`Viewer::pump`] once per turn, before drawing;
//! * [`Viewer::draw`] inside `Terminal::draw`, then [`Viewer::draw_image`];
//! * [`Viewer::send_key`] and [`Viewer::mouse`] while the pane has the
//!   keyboard, [`Viewer::release`] when it loses it;
//! * [`Viewer::resized`] on a terminal resize, [`Viewer::shutdown`] at exit.

pub mod graphics;
pub mod session;

/// Set by SIGHUP once [`clean_up_on_hangup`] is installed.
static HUNG_UP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static HANGUP_PIPE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

extern "C" fn on_hangup(_: libc::c_int) {
    HUNG_UP.store(true, std::sync::atomic::Ordering::SeqCst);
    let fd = HANGUP_PIPE.load(std::sync::atomic::Ordering::SeqCst);
    if fd >= 0 {
        // SAFETY: write(2) is async-signal-safe; one byte to our own pipe.
        unsafe { libc::write(fd, b"h".as_ptr().cast(), 1) };
    }
}

/// When the terminal hangs up (a closed tmux pane, a killed window), delete
/// the pictures from the terminals that showed them, then exit with 129 as
/// SIGHUP would have. Without this, a picture placed through tmux stays on
/// the terminal, over whatever comes next.
pub fn clean_up_on_hangup() {
    static INSTALLED: std::sync::Once = std::sync::Once::new();
    INSTALLED.call_once(|| {
        let mut fds = [0; 2];
        // SAFETY: pipe2 fills the two descriptors on success.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return;
        }
        let [read, write] = fds;
        HANGUP_PIPE.store(write, std::sync::atomic::Ordering::SeqCst);
        let spawned = std::thread::Builder::new()
            .name("hangup".to_owned())
            .spawn(move || {
                let mut byte = 0u8;
                // SAFETY: a blocking read of one byte from our own pipe.
                while unsafe { libc::read(read, (&raw mut byte).cast(), 1) } != 1 {}
                graphics::renderer::forget_images();
                // SAFETY: _exit ends the process at once, as SIGHUP would.
                unsafe { libc::_exit(128 + libc::SIGHUP) };
            });
        if spawned.is_err() {
            return;
        }
        // SAFETY: plain sigaction(2) with an async-signal-safe handler.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_hangup as extern "C" fn(libc::c_int) as libc::sighandler_t;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(libc::SIGHUP, &action, std::ptr::null_mut());
        }
    });
}

/// Did the terminal hang up? Then [`graphics::renderer::forget_images`] has
/// run, or runs now: for a caller about to exit on the error the hang-up
/// caused, before the cleanup thread got to it.
pub fn hung_up() -> bool {
    let hung_up = HUNG_UP.load(std::sync::atomic::Ordering::SeqCst);
    if hung_up {
        graphics::renderer::forget_images();
    }
    hung_up
}

use std::io::{self, Write};
use std::time::{Duration, Instant};

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};

use self::graphics::renderer::Rect as ImageRect;
use self::graphics::{PaneRect, Renderer};
use self::session::{Event, Session, graphics_context_problem};
use crate::endpoint::{VncEndpoint, VncSource};
use crate::vnc::keymap::Layout;
use crate::vnc::{Input, Pointer, ScreenLayout};

/// Events and pixel bytes taken from a session per turn of the loop.
const EVENTS: usize = 64;
const BYTES: usize = 8 << 20;
/// How long a tmux session gets to say whether it passes images through.
const TMUX_PROBE: Duration = Duration::from_secs(2);
/// How long the pane size has to hold still before the remote desktop is
/// asked to follow it (only with `resize_remote`).
const RESIZE_DELAY: Duration = Duration::from_millis(400);
/// Smallest size worth asking a remote desktop for.
const RESIZE_MIN: u16 = 160;

/// Set to trace what the viewer learns about the server.
pub const TRACE_ENV: &str = "CONSOLE_VNC_TRACE";

/// Shown when the terminal cannot display the picture and nothing more
/// specific is known (outside tmux the reason is always known).
const NO_GRAPHICS: &str = "This terminal cannot show the remote desktop: it needs the Kitty graphics protocol (kitty, WezTerm, Ghostty or Konsole). Inside tmux, also enable `allow-passthrough`.";

/// Shown when tmux did not answer in time: it is not installed, or the
/// session is not reachable from here.
const NO_TMUX_ANSWER: &str = "Could not ask tmux about the terminal (is `tmux` on PATH, and is the session reachable?). Press F5 to try again, or set CONSOLE_GRAPHICS=kitty if the terminal behind tmux shows images.";

fn running_as_root() -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

fn image_rect(r: crate::vnc::Rect) -> ImageRect {
    ImageRect::new(r.x, r.y, r.width, r.height)
}

fn contains(r: Rect, x: u16, y: u16) -> bool {
    x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height
}

/// A right-aligned hint goes on a pane's title line only when it fits beside
/// the title, which must stay readable.
pub fn hint_fits(width: u16, title: usize, hint: &str) -> bool {
    title + hint.chars().count() + 4 <= usize::from(width)
}

/// Draw a loading screen in the middle of AREA.
pub fn render_loading(f: &mut Frame, area: Rect, lines: Vec<Line<'static>>) {
    let top = area.height.saturating_sub(lines.len() as u16) / 2;
    let area = Rect {
        y: area.y + top,
        height: area.height - top,
        ..area
    };
    f.render_widget(
        Paragraph::new(lines).centered().wrap(Wrap { trim: true }),
        area,
    );
}

/// The live session (at most one per viewer).
struct Run {
    session: Session,
    /// The first pixels have arrived: the image can be drawn.
    framed: bool,
    layout: Option<ScreenLayout>,
    /// Pointer buttons held on the remote desktop, and where it is.
    buttons: u8,
    pointer: (u16, u16),
    /// The pane size wanted by the remote desktop, and since when; the last
    /// size that was asked for.
    resize: Option<((u16, u16), Instant)>,
    resized: Option<(u16, u16)>,
    /// The guest's keyboard layout, and whether the server takes scancodes
    /// (keys then go as the guest's layout types them).
    keymap: Layout,
    scancodes: bool,
    /// When the session was started, for the loading screen.
    started: Instant,
}

/// How the host application wants the pane drawn.
#[derive(Debug, Clone, Default)]
pub struct PaneOptions<'a> {
    /// The pane's title.
    pub title: &'a str,
    /// The keyboard and mouse go to the remote desktop.
    pub captured: bool,
    /// The border when the pane does not have the keyboard.
    pub border: Style,
    /// Something (a dialog) covers the pane: the picture is taken off.
    pub obscured: bool,
    /// The pane fills the terminal: the picture is placed directly, also
    /// outside tmux.
    pub fullscreen: bool,
    /// The key that gives the keyboard back to the host application.
    pub detach_key: &'a str,
    /// Other views can be switched to (F6).
    pub more_views: bool,
}

/// Shortcut labels supplied by hosts with configurable bindings.
pub struct KeyHints {
    pub toggle_input: String,
    pub restart: String,
    pub cancel: String,
    pub next: String,
    pub exit: String,
}

impl Default for KeyHints {
    fn default() -> Self {
        Self {
            toggle_input: "Ctrl+T".into(),
            restart: "F5".into(),
            cancel: String::new(),
            next: "F6".into(),
            exit: String::new(),
        }
    }
}

/// A graphical console in a pane.
pub struct Viewer {
    keys: KeyHints,
    chrome: bool,
    endpoint: VncEndpoint,
    run: Option<Run>,
    /// Terminal graphics were looked for since the viewer last (re)started.
    checked: bool,
    /// When the terminal was first asked about graphics (inside tmux that is
    /// answered by a background thread, a moment later).
    probing: Option<Instant>,
    /// What was found, or why the viewer cannot draw.
    transport: Option<graphics::Transport>,
    problem: Option<String>,
    renderer: Option<Renderer>,
    /// A renderer that was let go of, whose images are deleted at the next draw.
    retired: Option<Renderer>,
    /// The inside of the pane the image goes in; set while drawing a frame,
    /// and only when the image is to be seen.
    area: Option<Rect>,
    /// The image is drawn with Unicode placeholders, not placed.
    placeholders: bool,
    /// Drawing waits for the rate limit.
    more: bool,
    /// The keyboard toggle (`Ctrl+T`), which wins over the configuration.
    view_only: Option<bool>,
    /// What the pane says: the current step, or why the session ended.
    note: String,
    remote_clipboard: Option<String>,
    /// The last session ended; it is not started again until a restart.
    ended: Option<Instant>,
    /// The next start makes room whatever the configuration says (OCI).
    force: bool,
}

impl Viewer {
    pub fn new(endpoint: VncEndpoint) -> Self {
        Self {
            keys: KeyHints::default(),
            chrome: true,
            endpoint,
            run: None,
            checked: false,
            probing: None,
            transport: None,
            problem: None,
            renderer: None,
            retired: None,
            area: None,
            placeholders: false,
            more: false,
            view_only: None,
            note: String::new(),
            remote_clipboard: None,
            ended: None,
            force: false,
        }
    }

    /// Show or hide the graphical viewer's top row.
    pub fn set_chrome(&mut self, chrome: bool) {
        self.chrome = chrome;
    }

    pub fn set_key_hints(&mut self, keys: KeyHints) {
        self.keys = keys;
    }

    pub fn endpoint(&self) -> &VncEndpoint {
        &self.endpoint
    }

    /// A session is running (connecting, or showing the desktop).
    pub fn running(&self) -> bool {
        self.run.is_some()
    }

    /// The desktop is on the screen.
    pub fn framed(&self) -> bool {
        self.run.as_ref().is_some_and(|r| r.framed)
    }

    /// The last session ended, and why (`None` while one runs or none was
    /// started).
    pub fn ended(&self) -> Option<&str> {
        self.ended.map(|_| self.note.as_str())
    }

    pub fn clipboard_enabled(&self) -> bool {
        !self.endpoint.read_only
            && match &self.endpoint.source {
                VncSource::Rdp(rdp) => rdp.clipboard,
                VncSource::Scrcpy(scrcpy) => scrcpy.clipboard,
                _ => false,
            }
    }

    /// Submit text from an explicit terminal paste.
    pub fn paste(&mut self, text: String) {
        if self.view_only() || !self.clipboard_enabled() {
            return;
        }
        if let Some(run) = &self.run {
            run.session.send(Input::Clipboard(text));
        }
    }

    /// Take the latest text copied from the remote desktop.
    pub fn take_clipboard(&mut self) -> Option<String> {
        self.remote_clipboard.take().filter(|_| !self.view_only())
    }

    /// Does the keyboard stay with the host application?
    pub fn view_only(&self) -> bool {
        self.endpoint.read_only || self.view_only.unwrap_or(self.endpoint.view_only)
    }

    /// Flip view-only (`Ctrl+T`); not possible for a read-only console.
    /// Returns the new state.
    pub fn toggle_view_only(&mut self) -> bool {
        if !self.endpoint.read_only {
            self.view_only = Some(!self.view_only());
            if self.view_only() {
                self.release();
            }
        }
        self.view_only()
    }

    /// How long the event loop may wait for input.
    pub fn poll_ms(&self) -> u64 {
        if self.more {
            5
        } else if self.run.is_some() {
            20
        } else {
            150
        }
    }

    /// Let go of the session: it stops by itself, without waiting for it,
    /// and the picture is taken off the screen.
    pub fn stop(&mut self) {
        self.run = None;
        self.retire();
    }

    /// Start again (`F5`): terminal graphics are looked for once
    /// more, and the connection is made anew.
    pub fn restart(&mut self) {
        self.stop();
        self.force = true;
        self.checked = false;
        self.probing = None;
        self.ended = None;
        self.note.clear();
        // The user may have just set `allow-passthrough` or moved the tmux
        // session to another terminal: ask tmux again.
        graphics::transport::recheck();
        self.start();
    }

    /// Let go of the renderer; its images go away at the next draw.
    fn retire(&mut self) {
        if let Some(r) = self.renderer.take() {
            self.retired = Some(r);
        }
        self.area = None;
        self.placeholders = false;
        self.more = false;
    }

    /// Start the session, unless one is running or the last one ended (that
    /// stays as it is until a restart). Call it every turn while the pane is
    /// shown: the terminal check inside tmux takes a moment.
    pub fn start(&mut self) {
        if self.run.is_some() || self.ended.is_some() {
            return;
        }
        if !self.checked {
            self.transport = None;
            self.problem = graphics_context_problem();
            if self.problem.is_none() {
                // Right after a restart the old answer may predate the user's
                // change of `allow-passthrough`: wait for the new one.
                let in_tmux = graphics::transport::in_tmux();
                let since = *self.probing.get_or_insert_with(Instant::now);
                if in_tmux
                    && !running_as_root()
                    && graphics::transport::recheck_pending()
                    && since.elapsed() < TMUX_PROBE
                {
                    return;
                }
                self.transport = graphics::detect();
                if self.transport.is_none() {
                    // A known reason is shown at once. Inside tmux the answer
                    // comes from a background thread, a moment after the
                    // question (never as root: it does not ask there).
                    let reason = graphics::unsupported_reason();
                    let asking = in_tmux && !running_as_root();
                    if reason.is_none() && asking && since.elapsed() < TMUX_PROBE {
                        return;
                    }
                    self.problem = Some(reason.unwrap_or_else(|| {
                        if asking { NO_TMUX_ANSWER } else { NO_GRAPHICS }.to_string()
                    }));
                }
            }
            self.checked = true;
        }
        if let Some(problem) = self.problem.clone() {
            // Do not connect to a desktop that cannot be shown.
            self.ended = Some(Instant::now());
            self.note = problem;
            return;
        }
        let Some(transport) = self.transport else {
            return;
        };
        let mut endpoint = self.endpoint.clone();
        // A restart makes room whatever the configuration says.
        if std::mem::take(&mut self.force)
            && let VncSource::Oci(oci) = &mut endpoint.source
        {
            oci.keep_others = false;
        }
        self.ended = None;
        self.note = endpoint.first_step();
        self.renderer = Some(Renderer::new(transport));
        let keymap = endpoint.keymap.unwrap_or_else(Layout::detect);
        self.run = Some(Run {
            keymap,
            scancodes: false,
            started: Instant::now(),
            session: Session::start(endpoint),
            framed: false,
            layout: None,
            buttons: 0,
            pointer: (0, 0),
            resize: None,
            resized: None,
        });
    }

    /// Take what the session has produced since the last turn of the loop.
    pub fn pump(&mut self) {
        let input_enabled = !self.view_only();
        let clipboard = input_enabled && self.clipboard_enabled();
        let Some(run) = self.run.as_mut() else { return };
        let renderer = &mut self.renderer;
        let mut ended = None;
        let mut note = None;
        let mut dropped = false;
        for event in run.session.drain(EVENTS, BYTES) {
            match event {
                Event::Resolution(w, h) => {
                    if let Some(r) = renderer.as_mut() {
                        r.resize_framebuffer(u32::from(w), u32::from(h));
                    }
                }
                // The pane counts as showing a picture only once pixels have
                // been taken into the framebuffer: an update that arrives
                // before the desktop's size, or lies outside it, is dropped
                // and must not make an empty pane look "live".
                Event::Bgra(rect, data) => {
                    if let Some(r) = renderer.as_mut() {
                        let taken = r.apply_bgra(image_rect(rect), &data).is_some();
                        run.framed |= taken;
                        dropped |= !taken;
                    }
                }
                Event::Rgb(rect, data) => {
                    if let Some(r) = renderer.as_mut() {
                        let taken = r.apply_rgb(image_rect(rect), &data).is_some();
                        run.framed |= taken;
                        dropped |= !taken;
                    }
                }
                Event::Copy { dst, from } => {
                    if let Some(r) = renderer.as_mut() {
                        r.apply_copy(image_rect(dst), from);
                    }
                }
                Event::Layout(layout) => run.layout = Some(layout),
                Event::Clipboard(text) if clipboard => self.remote_clipboard = Some(text),
                Event::Clipboard(_) => {}
                Event::Scancodes => {
                    if std::env::var_os(TRACE_ENV).is_some() {
                        eprintln!("[{TRACE_ENV}] the server takes scancodes");
                    }
                    run.scancodes = true;
                }
                Event::Status(s) => note = Some(s),
                Event::Ended(reason) => {
                    ended = Some(reason);
                    break;
                }
            }
        }
        // The remote desktop is asked to follow the pane once the pane has
        // held still for a moment (only with `resize_remote`).
        if input_enabled
            && ended.is_none()
            && let Some((want, since)) = run.resize
            && since.elapsed() >= RESIZE_DELAY
            && let Some(layout) = &run.layout
            && let [screen] = layout.screens.as_slice()
        {
            let mut screen = *screen;
            screen.width = want.0;
            screen.height = want.1;
            if run.session.send(Input::Resize {
                width: want.0,
                height: want.1,
                screens: vec![screen],
            }) {
                run.resized = Some(want);
                run.resize = None;
            }
        }
        if note.is_none() && dropped && !run.framed {
            note = Some(
                "the desktop sent pixels that do not fit its reported size; waiting for a usable picture"
                    .to_string(),
            );
        }
        if let Some(note) = note {
            self.note = note;
        }
        if let Some(reason) = ended {
            self.ended = Some(Instant::now());
            self.note = reason.unwrap_or_else(|| "the connection was closed".to_string());
            self.run = None;
            self.retire();
        }
    }

    /// Remember the size the remote desktop should take, when the pane's
    /// size changes and `resize_remote` is set.
    fn want_remote_size(&mut self, pane: PaneRect) {
        if !self.endpoint.resize_remote || self.view_only() {
            return;
        }
        let Some(want) = self
            .renderer
            .as_ref()
            .and_then(|r| r.pane_pixels(pane))
            .filter(|(w, h)| *w >= RESIZE_MIN && *h >= RESIZE_MIN)
        else {
            return;
        };
        let Some(run) = self.run.as_mut() else {
            return;
        };
        if run.resized == Some(want) {
            run.resize = None;
        } else if run.resize.is_none_or(|(w, _)| w != want) {
            run.resize = Some((want, Instant::now()));
        }
    }

    /// Use direct Kitty placements for every tmux pane. Virtual placeholders
    /// rely on a separate tmux redraw and can lag behind live framebuffer swaps.
    fn paint_placeholders(&mut self, buf: &mut Buffer, pane: PaneRect, fullscreen: bool) -> bool {
        let direct = fullscreen || graphics::transport::in_tmux();
        let Some(renderer) = self.renderer.as_mut() else {
            return false;
        };
        renderer.set_tmux_direct(direct);
        let Some(placeholders) = renderer.placeholder_cells(pane) else {
            return false;
        };
        for cell in placeholders.cells {
            if let Some(target) = buf.cell_mut((cell.col, cell.row)) {
                let (r, g, b) = cell.foreground;
                target.set_symbol(&cell.glyph);
                target.set_fg(Color::Rgb(r, g, b));
            }
        }
        true
    }

    /// The pane: the picture once there is one (drawn by
    /// [`Viewer::draw_image`] after the frame; the pane's inside stays empty
    /// for it), otherwise what is going on.
    pub fn draw(&mut self, f: &mut Frame, area: Rect, opts: &PaneOptions<'_>) {
        self.area = None;
        let running = self.run.is_some();
        let view_only = self.view_only();
        let remote = self.endpoint.unencrypted_remote();
        let mut spans = vec![Span::raw(opts.title.trim_end().to_string())];
        if running && self.endpoint.read_only {
            spans.push(Span::raw(" · read-only"));
        } else if running && view_only {
            spans.push(Span::raw(" · view-only"));
        }
        if remote {
            spans.push(Span::raw(" · "));
            spans.push(Span::styled("UNENCRYPTED", Style::new().red().bold()));
        }
        spans.push(Span::raw(" "));
        let title_width: usize = spans.iter().map(|s| s.content.chars().count()).sum();
        let mut block = Block::new()
            .borders(Borders::TOP)
            .title(Line::from(spans))
            .border_style(if opts.captured {
                Style::new().yellow().bold()
            } else {
                opts.border
            });
        let hint = if opts.captured || (running && view_only) {
            let bindings = [
                (opts.detach_key, "back"),
                (
                    if self.endpoint.read_only {
                        ""
                    } else {
                        &self.keys.toggle_input
                    },
                    if view_only {
                        "enable input"
                    } else {
                        "view-only"
                    },
                ),
                (&self.keys.restart, "restart"),
                (
                    if opts.more_views { &self.keys.next } else { "" },
                    "next view",
                ),
                (&self.keys.exit, "exit"),
            ];
            let labels = bindings
                .iter()
                .filter(|(key, _)| !key.is_empty())
                .map(|(key, action)| format!("{key} {action}"))
                .collect::<Vec<_>>();
            Some(format!(" {} ", labels.join(" · ")))
        } else if running && !view_only {
            Some(" click or ⇧↓ to control ".to_string())
        } else {
            None
        };
        // Never over the title (it may carry a warning such as UNENCRYPTED).
        if let Some(hint) = hint.filter(|h| hint_fits(area.width, title_width, h)) {
            block = block.title(Line::from(hint).right_aligned());
        }
        let inner = if self.chrome {
            let inner = block.inner(area);
            f.render_widget(block, area);
            inner
        } else {
            area
        };
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        if self.framed() && self.renderer.is_some() {
            // Under a dialog the picture goes away; the cells stay empty.
            if !opts.obscured {
                let pane = PaneRect::new(inner.x, inner.y, inner.width, inner.height);
                self.area = Some(inner);
                self.placeholders = self.paint_placeholders(f.buffer_mut(), pane, opts.fullscreen);
                self.want_remote_size(pane);
            }
            return;
        }
        let mut lines = Vec::new();
        if let Some(run) = &self.run {
            let note = if self.note.is_empty() {
                "connecting…"
            } else {
                &self.note
            };
            let hint = if matches!(self.endpoint.source, VncSource::Oci(_)) {
                "OCI sets a console connection up first: this can take a minute"
            } else {
                "still waiting for the desktop's first picture"
            };
            let mut loading = loading_screen(
                "Opening the graphical console",
                note,
                run.started.elapsed(),
                hint,
            );
            if run.started.elapsed().as_secs() >= 10 {
                loading.pop();
                if !self.keys.restart.is_empty() {
                    loading.push(Line::from(
                        format!("{} starts over", self.keys.restart).dim(),
                    ));
                }
            }
            if !self.keys.cancel.is_empty() {
                loading.push(Line::from(format!("{} cancels", self.keys.cancel).dim()));
            }
            render_loading(f, inner, loading);
            return;
        } else if self.ended.is_some() {
            lines.push(Line::from(self.note.clone().red()));
            lines.push(Line::default());
            if !self.keys.restart.is_empty() {
                lines.push(Line::from(
                    format!("{} starts the viewer again", self.keys.restart).dim(),
                ));
            }
            if opts.more_views && !self.keys.next.is_empty() {
                lines.push(Line::from(
                    format!("{} shows the next view", self.keys.next).dim(),
                ));
            }
        } else {
            lines.push(Line::from("starting…".dim()));
        }
        f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
    }

    /// Put the picture on the screen (or take it off), after the frame's
    /// text. Failures to write are the terminal's, and show up in the next
    /// frame.
    pub fn draw_image(&mut self) {
        let mut out = io::stdout().lock();
        if let Some(mut old) = self.retired.take() {
            let _ = old.teardown(&mut out);
        }
        let Some(renderer) = self.renderer.as_mut() else {
            let _ = out.flush();
            return;
        };
        let more = match self.area {
            Some(area) => {
                let pane = PaneRect::new(area.x, area.y, area.width, area.height);
                if self.placeholders {
                    renderer.transmit(&mut out)
                } else {
                    renderer.draw(&mut out, pane)
                }
            }
            None => renderer.hide(&mut out).map(|()| false),
        };
        self.more = more.unwrap_or(false);
        let _ = out.flush();
    }

    /// Hide the image when the host application omits this pane from a frame.
    pub fn hide_image(&mut self) {
        self.area = None;
    }

    /// The terminal layout changed. Virtual placements are discarded so the
    /// next frame starts with fresh Kitty ids at the new cell geometry. A
    /// direct placement stays up until its rescaled replacement is placed:
    /// deleting it first left the pane blank for the whole upload.
    pub fn resized(&mut self) {
        if let Some(renderer) = self.renderer.as_mut() {
            if renderer.has_virtual_image() {
                let _ = renderer.teardown(&mut io::stdout().lock());
            } else {
                renderer.invalidate();
            }
        }
    }

    /// Quit: the session ends and every image is deleted from the terminal.
    /// With WAIT, OCI tunnels get a few seconds to close.
    pub fn shutdown(&mut self, wait: bool) {
        self.stop();
        if wait {
            session::wait_oci_closed(Duration::from_secs(4));
        }
        let mut out = io::stdout().lock();
        if let Some(mut old) = self.retired.take() {
            let _ = old.teardown(&mut out);
        }
        let _ = out.flush();
    }

    /// Let go of the buttons the remote desktop holds down.
    pub fn release(&mut self) {
        if let Some(run) = self.run.as_mut()
            && run.buttons != 0
        {
            let (x, y) = run.pointer;
            run.session
                .release(Input::Pointer(Pointer { x, y, buttons: 0 }));
            run.buttons = 0;
        }
    }

    /// Send a key to the remote desktop (dropped until its first picture:
    /// the keys would otherwise be replayed into whatever shows up, and
    /// always in view-only mode).
    pub fn send_key(&mut self, code: KeyCode, mods: KeyModifiers) {
        if self.view_only() {
            return;
        }
        if let Some(run) = self.run.as_ref().filter(|r| r.framed) {
            let layout = run.scancodes.then_some(run.keymap);
            run.session
                .send_keys(&session::key_events(code, mods, layout));
        }
    }

    /// A mouse event while the pane has the keyboard. `true`: it was for the
    /// remote desktop (or swallowed); `false`: it is outside the picture and
    /// the host application may handle it.
    pub fn mouse(&mut self, m: MouseEvent) -> bool {
        if self.view_only() {
            self.release();
            return false;
        }
        let Some(area) = self.area else {
            return false;
        };
        let (x, y) = (m.column, m.row);
        let held = self.run.as_ref().is_some_and(|r| r.buttons != 0);
        let releasing = held && matches!(m.kind, MouseEventKind::Up(_) | MouseEventKind::Drag(_));
        if !(contains(area, x, y) || releasing) {
            return false;
        }
        let (Some(run), Some(renderer)) = (self.run.as_mut(), self.renderer.as_ref()) else {
            return true;
        };
        if !run.framed {
            return true;
        }
        let bit = |b: MouseButton| match b {
            MouseButton::Left => 1u8,
            MouseButton::Middle => 2,
            MouseButton::Right => 4,
        };
        let mut buttons = run.buttons;
        let mut wheel = 0u8;
        match m.kind {
            MouseEventKind::Down(b) => buttons |= bit(b),
            MouseEventKind::Up(b) => buttons &= !bit(b),
            MouseEventKind::Drag(_) | MouseEventKind::Moved => {}
            MouseEventKind::ScrollUp => wheel = 8,
            MouseEventKind::ScrollDown => wheel = 16,
            _ => return true,
        }
        let pos = match renderer.map_pointer(x, y) {
            Some(p) => p,
            // A button that was pressed is released wherever the mouse is.
            None if matches!(m.kind, MouseEventKind::Up(_)) => run.pointer,
            // Outside the picture (the pane is bigger than it).
            None => return true,
        };
        if wheel == 0 && pos == run.pointer && buttons == run.buttons {
            return true;
        }
        let pointer = Input::Pointer(Pointer {
            x: pos.0,
            y: pos.1,
            buttons,
        });
        if wheel != 0 {
            // A wheel click is a button press and release.
            run.session.send(Input::Pointer(Pointer {
                x: pos.0,
                y: pos.1,
                buttons: buttons | wheel,
            }));
            run.session.release(pointer);
        } else if run.buttons & !buttons != 0 {
            // A button that is let go of must reach the remote desktop.
            run.session.release(pointer);
        } else {
            run.session.send(pointer);
        }
        run.buttons = buttons;
        run.pointer = pos;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::graphics::Transport;
    use super::*;

    fn rect(x: u16, y: u16, w: u16, h: u16) -> ImageRect {
        ImageRect::new(x, y, w, h)
    }

    /// `pump` calls the pane "framed" only when the renderer takes the
    /// pixels. These are the cases it relies on.
    #[test]
    fn pixels_before_the_desktop_size_are_not_taken() {
        let mut r = Renderer::new(Transport::Kitty);
        let pixels = vec![0x80; 4 * 4 * 4];
        assert!(r.apply_bgra(rect(0, 0, 4, 4), &pixels).is_none());
        r.resize_framebuffer(8, 8);
        assert!(r.apply_bgra(rect(0, 0, 4, 4), &pixels).is_some());
    }

    #[test]
    fn pixels_outside_the_desktop_or_too_short_are_not_taken() {
        let mut r = Renderer::new(Transport::Kitty);
        r.resize_framebuffer(8, 8);
        let pixels = vec![0x80; 4 * 4 * 4];
        assert!(r.apply_bgra(rect(100, 100, 4, 4), &pixels).is_none());
        assert!(r.apply_bgra(rect(0, 0, 4, 4), &pixels[..8]).is_none());
        assert!(r.apply_rgb(rect(0, 0, 4, 4), &pixels[..8]).is_none());
        assert!(r.apply_rgb(rect(0, 0, 2, 2), &pixels[..12]).is_some());
    }
}

/// What a console pane shows until its console is there: what is happening,
/// for how long, and a spinner, so that a slow start does not look stuck.
/// HINT is added once it takes long.
pub fn loading_screen(
    header: &str,
    step: &str,
    elapsed: Duration,
    hint: &str,
) -> Vec<Line<'static>> {
    const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    let frame = SPINNER[(elapsed.as_millis() / 100) as usize % SPINNER.len()];
    let secs = elapsed.as_secs();
    let mut lines = vec![
        Line::from(vec![
            Span::styled(frame.to_string(), Style::new().cyan().bold()),
            Span::raw("  "),
            Span::styled(header.to_string(), Style::new().bold()),
        ]),
        Line::default(),
        Line::from(step.to_string()),
        Line::from(format!("{secs} s").dim()),
    ];
    if secs >= 10 {
        lines.push(Line::default());
        lines.push(Line::from(hint.to_string().dim()));
        lines.push(Line::from("F5 starts over".dim()));
    }
    lines
}

#[cfg(test)]
mod loading_tests {
    use super::*;

    fn text(lines: &[Line]) -> String {
        lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn the_loading_screen_says_what_is_going_on_and_for_how_long() {
        let early = text(&loading_screen(
            "Opening",
            "step x",
            Duration::from_secs(3),
            "hint",
        ));
        assert!(early.contains("Opening") && early.contains("step x"));
        assert!(early.contains("3 s"));
        assert!(!early.contains("hint"));
        let late = text(&loading_screen(
            "Opening",
            "step",
            Duration::from_secs(25),
            "hint",
        ));
        assert!(late.contains("hint") && late.contains("F5"));
        // The spinner moves.
        let a = text(&loading_screen("w", "s", Duration::from_millis(0), "h"));
        let b = text(&loading_screen("w", "s", Duration::from_millis(100), "h"));
        assert_ne!(a.lines().next(), b.lines().next());
    }
}
