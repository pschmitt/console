//! The picker (a list of the configured consoles) and the full-screen
//! graphical viewer.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine as _;

use anyhow::Result;
use console_core::config::{Config, Console, Kind, Target, View, ViewKind, WaitFor};
use console_core::discovery::{self, Answer, Cache, Info};
use console_core::endpoint::OpenStackConsole;
use console_core::serial::LogMode;
use console_core::viewer::{KeyHints, PaneOptions, Viewer, loading_screen, render_loading};
use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap,
};

mod ipmi;
mod keys;
mod log;
mod output;
mod search;
mod serial;
use keys::{Action, Chord, Keys};

/// The terminal in TUI mode, with the mouse; restored when dropped.
struct Screen(Option<DefaultTerminal>);

impl Screen {
    fn enter() -> Self {
        let terminal = ratatui::init();
        let _ = execute!(io::stdout(), EnableMouseCapture);
        Self(Some(terminal))
    }

    fn terminal(&mut self) -> &mut DefaultTerminal {
        self.0.as_mut().expect("the screen is active")
    }

    /// Give the terminal to F (a text console), then take it back.
    fn suspend<T>(&mut self, f: impl FnOnce() -> T) -> T {
        self.leave();
        let out = f();
        *self = Self::enter();
        out
    }

    fn leave(&mut self) {
        if self.0.take().is_some() {
            let _ = execute!(io::stdout(), DisableMouseCapture);
            ratatui::restore();
        }
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        self.leave();
    }
}

/// What the viewer screen ended with.
#[derive(Clone, Copy)]
enum Exit {
    /// The user left (Ctrl+]).
    Back,
    /// The user asked for another view (F6).
    Next,
    Restart,
    Quit,
}

/// Show a view full-screen until the user leaves, with the console's start
/// command, wait and stop command on the same loading screen.
pub fn show(
    console: &Console,
    view: &View,
    settings: &console_core::config::TuiSettings,
    fullscreen: bool,
) -> Result<i32> {
    if !view.target.graphical() && openstack_log(view).is_none() {
        return crate::run::session(console, || crate::run::external(console, view));
    }
    let mut screen = Screen::enter();
    crate::run::session_with(
        console,
        &mut screen,
        |screen, field, command| run_hook(screen, &console.name, field, command),
        |screen, target| wait_for(screen, &console.name, target),
        |screen| show_on(screen, console, view, settings, fullscreen),
    )
}

fn show_on(
    screen: &mut Screen,
    console: &Console,
    view: &View,
    settings: &console_core::config::TuiSettings,
    fullscreen: bool,
) -> Result<i32> {
    let keys = Keys::new(&settings.keys)?;
    let mut view = view;
    loop {
        let more = console.views.len() > 1;
        let exit = if let Some(endpoint) = openstack_log(view) {
            log::show(screen, &console.name, endpoint, more, &keys)?
        } else if matches!(view.target, Target::OciSerial(_)) {
            oci_serial(screen, console, view, &keys)?
        } else if let Target::Ssh(target) = &view.target {
            ssh_session(screen, console, target, &keys)?
        } else if let Target::Ipmi(ipmi) = &view.target {
            ipmi_session(screen, console, ipmi, more, &keys)?
        } else if view.target.graphical() {
            viewer_loop(screen, console, view, more, &keys, fullscreen)?
        } else {
            return screen.suspend(|| crate::run::external(console, view));
        };
        match exit {
            Exit::Back | Exit::Quit => return Ok(0),
            Exit::Restart => {}
            Exit::Next => {
                let i = console
                    .views
                    .iter()
                    .position(|candidate| candidate == view)
                    .unwrap_or(0);
                view = &console.views[(i + 1) % console.views.len()];
                crate::run::unlock_view(view, |rbw| {
                    screen.suspend(|| crate::run::unlock_rbw(rbw))
                })?;
            }
        }
    }
}

fn openstack_log(view: &View) -> Option<&OpenStackConsole> {
    match &view.target {
        Target::OpenstackSerial {
            console,
            mode: LogMode::Log,
        } => Some(console),
        _ => None,
    }
}

fn view_exit(keys: &Keys, key: KeyEvent, more: bool) -> Option<Exit> {
    if keys.is(Action::Quit, key) {
        Some(Exit::Quit)
    } else if keys.is(Action::Detach, key) {
        Some(Exit::Back)
    } else if more && keys.is(Action::Next, key) {
        Some(Exit::Next)
    } else {
        None
    }
}

const DOUBLE_ESCAPE_WINDOW: Duration = Duration::from_millis(350);

struct PendingEscape {
    deadline: Instant,
    forward: bool,
}

fn viewer_loop(
    screen: &mut Screen,
    console: &Console,
    view: &View,
    more_views: bool,
    keys: &Keys,
    fullscreen: bool,
) -> Result<Exit> {
    let (Target::Vnc(endpoint) | Target::Rdp(endpoint)) = &view.target else {
        anyhow::bail!("not a graphical view");
    };
    let mut viewer = Viewer::new(endpoint.clone());
    let _paste = BracketedPaste::enable(viewer.clipboard_enabled());
    viewer.set_chrome(!fullscreen);
    viewer.set_key_hints(KeyHints {
        toggle_input: keys.hint(Action::ToggleInput).into(),
        restart: keys.hint(Action::Restart).into(),
        next: keys.hint(Action::Next).into(),
        exit: keys.hint(Action::Quit).into(),
        cancel: "Ctrl+C".into(),
    });
    let title = match &console.description {
        Some(d) => format!(" {} · {} ", console.name, d),
        None => format!(" {} ", console.name),
    };
    let detach = format!("{} / Esc Esc", keys.hint(Action::Detach));
    let mut escape: Option<PendingEscape> = None;
    let exit = loop {
        viewer.start();
        viewer.pump();
        if let Some(text) = viewer.take_clipboard() {
            let _ = write_clipboard(&mut io::stdout().lock(), &text);
        }
        screen.terminal().draw(|f| {
            let opts = PaneOptions {
                title: &title,
                captured: !viewer.view_only(),
                border: Style::new().dim(),
                obscured: false,
                fullscreen: true,
                detach_key: &detach,
                more_views,
            };
            viewer.draw(f, f.area(), &opts);
        })?;
        viewer.draw_image();
        let now = Instant::now();
        if escape
            .as_ref()
            .is_some_and(|pending| now >= pending.deadline)
            && escape.take().is_some_and(|pending| pending.forward)
        {
            viewer.send_key(KeyCode::Esc, KeyModifiers::NONE);
        }
        let poll = Duration::from_millis(viewer.poll_ms());
        let poll = escape.as_ref().map_or(poll, |pending| {
            poll.min(pending.deadline.saturating_duration_since(now))
        });
        if !event::poll(poll)? {
            continue;
        }
        match event::read()? {
            Event::Key(k) if matches!(k.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
                let bare_escape = k.code == KeyCode::Esc && k.modifiers.is_empty();
                if !bare_escape && escape.take().is_some_and(|pending| pending.forward) {
                    viewer.send_key(KeyCode::Esc, KeyModifiers::NONE);
                }
                if keys.is(Action::Quit, k) {
                    break Exit::Quit;
                } else if !viewer.framed() && is_interrupt(k) {
                    // Ctrl+C cancels the connection, not Console.
                    break Exit::Back;
                } else if keys.is(Action::Detach, k) {
                    break Exit::Back;
                } else if keys.is(Action::ToggleInput, k) {
                    viewer.toggle_view_only();
                } else if keys.is(Action::Restart, k) {
                    viewer.restart();
                } else if keys.is(Action::Next, k) && more_views {
                    break Exit::Next;
                } else if viewer.view_only() && keys.is(Action::Back, k) {
                    // Nothing goes to the desktop: q and Esc are free.
                    break Exit::Back;
                } else if bare_escape && k.kind == KeyEventKind::Press {
                    let now = Instant::now();
                    if let Some(pending) = escape.take() {
                        if now < pending.deadline {
                            break Exit::Back;
                        }
                        if pending.forward {
                            viewer.send_key(KeyCode::Esc, KeyModifiers::NONE);
                        }
                    }
                    escape = Some(PendingEscape {
                        deadline: now + DOUBLE_ESCAPE_WINDOW,
                        forward: viewer.framed() && !viewer.view_only(),
                    });
                } else if !bare_escape || escape.is_none() {
                    viewer.send_key(k.code, k.modifiers);
                }
            }
            Event::Mouse(m) => {
                viewer.mouse(m);
            }
            Event::Paste(text) => viewer.paste(text),
            Event::Resize(..) => viewer.resized(),
            Event::FocusLost => {
                escape = None;
                viewer.release();
            }
            _ => {}
        }
    };
    viewer.release();
    viewer.shutdown(matches!(exit, Exit::Next));
    Ok(exit)
}

/// Run OCI setup and the attached SSH session inside the same TUI.
fn oci_serial(screen: &mut Screen, console: &Console, view: &View, keys: &Keys) -> Result<Exit> {
    let Target::OciSerial(opts) = &view.target else {
        anyhow::bail!("not an OCI serial view");
    };
    if console.read_only {
        anyhow::bail!(
            "{}: the OCI serial console cannot be opened read-only",
            console.name
        );
    }

    let started = Instant::now();
    let last_draw = Cell::new(None);
    let transition = Cell::new(None);
    let note = RefCell::new(String::new());
    let screen = RefCell::new(screen);
    let more = console.views.len() > 1;
    let heading = format!("Opening the OCI serial console · {}", console.name);
    let result = console_core::oci::run_with_terminal(
        opts,
        &|| {
            if event::poll(Duration::ZERO)?
                && let Event::Key(key) = event::read()?
                && key.kind == KeyEventKind::Press
            {
                let exit = if is_interrupt(key) || key.code == KeyCode::Esc {
                    Some(Exit::Back)
                } else if keys.is(Action::Restart, key) {
                    Some(Exit::Restart)
                } else {
                    view_exit(keys, key, more)
                };
                if let Some(exit) = exit {
                    transition.set(Some(exit));
                    anyhow::bail!("OCI console setup cancelled");
                }
            }
            let now = Instant::now();
            if last_draw
                .get()
                .is_none_or(|last| now - last >= Duration::from_millis(100))
            {
                last_draw.set(Some(now));
                screen.borrow_mut().terminal().draw(|frame| {
                    let mut lines = loading_screen(&heading, &note.borrow(), started.elapsed(), "");
                    lines.truncate(4);
                    lines.push(Line::from("Ctrl+C cancels".dim()));
                    render_loading(frame, frame.area(), lines);
                })?;
            }
            Ok(())
        },
        &|status| {
            note.replace(status.to_owned());
        },
        &|command| {
            let (exit, status) = serial::show(
                &mut screen.borrow_mut(),
                &console.name,
                "OCI serial",
                command,
                more,
                keys,
            )?;
            transition.set(Some(exit));
            Ok(status)
        },
    );
    match (transition.get(), result) {
        (Some(exit), Err(_)) => Ok(exit),
        (exit, Ok(0)) => Ok(exit.unwrap_or(Exit::Back)),
        (_, Ok(code)) => anyhow::bail!("OCI serial console exited with status {code}"),
        (_, Err(error)) => Err(error),
    }
}

/// Run the start command of NAME behind the loading screen, with what it
/// prints in a box below. Ctrl+C or Esc stops it (its whole process group)
/// and goes back to the picker. When it fails, its output stays on the
/// screen until a key is pressed.
fn run_hook(screen: &mut Screen, name: &str, field: &str, command: &str) -> Result<()> {
    let mut child = crate::run::spawn_hook_piped(field, command)?;
    let output = output::Output::follow(&mut child);
    let started = Instant::now();
    let heading = format!("Preparing {name}");
    let (step, title) = if field == "stop_command" {
        ("running the stop command", "stop command")
    } else {
        ("running the start command", "start command")
    };
    loop {
        if let Some(status) = child.try_wait()? {
            let result = crate::run::hook_result(field, status);
            if let Err(error) = &result {
                // Let the readers catch up with the last lines.
                thread::sleep(Duration::from_millis(50));
                if !output.is_empty() {
                    hold_failure(screen, &heading, &format!("{error:#}"), title, &output)?;
                }
            }
            return result;
        }
        screen.terminal().draw(|frame| {
            let mut lines = loading_screen(&heading, step, started.elapsed(), "");
            lines.truncate(4);
            lines.push(Line::from("Ctrl+C or Esc cancels".dim()));
            output::draw(frame, frame.area(), lines, title, &output);
        })?;
        if event::poll(Duration::from_millis(100))?
            && let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
            && (is_interrupt(key) || key.code == KeyCode::Esc)
        {
            let group = -(child.id() as i32);
            // SAFETY: kill(2) on the hook's own process group.
            unsafe { libc::kill(group, libc::SIGTERM) };
            if child.wait_timeout_ms(1000).is_none() {
                // SAFETY: as above.
                unsafe { libc::kill(group, libc::SIGKILL) };
                let _ = child.wait();
            }
            anyhow::bail!("{field} cancelled");
        }
    }
}

/// A failed command's ERROR above its OUTPUT, until a key is pressed.
fn hold_failure(
    screen: &mut Screen,
    heading: &str,
    error: &str,
    title: &str,
    output: &output::Output,
) -> Result<()> {
    loop {
        screen.terminal().draw(|frame| {
            let lines = vec![
                Line::from(heading.to_string()).bold(),
                Line::default(),
                Line::from(error.to_string()).red(),
                Line::from("Press a key to go back".dim()),
            ];
            output::draw(frame, frame.area(), lines, title, output);
        })?;
        if event::poll(Duration::from_millis(200))?
            && let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
        {
            return Ok(());
        }
    }
}

/// Wait for TARGET to accept connections behind a loading screen. The probe
/// runs on a thread, so the screen stays live and Ctrl+C or Esc cancels.
fn wait_for(screen: &mut Screen, name: &str, target: &WaitFor) -> Result<()> {
    let (done, answer) = std::sync::mpsc::channel();
    let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let probe_target = target.clone();
    let probe_cancelled = cancelled.clone();
    thread::spawn(move || {
        while !probe_cancelled.load(std::sync::atomic::Ordering::Relaxed) {
            if probe_target.reachable() {
                let _ = done.send(());
                return;
            }
            thread::sleep(Duration::from_secs(1));
        }
    });
    let started = Instant::now();
    let heading = format!("Preparing {name}");
    let detail = format!("waiting for {}:{}", target.host, target.port);
    loop {
        if answer.try_recv().is_ok() {
            return Ok(());
        }
        if started.elapsed() >= target.timeout {
            cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
            return Err(crate::run::wait_timeout_error(target));
        }
        screen.terminal().draw(|frame| {
            let mut lines = loading_screen(&heading, &detail, started.elapsed(), "");
            lines.truncate(4);
            lines.push(Line::from("Ctrl+C or Esc cancels".dim()));
            render_loading(frame, frame.area(), lines);
        })?;
        if event::poll(Duration::from_millis(100))?
            && let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
            && (is_interrupt(key) || key.code == KeyCode::Esc)
        {
            cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
            anyhow::bail!("wait_for cancelled");
        }
    }
}

/// A command that runs in the background while the picker is shown: the
/// stop command of a session that ended, or an extra command.
struct Cleanup {
    name: String,
    /// The extra command, or `None` for the stop command.
    command: Option<String>,
    job: Job,
}

/// What runs a background command: a process (`sh -c`), or a thread for a
/// built-in power command.
enum Job {
    Child(std::process::Child),
    /// Empty once joined.
    Thread(Option<thread::JoinHandle<Result<()>>>),
}

impl Cleanup {
    /// The outcome, once the command has ended.
    fn poll(&mut self) -> Option<Result<()>> {
        let field = self.command.as_deref().unwrap_or("stop_command");
        match &mut self.job {
            Job::Child(child) => match child.try_wait() {
                Ok(None) => None,
                Ok(Some(status)) => Some(crate::run::hook_result(field, status)),
                Err(error) => Some(Err(anyhow::anyhow!("{field}: {error}"))),
            },
            Job::Thread(slot) => {
                if !slot.as_ref().is_some_and(thread::JoinHandle::is_finished) {
                    return None;
                }
                let handle = slot.take()?;
                Some(
                    handle
                        .join()
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("{field} failed"))),
                )
            }
        }
    }

    /// What the status line says while it runs.
    fn label(&self) -> String {
        match &self.command {
            Some(command) => format!("{}: {command}", self.name),
            None => format!("cleaning up {}", self.name),
        }
    }
}

/// Waiting for a child with a deadline.
trait WaitTimeout {
    fn wait_timeout_ms(&mut self, ms: u64) -> Option<std::process::ExitStatus>;
}

impl WaitTimeout for std::process::Child {
    fn wait_timeout_ms(&mut self, ms: u64) -> Option<std::process::ExitStatus> {
        let deadline = Instant::now() + Duration::from_millis(ms);
        loop {
            if let Ok(Some(status)) = self.try_wait() {
                return Some(status);
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
}

/// An SSH session in the embedded terminal. When the host's address must
/// come from the provider, it is asked first behind a loading screen.
fn ssh_session(
    screen: &mut Screen,
    console: &Console,
    target: &console_core::ssh::SshTarget,
    keys: &Keys,
) -> Result<Exit> {
    if console.read_only {
        anyhow::bail!(
            "{}: an SSH session cannot be opened read-only",
            console.name
        );
    }
    let more = console.views.len() > 1;
    let command = if target.needs_lookup() {
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (send, answer) = std::sync::mpsc::channel();
        {
            let target = target.clone();
            let cancel = cancel.clone();
            std::thread::spawn(move || {
                let _ = send.send(target.command(&cancel));
            });
        }
        let started = Instant::now();
        let heading = format!("Looking up the address of {}", console.name);
        loop {
            match answer.try_recv() {
                Ok(command) => break command?,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    anyhow::bail!("{}: the address lookup failed", console.name)
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
            screen.terminal().draw(|frame| {
                let mut lines = loading_screen(&heading, "", started.elapsed(), "");
                lines.truncate(4);
                lines.push(Line::from("Ctrl+C cancels".dim()));
                render_loading(frame, frame.area(), lines);
            })?;
            if event::poll(Duration::from_millis(100))?
                && let Event::Key(key) = event::read()?
                && key.kind == KeyEventKind::Press
            {
                let exit = if is_interrupt(key) || key.code == KeyCode::Esc {
                    Some(Exit::Back)
                } else {
                    view_exit(keys, key, more)
                };
                if let Some(exit) = exit {
                    cancel.store(true, std::sync::atomic::Ordering::SeqCst);
                    return Ok(exit);
                }
            }
        }
    } else {
        target.command(&std::sync::atomic::AtomicBool::new(false))?
    };
    let (exit, _status) = serial::show(screen, &console.name, "SSH", command, more, keys)?;
    Ok(exit)
}

/// Serial over LAN in a pane of the screen, like an SSH session: Esc Esc
/// (or the detach key) goes back, where `ipmitool` only knows `~.`.
fn ipmi_session(
    screen: &mut Screen,
    console: &Console,
    ipmi: &console_core::ipmi::Ipmi,
    more: bool,
    keys: &Keys,
) -> Result<Exit> {
    if console.read_only {
        anyhow::bail!(
            "{}: Serial over LAN cannot be opened read-only",
            console.name
        );
    }
    let command = ipmi.sol()?;
    let (exit, _status) = serial::show(
        screen,
        &console.name,
        "Serial over LAN",
        command,
        more,
        keys,
    )?;
    Ok(exit)
}

struct BracketedPaste(bool);

impl BracketedPaste {
    fn enable(enabled: bool) -> Self {
        Self(enabled && execute!(io::stdout(), EnableBracketedPaste).is_ok())
    }
}

impl Drop for BracketedPaste {
    fn drop(&mut self) {
        if self.0 {
            let _ = execute!(io::stdout(), DisableBracketedPaste);
        }
    }
}

fn write_clipboard(out: &mut impl Write, text: &str) -> io::Result<()> {
    use console_core::viewer::graphics::transport;
    let data = base64::engine::general_purpose::STANDARD.encode(text);
    let sequence = format!("\x1b]52;c;{data}\x07");
    if transport::in_tmux() {
        if !transport::pane_is_active() {
            return Ok(());
        }
        let mut wrapped = Vec::new();
        transport::append_passthrough(&mut wrapped, sequence.as_bytes());
        out.write_all(&wrapped)?;
    } else {
        out.write_all(sequence.as_bytes())?;
    }
    out.flush()
}

/// One row of the picker.
struct Row {
    name: String,
    console: Result<Console, String>,
}

impl Row {
    fn line(&self, icons: bool) -> Line<'_> {
        let mut spans = match &self.console {
            Ok(console) if icons => vec![
                Span::raw(crate::icons::glyph(console.kind)).fg(kind_colour(console.kind)),
                Span::raw(" "),
            ],
            Err(_) => vec![Span::raw("! ").red()],
            Ok(_) => Vec::new(),
        };
        spans.push(Span::raw(self.name.as_str()).bold());
        Line::from(spans)
    }
}

fn connection_label(provider: Kind, view: ViewKind) -> &'static str {
    match view {
        ViewKind::Vnc if matches!(provider, Kind::Pikvm | Kind::Ipmi) => "KVM",
        ViewKind::Vnc if provider == Kind::Scrcpy => "Screen",
        ViewKind::Vnc => "VNC",
        ViewKind::Rdp => "RDP",
        ViewKind::Serial if provider == Kind::Ipmi => "Serial over LAN",
        ViewKind::Serial => "Serial",
        ViewKind::Log => "Console log",
        ViewKind::Auto => "Serial or log",
        ViewKind::Ssh => "SSH",
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OpenView {
    Default,
    Graphical,
    Text,
    View(usize),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClickTarget {
    Host(usize),
    View { host: usize, view: usize },
}

const DEFAULT_HOST_WIDTH: u16 = 24;
const PICKER_BASE: Color = Color::Rgb(21, 27, 34);
const PICKER_PANEL: Color = Color::Rgb(29, 38, 47);
const PICKER_SELECTION: Color = Color::Rgb(40, 61, 75);
const PICKER_TEXT: Color = Color::Rgb(226, 233, 238);
const PICKER_MUTED: Color = Color::Rgb(157, 176, 190);
const PICKER_BORDER: Color = Color::Rgb(84, 108, 123);
const PICKER_FOCUS: Color = Color::Rgb(119, 207, 209);
const PICKER_MINT: Color = Color::Rgb(172, 226, 200);
const PICKER_GOLD: Color = Color::Rgb(242, 202, 136);
const PICKER_RUNNING: Color = Color::Rgb(126, 211, 135);
const PICKER_FAILED: Color = Color::Rgb(239, 113, 113);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SplitAxis {
    Columns,
    Rows,
}

#[derive(Clone, Copy)]
struct Divider {
    axis: SplitAxis,
    area: Rect,
    hit: Rect,
}

struct Picker {
    rows: Vec<Row>,
    filter: String,
    filtering: bool,
    filter_area: Rect,
    /// The selected host, as a position in `visible()`.
    state: ListState,
    /// The rows of the host list as drawn: a heading (`None`) or a position
    /// in `visible()`.
    display: Vec<Option<usize>>,
    /// The drawn list's selection and scroll position.
    list_state: ListState,
    status: String,
    /// The commands still running in the background, as the status line
    /// shows them.
    background: Vec<String>,
    help: bool,
    help_scroll: u16,
    read_only: bool,
    icons: bool,
    /// What discovery knows about the consoles, by name.
    info: BTreeMap<String, Info>,
    ipmi_status: BTreeMap<String, (Instant, console_core::ipmi::Status)>,
    /// `--group`: list only the consoles of this group.
    only_group: Option<String>,
    /// Are there `[discover]` sections to ask again?
    discovers: bool,
    divider: Option<Divider>,
    dragging: Option<SplitAxis>,
    list_width: Option<u16>,
    host_width: u16,
    detail_height: Option<u16>,
    list_area: Rect,
    view_area: Rect,
    view_offset: usize,
    focused_view: Option<usize>,
    last_click: Option<(ClickTarget, Instant)>,
}

impl Picker {
    fn new(config: &Config, read_only: bool) -> Self {
        let rows = config
            .names()
            .map(|name| Row {
                name: name.to_string(),
                console: config.console(name).map_err(|e| format!("{e:#}")),
            })
            .collect::<Vec<_>>();
        let mut state = ListState::default();
        let icons = crate::icons::enabled();
        let host_width = rows
            .iter()
            .map(|row| row.line(icons).width())
            .max()
            .unwrap_or(0)
            .saturating_add(3);
        let host_width = u16::try_from(host_width).unwrap_or(u16::MAX);
        if !rows.is_empty() {
            state.select(Some(0));
        }
        let status = if rows.is_empty() {
            "No consoles configured: add some to ~/.config/console/config.toml".into()
        } else {
            String::new()
        };
        Self {
            rows,
            filter: String::new(),
            only_group: None,
            filtering: true,
            filter_area: Rect::default(),
            state,
            display: Vec::new(),
            list_state: ListState::default(),
            status,
            background: Vec::new(),
            help: false,
            help_scroll: 0,
            read_only,
            icons,
            info: BTreeMap::new(),
            ipmi_status: BTreeMap::new(),
            discovers: !config.discover.is_empty(),
            divider: None,
            dragging: None,
            list_width: None,
            host_width,
            detail_height: None,
            list_area: Rect::default(),
            view_area: Rect::default(),
            view_offset: 0,
            focused_view: None,
            last_click: None,
        }
    }

    /// Type QUERY into the filter, as `--query` does, and select the first match.
    fn search(&mut self, query: &str) {
        self.filter = query.to_string();
        self.filtering = true;
        self.state.select((!self.visible().is_empty()).then_some(0));
    }

    /// Take over the consoles of CONFIG, keeping the filter, the layout and
    /// the selected host.
    fn reload(&mut self, config: &Config, info: BTreeMap<String, Info>) {
        let selected = self.selected().map(|i| self.rows[i].name.clone());
        let fresh = Self::new(config, self.read_only);
        self.rows = fresh.rows;
        self.host_width = fresh.host_width;
        self.discovers = fresh.discovers;
        self.status = fresh.status;
        self.info = info;
        self.last_click = None;
        let visible = self.visible();
        let kept =
            selected.and_then(|name| visible.iter().position(|&i| self.rows[i].name == name));
        if kept.is_none() {
            self.focused_view = None;
        }
        self.state
            .select(kept.or_else(|| (!visible.is_empty()).then_some(0)));
        let views = self
            .selected()
            .and_then(|i| self.rows[i].console.as_ref().ok())
            .map_or(0, |c| c.views.len());
        self.focused_view = self.focused_view.filter(|view| *view < views);
    }

    fn visible(&self) -> Vec<usize> {
        let needle = self.filter.to_lowercase();
        self.rows
            .iter()
            .enumerate()
            .filter(|(_, r)| {
                self.only_group.as_ref().is_none_or(|only| {
                    r.console.as_ref().is_ok_and(|c| {
                        c.group
                            .as_ref()
                            .is_some_and(|g| g.eq_ignore_ascii_case(only))
                    })
                })
            })
            .filter(|(_, r)| {
                needle.is_empty()
                    || r.name.to_lowercase().contains(&needle)
                    || r.console
                        .as_ref()
                        .is_ok_and(|c| c.kind.as_str().contains(&needle))
                    || r.console.as_ref().is_ok_and(|c| {
                        c.description
                            .iter()
                            .chain(&c.group)
                            .chain(c.metadata.iter().map(|(_, value)| value))
                            .any(|text| text.to_lowercase().contains(&needle))
                    })
                    || self.info.get(&r.name).is_some_and(|info| {
                        info.details
                            .iter()
                            .any(|(_, value)| value.to_lowercase().contains(&needle))
                    })
            })
            .map(|(i, _)| i)
            .collect::<Vec<_>>()
            .into_iter()
            .map(|i| (self.group(i), i))
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .map(|(_, i)| i)
            .collect()
    }

    fn selected(&self) -> Option<usize> {
        let visible = self.visible();
        self.state.selected().and_then(|i| visible.get(i).copied())
    }

    /// The selected host's console, when it resolves.
    fn selected_console(&self) -> Option<&Console> {
        self.selected()
            .and_then(|i| self.rows[i].console.as_ref().ok())
    }

    /// Mark the consoles whose extra command keys cannot be parsed, or are
    /// keys the picker itself needs, as invalid.
    fn check_keys(&mut self, keys: &Keys) {
        for row in &mut self.rows {
            let Ok(console) = &row.console else { continue };
            let problem = console.extra_commands.iter().find_map(|command| {
                let key = command.key.as_deref()?;
                let error = match Chord::parse(key) {
                    Err(error) => format!("{error:#}"),
                    Ok(chord) if chord.reserved(keys) => {
                        format!("the picker already uses {key}")
                    }
                    Ok(_) => return None,
                };
                Some(format!(
                    "console \"{}\": extra_commands: \"{}\": {error}",
                    row.name, command.name
                ))
            });
            if let Some(problem) = problem {
                row.console = Err(problem);
            }
        }
    }

    /// The extra command of the selected console that KEY runs. A key that
    /// types text does so only outside the filter.
    fn extra_command_for(&self, key: KeyEvent) -> Option<usize> {
        self.selected_console()?
            .extra_commands
            .iter()
            .position(|command| {
                command
                    .key
                    .as_deref()
                    .and_then(|key| Chord::parse(key).ok())
                    .is_some_and(|chord| chord.matches(key) && !(self.filtering && chord.is_text()))
            })
    }

    fn step(&mut self, by: isize) {
        if let Some(index) = self.focused_view {
            let maximum = self
                .selected()
                .and_then(|row| self.rows[row].console.as_ref().ok())
                .map_or(0, |console| console.views.len().saturating_sub(1));
            self.focused_view = Some(index.saturating_add_signed(by).min(maximum));
            return;
        }
        let n = self.visible().len();
        if n == 0 {
            self.state.select(None);
            return;
        }
        let cur = self.state.selected().unwrap_or(0) as isize;
        self.state
            .select(Some((cur + by).clamp(0, n as isize - 1) as usize));
    }

    fn toggle_focus(&mut self) {
        if self.focused_view.is_some() {
            self.focused_view = None;
        } else {
            self.focus_details();
        }
    }

    fn focus_filter(&mut self) {
        self.focused_view = None;
        self.filtering = true;
    }

    fn focus_details(&mut self) {
        if self.focused_view.is_none()
            && self
                .selected()
                .is_some_and(|index| self.rows[index].console.is_ok())
        {
            self.filtering = false;
            self.focused_view = Some(0);
        }
    }

    fn open_focused(&self) -> OpenView {
        self.focused_view.map_or(OpenView::Default, OpenView::View)
    }

    fn double_click(&mut self, target: ClickTarget) -> bool {
        let now = Instant::now();
        if self.last_click.take().is_some_and(|(previous, time)| {
            previous == target && now.duration_since(time) < Duration::from_millis(400)
        }) {
            return true;
        }
        self.last_click = Some((target, now));
        false
    }

    /// A double click activates a row. All other mouse gestures stay in the picker.
    fn mouse(&mut self, event: MouseEvent) -> Option<OpenView> {
        let point = Position::new(event.column, event.row);
        if self.help {
            if event.kind == MouseEventKind::Down(MouseButton::Left) {
                self.help = false;
            }
            return None;
        }
        if self.filter_area.contains(point) && event.kind == MouseEventKind::Down(MouseButton::Left)
        {
            self.focus_filter();
            self.last_click = None;
            return None;
        }
        if event.kind == MouseEventKind::Up(MouseButton::Left) && self.dragging.take().is_some() {
            return None;
        }
        if let Some(divider) = self.divider {
            if event.kind == MouseEventKind::Down(MouseButton::Left) && divider.hit.contains(point)
            {
                self.dragging = Some(divider.axis);
                self.last_click = None;
                return None;
            }
            if event.kind == MouseEventKind::Drag(MouseButton::Left)
                && self.dragging == Some(divider.axis)
            {
                match divider.axis {
                    SplitAxis::Columns => {
                        self.list_width = Some(point.x.saturating_sub(divider.area.x))
                    }
                    SplitAxis::Rows => {
                        self.detail_height = Some(divider.area.bottom().saturating_sub(point.y))
                    }
                }
                return None;
            }
        }
        if self.view_area.contains(point) && event.kind == MouseEventKind::Down(MouseButton::Left) {
            let host = self.selected()?;
            let index = self.view_offset + usize::from(point.y - self.view_area.y);
            self.focused_view = Some(index);
            self.filtering = false;
            return self
                .double_click(ClickTarget::View { host, view: index })
                .then_some(OpenView::View(index));
        }
        if !self.list_area.contains(point) {
            if matches!(
                event.kind,
                MouseEventKind::Down(_) | MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
            ) {
                self.last_click = None;
            }
            return None;
        }
        match event.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                self.focused_view = None;
                self.step(if event.kind == MouseEventKind::ScrollUp {
                    -1
                } else {
                    1
                });
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let line = self.list_state.offset() + usize::from(point.y - self.list_area.y);
                // A heading selects nothing.
                let row = if self.display.is_empty() {
                    Some(line)
                } else {
                    self.display.get(line).copied().flatten()
                };
                let Some((row, index)) =
                    row.and_then(|row| Some((row, self.visible().get(row).copied()?)))
                else {
                    self.last_click = None;
                    return None;
                };
                self.focused_view = None;
                self.filtering = false;
                self.state.select(Some(row));
                return self
                    .double_click(ClickTarget::Host(index))
                    .then_some(OpenView::Default);
            }
            _ => return None,
        }
        self.last_click = None;
        None
    }

    fn draw_shortcuts(&self, f: &mut ratatui::Frame, keys: &Keys, area: Rect) {
        if area.is_empty() {
            return;
        }
        let has_status = self
            .selected_console()
            .is_some_and(|console| console.kind == Kind::Ipmi);
        let refresh = if self.discovers || has_status {
            if self.filtering {
                keys.hint_beside_text(Action::Refresh)
            } else {
                keys.hint(Action::Refresh)
            }
        } else {
            ""
        };
        let commands = if self
            .selected_console()
            .is_some_and(|console| !console.extra_commands.is_empty())
        {
            keys.hint(Action::Commands)
        } else {
            ""
        };
        let hints = [
            (keys.hint(Action::Help), "keys"),
            (keys.hint(Action::Open), "open"),
            (commands, "commands"),
            ("Tab", "panes"),
            (keys.hint(Action::NewConnection), "new"),
            (keys.hint(Action::Filter), "filter"),
            (refresh, "refresh"),
            (keys.hint(Action::GlobalSearch), "search all"),
            (keys.hint(Action::Quit), "exit"),
        ];
        let views = [
            (keys.hint(Action::Graphical), "graphical"),
            (keys.hint(Action::Text), "text"),
        ];
        let mut lines = vec![Line::default()];
        let width = usize::from(area.width.saturating_sub(1));
        for (key, label) in hints
            .into_iter()
            .chain(views.into_iter().filter(|_| !self.filtering))
        {
            let pair = key_chip(key, label);
            if key.is_empty() || pair.width() > width {
                continue;
            }
            let line = lines.last_mut().unwrap();
            if line.spans.is_empty() {
                *line = pair;
            } else if line.width() + 2 + pair.width() <= width {
                line.spans.push(Span::raw("  "));
                line.spans.extend(pair.spans);
            } else if lines.len() < usize::from(area.height.min(2)) {
                lines.push(pair);
            }
        }
        let height = (lines.len() as u16).min(area.height);
        let footer = Rect::new(area.x + 1, area.bottom() - height, area.width - 1, height);
        f.render_widget(Paragraph::new(lines), footer);
    }

    /// The group of row I: configured consoles by type, then discovered ones
    /// by type and section, then the ones that do not resolve.
    fn group(&self, i: usize) -> (u8, usize, String) {
        match &self.rows[i].console {
            Err(_) => (2, 0, String::new()),
            Ok(c) => {
                let kind = Kind::ALL.iter().position(|k| *k == c.kind).unwrap_or(0);
                match (&c.group, self.info.get(&self.rows[i].name)) {
                    (Some(group), _) => (0, kind, group.clone()),
                    (None, Some(info)) if !info.source.is_empty() => (1, kind, info.source.clone()),
                    _ => (0, kind, String::new()),
                }
            }
        }
    }

    /// The heading of a group in the host list.
    fn group_line(&self, row: usize, count: usize, width: u16) -> Line<'static> {
        let (rank, _, source) = self.group(row);
        let mut spans = Vec::new();
        match &self.rows[row].console {
            Ok(c) if rank < 2 => {
                if self.icons {
                    spans.push(Span::raw(crate::icons::glyph(c.kind)).fg(kind_colour(c.kind)));
                    spans.push(Span::raw(" "));
                }
                spans.push(Span::raw(kind_name(c.kind)).fg(kind_colour(c.kind)).bold());
                // The section, unless it is only named after the provider.
                if !source.is_empty() && source != c.kind.as_str() {
                    spans.push(Span::raw(format!(" · {source}")).fg(PICKER_MUTED));
                }
            }
            _ => spans.push(Span::raw("Invalid").red().bold()),
        }
        let count = count.to_string();
        let used = Line::from(spans.clone()).width() + count.len();
        spans.push(Span::raw(
            " ".repeat(usize::from(width).saturating_sub(used).max(1)),
        ));
        spans.push(Span::raw(count).fg(PICKER_MUTED));
        Line::from(spans)
    }

    fn draw(&mut self, f: &mut ratatui::Frame, keys: &Keys) {
        let screen = f.area();
        f.render_widget(
            Block::new().style(Style::new().fg(PICKER_TEXT).bg(PICKER_BASE)),
            screen,
        );
        let visible = self.visible();
        self.list_area = Rect::default();
        self.view_area = Rect::default();
        self.view_offset = 0;
        self.divider = None;
        self.filter_area = Rect::default();
        self.display.clear();

        // The key hints get the bottom row of the screen when there is room.
        let footer_height = u16::from(screen.height >= 8 && !self.help);
        let [body, footer] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(footer_height)]).areas(screen);
        self.draw_shortcuts(f, keys, footer);

        let selected = self.selected();
        let side = body.width >= 76 || (body.height < 12 && body.width >= 34);
        let stacked = !side && body.height >= 12;
        let (host_area, details) = if side {
            // Long names do not squeeze the details; the divider still moves.
            let fitted = self
                .host_width
                .min((u32::from(body.width) * 2 / 5) as u16)
                .max(DEFAULT_HOST_WIDTH);
            let width = self.list_width.unwrap_or(fitted).clamp(8, body.width - 12);
            let [list, detail] =
                Layout::horizontal([Constraint::Length(width), Constraint::Min(0)]).areas(body);
            self.divider = Some(Divider {
                axis: SplitAxis::Columns,
                area: body,
                hit: Rect { width: 1, ..detail },
            });
            (list, Some(detail))
        } else if stacked {
            let preferred = selected
                .and_then(|i| self.rows[i].console.as_ref().ok())
                .map_or(4, |c| {
                    6 + c.views.len() as u16
                        + u16::from(c.read_only)
                        + self.info.get(&c.name).map_or(0, |info| {
                            // The heading, the source and the rest.
                            2 + info.details.len() as u16
                        })
                });
            let height = self
                .detail_height
                .unwrap_or(preferred)
                .clamp(3, body.height - 3);
            let [list, detail] =
                Layout::vertical([Constraint::Min(3), Constraint::Length(height)]).areas(body);
            self.divider = Some(Divider {
                axis: SplitAxis::Rows,
                area: body,
                hit: Rect {
                    height: 1,
                    ..detail
                },
            });
            (list, Some(detail))
        } else if self.focused_view.is_some() {
            (Rect::default(), Some(body))
        } else {
            (body, None)
        };
        let framed = host_area.height >= 4 && host_area.width >= 6;
        let host_inner = if framed {
            let accent = if self.focused_view.is_none() {
                PICKER_FOCUS
            } else {
                PICKER_BORDER
            };
            let frame = Block::bordered()
                .border_type(BorderType::Rounded)
                .style(Style::new().bg(PICKER_PANEL))
                .title(Line::from(vec![
                    Span::raw(" Hosts ").fg(PICKER_TEXT).bold(),
                    Span::raw(format!("{}/{} ", visible.len(), self.rows.len())).fg(PICKER_MINT),
                ]))
                .border_style(Style::new().fg(accent));
            let inner = frame.inner(host_area);
            f.render_widget(frame, host_area);
            inner
        } else {
            host_area
        };
        let [list_area, status, filter_box] = Layout::vertical([
            Constraint::Min(0),
            Constraint::Length(u16::from(
                (!self.status.is_empty() || !self.background.is_empty()) && host_inner.height >= 3,
            )),
            Constraint::Length(if host_inner.height >= 4 { 2 } else { 1 }),
        ])
        .areas(host_inner);
        let filter = if filter_box.height == 2 {
            let colour = if self.filtering {
                PICKER_FOCUS
            } else {
                PICKER_BORDER
            };
            let separator = Block::new()
                .borders(Borders::TOP)
                .style(Style::new().bg(PICKER_BASE))
                .border_style(Style::new().fg(colour));
            let input = separator.inner(filter_box);
            f.render_widget(separator, filter_box);
            if framed {
                // Join the separator to the frame: ├────┤.
                let buffer = f.buffer_mut();
                for (x, joint) in [(host_area.x, "├"), (host_area.right() - 1, "┤")] {
                    if let Some(cell) = buffer.cell_mut((x, filter_box.y)) {
                        cell.set_symbol(joint);
                    }
                }
            }
            input
        } else {
            filter_box
        };
        let filter = Rect {
            x: filter.x + u16::from(framed),
            width: filter.width.saturating_sub(u16::from(framed)),
            ..filter
        };
        let status = Rect {
            x: status.x + u16::from(framed),
            width: status.width.saturating_sub(u16::from(framed)),
            ..status
        };
        self.filter_area = filter;
        if self.help {
            let rows = std::iter::once(("switch panes", "← filter, → details, Tab".to_string()))
                .chain(keys.help())
                .map(|(name, bindings)| {
                    Line::from(vec![
                        Span::raw(format!("{:16}", name.replace('_', " "))).fg(PICKER_FOCUS),
                        Span::raw(bindings),
                    ])
                })
                .collect::<Vec<_>>();
            self.help_scroll = self
                .help_scroll
                .min((rows.len() as u16).saturating_sub(screen.height));
            f.render_widget(Clear, screen);
            f.render_widget(
                Paragraph::new(rows)
                    .scroll((self.help_scroll, 0))
                    .style(Style::new().fg(PICKER_TEXT).bg(PICKER_BASE)),
                screen,
            );
            return;
        }
        // Headings, when the hosts come from more than one group.
        let groups = visible.iter().map(|&i| self.group(i)).collect::<Vec<_>>();
        let headed = groups.windows(2).any(|pair| pair[0] != pair[1]);
        // Less the selection mark and a column of margin.
        let row_width = list_area.width.saturating_sub(3);
        let mut items = Vec::new();
        for (position, &row) in visible.iter().enumerate() {
            if headed && (position == 0 || groups[position] != groups[position - 1]) {
                let count = groups.iter().filter(|g| **g == groups[position]).count();
                items.push(ListItem::new(self.group_line(
                    row,
                    count,
                    list_area.width.saturating_sub(3),
                )));
                self.display.push(None);
            }
            let mut line = self.rows[row].line(self.icons);
            if headed {
                line.spans.insert(0, Span::raw(" "));
            }
            if let Some((dot, colour, _)) = self.info.get(&self.rows[row].name).and_then(host_state)
            {
                let used = line.width() + 1;
                line.spans.push(Span::raw(
                    " ".repeat(usize::from(row_width).saturating_sub(used).max(1)),
                ));
                line.spans.push(Span::raw(dot).fg(colour));
            }
            if let Some(badge) = self
                .ipmi_status
                .get(&self.rows[row].name)
                .and_then(|(_, status)| power_badge(status.power))
            {
                let used = line.width() + badge.width();
                line.spans.push(Span::raw(
                    " ".repeat(usize::from(row_width).saturating_sub(used).max(1)),
                ));
                line.spans.push(badge);
            }
            items.push(ListItem::new(line));
            self.display.push(Some(position));
        }
        if items.is_empty() {
            let empty = if self.rows.is_empty() && self.discovers {
                "No hosts yet."
            } else if self.rows.is_empty() {
                self.status.as_str()
            } else {
                "No consoles match this search."
            };
            f.render_widget(
                Paragraph::new(empty)
                    .fg(PICKER_MUTED)
                    .wrap(Wrap { trim: true }),
                list_area,
            );
        } else if !list_area.is_empty() {
            self.list_area = list_area;
            let shown = self
                .state
                .selected()
                .and_then(|position| self.display.iter().position(|d| *d == Some(position)));
            self.list_state.select(shown);
            let list = List::new(items)
                .highlight_symbol(if self.focused_view.is_none() {
                    Line::from("▌ ".fg(PICKER_MINT))
                } else {
                    Line::from("  ")
                })
                .highlight_style(Style::new().bg(PICKER_SELECTION).bold());
            f.render_stateful_widget(list, list_area, &mut self.list_state);
        }
        if let Some(area) = details {
            self.draw_details(f, area, selected);
        }
        let mut status_line = Vec::new();
        if !self.background.is_empty() {
            const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
            let tick = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() / 100) as usize;
            status_line.push(Span::raw(SPINNER[tick % SPINNER.len()]).fg(PICKER_FOCUS));
            status_line
                .push(Span::raw(format!(" {}", self.background.join(", "))).fg(PICKER_MUTED));
            if !self.status.is_empty() {
                status_line.push(Span::raw(" · ").fg(PICKER_MUTED));
            }
        }
        if !self.status.is_empty() {
            status_line.push(Span::raw(self.status.as_str()).fg(PICKER_GOLD));
        }
        f.render_widget(Line::from(status_line), status);
        let tail = self
            .filter
            .chars()
            .rev()
            .take(usize::from(filter.width.saturating_sub(3)))
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<String>();
        let placeholder = if self.filter.is_empty() && !self.filtering {
            Span::raw("filter").fg(PICKER_BORDER)
        } else {
            Span::raw("")
        };
        f.render_widget(
            Line::from(vec![
                if self.filtering {
                    Span::raw("❯ ").fg(PICKER_MINT).bold()
                } else {
                    Span::raw("❯ ").fg(PICKER_MUTED)
                },
                Span::raw(tail),
                placeholder,
                Span::raw(if self.filtering { "▏" } else { "" }),
            ]),
            filter,
        );
    }

    /// The Details pane: the host, its connections and what discovery knows.
    fn draw_details(&mut self, f: &mut ratatui::Frame, area: Rect, selected: Option<usize>) {
        let row = selected.map(|i| &self.rows[i]);
        let accent = if row.is_some_and(|row| row.console.is_err()) {
            Color::Red
        } else if self.focused_view.is_some() {
            PICKER_FOCUS
        } else {
            PICKER_BORDER
        };
        let mut frame = Block::new()
            .border_type(BorderType::Rounded)
            .style(Style::new().bg(PICKER_PANEL))
            .border_style(Style::new().fg(accent));
        frame = if area.height >= 3 && area.width >= 6 {
            frame
                .borders(Borders::ALL)
                .title(Span::raw(" Details ").fg(PICKER_TEXT).bold())
        } else {
            frame.borders(Borders::NONE)
        };
        let outer = frame.inner(area);
        f.render_widget(frame, area);
        // A column of air inside the frame.
        let inner = Rect {
            x: outer.x + u16::from(outer.width > 20),
            width: outer.width - 2 * u16::from(outer.width > 20),
            ..outer
        };
        let Some(row) = row else {
            return;
        };
        let c = match &row.console {
            Ok(c) => c,
            Err(error) => {
                f.render_widget(
                    Paragraph::new(vec![
                        Line::from(row.name.as_str()).bold(),
                        Line::from(error.as_str()).red(),
                    ])
                    .wrap(Wrap { trim: true }),
                    inner,
                );
                return;
            }
        };
        let info = self.info.get(&row.name);
        let n = c.views.len() as u16;
        let h = inner.height;
        let heading = match h {
            0 => 0,
            1..=3 => 1,
            _ => 2,
        };
        let rule = u16::from(h > heading + 1);
        let shown = n.min(h.saturating_sub(heading + rule));
        let [header, section, views, rest] = Layout::vertical([
            Constraint::Length(heading),
            Constraint::Length(rule),
            Constraint::Length(shown),
            Constraint::Min(0),
        ])
        .areas(inner);

        // The host: its name and state, then its type and description.
        let mut title = vec![Span::raw(row.name.as_str()).bold().fg(PICKER_MINT)];
        let badge = info.and_then(host_state);
        let mut kind = Vec::new();
        if self.icons {
            kind.push(Span::raw(crate::icons::glyph(c.kind)).fg(kind_colour(c.kind)));
            kind.push(Span::raw(" "));
        }
        kind.push(Span::raw(c.kind.as_str()).fg(PICKER_TEXT));
        if let Some(description) = &c.description {
            kind.push(Span::raw(" · ").fg(PICKER_MUTED));
            kind.push(Span::raw(description.as_str()).fg(PICKER_MUTED));
        }
        if c.read_only {
            kind.push(Span::raw(" · ").fg(PICKER_MUTED));
            kind.push(Span::raw("read-only").fg(PICKER_GOLD));
        }
        let mut lines = Vec::new();
        if heading == 1 {
            title.push(Span::raw("  "));
            title.extend(kind.clone());
        }
        if let Some((dot, colour, text)) = &badge {
            let used = Line::from(title.clone()).width() + text.len() + 2;
            if used < usize::from(header.width) {
                title.push(Span::raw(" ".repeat(usize::from(header.width) - used)));
                title.push(Span::raw(*dot).fg(*colour));
                title.push(Span::raw(format!(" {text}")).fg(*colour).bold());
            }
        }
        lines.push(Line::from(title));
        if heading == 2 {
            lines.push(Line::from(kind));
        }
        f.render_widget(Paragraph::new(lines), header);
        if rule > 0 {
            f.render_widget(rule_line("Connections", section.width, Vec::new()), section);
        }

        self.view_area = views;
        self.view_offset = self.focused_view.map_or(0, |index| {
            (index + 1).saturating_sub(usize::from(views.height))
        });
        let lines = c
            .views
            .iter()
            .enumerate()
            .skip(self.view_offset)
            .map(|(i, view)| {
                let focused = self.focused_view == Some(i);
                let line = Line::from(vec![
                    if focused {
                        Span::raw(" ▶ ").fg(PICKER_FOCUS)
                    } else {
                        Span::raw(" • ").fg(PICKER_MINT)
                    },
                    Span::raw(connection_label(c.kind, view.kind)),
                    if i == 0 && c.views.len() > 1 {
                        Span::raw("  (default)").fg(PICKER_GOLD)
                    } else {
                        Span::raw("")
                    },
                ]);
                if focused {
                    line.style(Style::new().bg(PICKER_SELECTION).bold())
                } else {
                    line
                }
            })
            .collect::<Vec<_>>();
        f.render_widget(Paragraph::new(lines), views);
        let mut more = metadata_lines(c, rest.width);
        if let Some(info) = info {
            more.extend(server_lines(info, rest.width));
        }
        if c.kind == Kind::Ipmi {
            more.push(Line::default());
            more.push(rule_line("Hardware", rest.width, Vec::new()));
            if let Some((_, status)) = self.ipmi_status.get(&row.name) {
                more.push(Line::from(vec![
                    Span::raw(" Power    ").fg(PICKER_MUTED),
                    power_badge(status.power).unwrap_or_else(|| Span::raw("Unknown")),
                ]));
                match &status.faults {
                    Some(faults) if faults.is_empty() => more.push(Line::from(vec![
                        Span::raw(" Health   ").fg(PICKER_MUTED),
                        Span::raw("OK").fg(PICKER_MINT),
                    ])),
                    Some(faults) => more.push(Line::from(vec![
                        Span::raw(" ⚠ ").fg(PICKER_GOLD),
                        Span::raw(format!("Sensor warning: {}", faults.join(", "))).fg(PICKER_GOLD),
                    ])),
                    None => more.push(Line::from(vec![
                        Span::raw(" Health   ").fg(PICKER_MUTED),
                        Span::raw("Unknown").fg(PICKER_GOLD),
                    ])),
                }
            } else {
                more.push(Line::from(" Checking power and sensors…").fg(PICKER_MUTED));
            }
        }
        if !more.is_empty() && rest.height >= 3 {
            f.render_widget(Paragraph::new(more), rest);
        }
    }
}

/// How a chassis power state stands out, nothing when the BMC did not say.
fn power_badge(power: Option<bool>) -> Option<Span<'static>> {
    let (text, colour) = if power? {
        ("ON", PICKER_RUNNING)
    } else {
        ("OFF", PICKER_FAILED)
    };
    Some(Span::raw(text).fg(colour).bold())
}

/// The top and bottom rows around a console pane (serial, SSH, log): the
/// host and the view on a panel-coloured bar, and the keys below. NOTE
/// takes the place of the keys' start, in gold, when set.
fn draw_pane_chrome(
    frame: &mut ratatui::Frame,
    [header, footer]: [Rect; 2],
    name: &str,
    title: &str,
    chips: &[(&str, &str)],
    note: Option<&str>,
) {
    if !header.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::raw(" ● ").fg(PICKER_MINT),
                Span::raw(name.to_string()).fg(PICKER_TEXT).bold(),
                Span::raw(" · ").fg(PICKER_MUTED),
                Span::raw(title.to_string()).fg(PICKER_FOCUS),
            ]))
            .style(Style::new().bg(PICKER_PANEL)),
            header,
        );
    }
    if !footer.is_empty() {
        let mut spans = vec![Span::raw(" ")];
        if let Some(note) = note {
            spans.push(Span::raw(note.to_string()).fg(PICKER_GOLD).bold());
            spans.push(Span::raw("   "));
        }
        for (key, label) in chips {
            if !key.is_empty() {
                spans.extend(
                    key_chip(key, label)
                        .spans
                        .into_iter()
                        .map(|span| Span::styled(span.content.into_owned(), span.style)),
                );
                spans.push(Span::raw("  "));
            }
        }
        frame.render_widget(
            Paragraph::new(Line::from(spans)).style(Style::new().bg(PICKER_BASE)),
            footer,
        );
    }
}

/// A coloured key and what it does, for the key hints.
fn key_chip<'a>(key: &'a str, label: &'a str) -> Line<'a> {
    Line::from(vec![
        Span::raw(key).fg(PICKER_GOLD).bg(PICKER_SELECTION).bold(),
        Span::raw(format!(" {label}")).fg(PICKER_MUTED),
    ])
}

/// `┄ TITLE ┄┄┄┄`, as wide as WIDTH.
fn rule_line<'a>(title: &'a str, width: u16, extra: Vec<Span<'a>>) -> Line<'a> {
    let mut spans = vec![
        Span::raw("┄ ").fg(PICKER_BORDER),
        Span::raw(title).fg(PICKER_FOCUS).bold(),
    ];
    spans.extend(extra);
    spans.push(Span::raw(" "));
    let used = Line::from(spans.clone()).width();
    spans.push(Span::raw("┄".repeat(usize::from(width).saturating_sub(used))).fg(PICKER_BORDER));
    Line::from(spans)
}

/// The provider's name, as shown in headings.
fn kind_name(kind: Kind) -> &'static str {
    match kind {
        Kind::Vnc => "VNC",
        Kind::Rdp => "RDP",
        Kind::Pikvm => "PiKVM",
        Kind::Openstack => "OpenStack",
        Kind::Oci => "OCI",
        Kind::Command => "Command",
        Kind::Ssh => "SSH",
        Kind::Ipmi => "IPMI",
        Kind::Scrcpy => "Android",
    }
}

fn kind_colour(kind: Kind) -> Color {
    match kind {
        Kind::Pikvm => Color::Cyan,
        kind => crate::icons::palette(kind).0,
    }
}

/// A dot, its colour and the state discovery reported, when it did.
fn host_state(info: &Info) -> Option<(&'static str, Color, String)> {
    status_of(&info.details)
}

/// The `Status` among DETAILS (what OpenStack or OCI report), upper-cased,
/// with its dot and colour.
fn status_of(details: &[(String, String)]) -> Option<(&'static str, Color, String)> {
    let state = details
        .iter()
        .find(|(label, _)| label == "Status")?
        .1
        .to_uppercase();
    let (dot, colour) = state_style(&state);
    Some((dot, colour, state))
}

/// The dot and colour of a server STATE: green when it runs, grey when it is
/// stopped, red when it failed or is gone, gold on the way between.
fn state_style(state: &str) -> (&'static str, Color) {
    match state.to_uppercase().as_str() {
        "ACTIVE" | "RUNNING" => ("●", PICKER_RUNNING),
        "SHUTOFF" | "STOPPED" | "SHELVED" | "SHELVED_OFFLOADED" | "SUSPENDED" | "PAUSED" => {
            ("○", PICKER_MUTED)
        }
        "ERROR" | "FAILED" | "TERMINATED" | "TERMINATING" | "DELETED" => ("●", PICKER_FAILED),
        _ => ("◐", PICKER_GOLD),
    }
}

/// The "Metadata" part of the details pane: the console's group and
/// metadata from the configuration.
fn metadata_lines(console: &Console, width: u16) -> Vec<Line<'_>> {
    let rows = console
        .group
        .iter()
        .map(|group| ("Group", group.as_str()))
        .chain(
            console
                .metadata
                .iter()
                .map(|(label, value)| (label.as_str(), value.as_str())),
        )
        .collect::<Vec<_>>();
    if rows.is_empty() {
        return Vec::new();
    }
    let label_width = rows
        .iter()
        .map(|(label, _)| label.chars().count())
        .max()
        .unwrap_or(0)
        .clamp(8, 16);
    [Line::default(), rule_line("Metadata", width, Vec::new())]
        .into_iter()
        .chain(rows.into_iter().map(|(label, value)| {
            Line::from(vec![
                Span::raw(format!(" {label:label_width$} ")).fg(PICKER_MUTED),
                Span::raw(value),
            ])
        }))
        .collect()
}

/// The "Server" part of the details pane.
fn server_lines(info: &Info, width: u16) -> Vec<Line<'_>> {
    let outdated = if info.outdated {
        vec![Span::raw(" (outdated)").fg(PICKER_GOLD)]
    } else {
        Vec::new()
    };
    let details = info
        .details
        .iter()
        .map(|(label, value)| (label.as_str(), value.as_str()))
        .chain([("Source", info.source.as_str())]);
    [Line::default(), rule_line("Server", width, outdated)]
        .into_iter()
        .chain(details.map(|(label, value)| {
            let mut spans = vec![Span::raw(format!(" {label:8} ")).fg(PICKER_MUTED)];
            if label == "Status" {
                let (dot, colour) = state_style(value);
                spans.push(Span::raw(format!("{dot} ")).fg(colour));
                spans.push(Span::raw(value).fg(colour).bold());
            } else {
                spans.push(Span::raw(value));
            }
            Line::from(spans)
        }))
        .collect()
}

/// Providers being asked in the background, each on a thread of its own so
/// that a slow one holds nothing up.
struct Discovery {
    answers: Receiver<Answer>,
    waiting: usize,
    cancel: Arc<AtomicBool>,
    threads: Vec<thread::JoinHandle<()>>,
}

/// Dropping it stops the clients still running, and waits until they are gone.
impl Drop for Discovery {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::SeqCst);
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

impl Discovery {
    /// Ask for the sources NAMES, unless there are none.
    fn start(config: &Config, names: Vec<String>) -> Option<Self> {
        if names.is_empty() {
            return None;
        }
        let (send, answers) = mpsc::channel();
        let waiting = names.len();
        let cancel = Arc::new(AtomicBool::new(false));
        let threads = names
            .into_iter()
            .map(|name| {
                let (send, config, cancel) = (send.clone(), config.clone(), cancel.clone());
                thread::spawn(move || {
                    if let Some(answer) = discovery::ask(&config, &name, &cancel) {
                        let _ = send.send(answer);
                    }
                })
            })
            .collect();
        Some(Self {
            answers,
            waiting,
            cancel,
            threads,
        })
    }

    /// The next answer that has arrived. `None` when there is none (yet).
    fn next(running: &mut Option<Self>) -> Option<Result<Answer, &'static str>> {
        let discovery = running.as_mut()?;
        let next = match discovery.answers.try_recv() {
            Ok(answer) => {
                discovery.waiting -= 1;
                Ok(answer)
            }
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err("Discovery stopped unexpectedly"),
        };
        if next.is_err() || discovery.waiting == 0 {
            *running = None;
        }
        Some(next)
    }
}

/// What the picker lists: the configuration and the cached hosts.
struct Hosts {
    base: Config,
    cache: Cache,
    refreshing: Option<Discovery>,
}

impl Hosts {
    /// Start with the cache, asking what is stale in the background.
    fn new(base: Config) -> Self {
        let cache = crate::discover::cache();
        let refreshing = Discovery::start(&base, cache.stale(&base));
        Self {
            base,
            cache,
            refreshing,
        }
    }

    fn list(&self) -> (Config, BTreeMap<String, Info>) {
        discovery::apply(&self.base, &self.cache)
    }

    fn busy(&self) -> bool {
        self.refreshing.is_some()
    }

    /// What is going on, for the status line.
    fn progress(&self) -> &'static str {
        if self.busy() { DISCOVERING } else { "" }
    }

    /// Ask every section again. The result is what to tell the user.
    fn refresh(&mut self) -> &'static str {
        if self.base.discover.is_empty() {
            return NO_SOURCES;
        }
        if self.refreshing.is_none() {
            let all = self.base.discover.keys().cloned().collect();
            self.refreshing = Discovery::start(&self.base, all);
        }
        DISCOVERING
    }

    /// Take in the answers that arrived. `Some` when there were any, with the
    /// problems to report.
    fn poll(&mut self) -> Option<Vec<String>> {
        let mut news = None;
        while let Some(next) = Discovery::next(&mut self.refreshing) {
            let problems: &mut Vec<String> = news.get_or_insert_default();
            match next {
                Ok(answer) => {
                    self.cache.record(&self.base, answer);
                    let stored = crate::discover::store(&self.cache);
                    *problems = crate::discover::problems(&self.base, &self.cache, stored);
                }
                Err(error) => problems.push(error.into()),
            }
        }
        news
    }
}

const DISCOVERING: &str = "Discovering hosts…";
const NO_SOURCES: &str = "No [discover] sections configured";
const REFRESHING_STATUS: &str = "Refreshing host status";

/// Whether KEY types a character into a text field.
fn is_text(key: KeyEvent) -> bool {
    matches!(key.code, KeyCode::Char(_))
        && !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
}

fn is_interrupt(key: KeyEvent) -> bool {
    key.code == KeyCode::Char('c') && key.modifiers == KeyModifiers::CONTROL
}

fn target_uri(input: &str) -> String {
    if input.contains("://") {
        input.to_owned()
    } else {
        format!("vnc://{input}")
    }
}

fn new_target(config: &Config, input: &str) -> Result<Console> {
    let input = input.trim();
    anyhow::ensure!(!input.is_empty(), "Enter a host or console URI.");
    let uri = target_uri(input);
    let url = url::Url::parse(&uri).map_err(|_| anyhow::anyhow!("Invalid host or console URI."))?;
    anyhow::ensure!(
        url.password().is_none(),
        "Enter credentials only when prompted."
    );
    anyhow::ensure!(
        url.query_pairs().all(|(key, _)| matches!(
            key.as_ref(),
            "cloud" | "profile" | "views" | "allow_remote" | "read_only" | "view_only"
        )),
        "Use cloud, profile, views, allow_remote, read_only or view_only in the URI query."
    );
    let mut args = crate::OpenArgs::default();
    if url.scheme() == "https" {
        args.kind = Some(console_core::config::Kind::Pikvm);
    }
    if args.kind.is_some() {
        anyhow::ensure!(
            url.username().is_empty() && url.query().is_none(),
            "Enter the PiKVM HTTPS origin without credentials or options."
        );
    }
    crate::adhoc::resolve(config, &uri, &args).map_err(|err| {
        if format!("{err:#}").contains("set allow_remote") {
            anyhow::anyhow!("Add ?allow_remote=true to explicitly allow unencrypted remote VNC.")
        } else {
            anyhow::anyhow!("Check the host, protocol, port and connection options.")
        }
    })
}

fn new_connection(
    screen: &mut Screen,
    picker: &mut Picker,
    keys: &Keys,
    config: &Config,
) -> Result<Option<Console>> {
    let _paste = BracketedPaste::enable(true);
    let mut target = String::new();
    let mut message = "Host or URI (vnc://, rdp://, oci://, openstack://, https://)".to_owned();
    loop {
        screen.terminal().draw(|f| {
            picker.draw(f, keys);
            let area = f.area();
            let width = area.width.min(64);
            let height = area.height.min(5);
            let dialog = Rect::new(
                area.x + (area.width - width) / 2,
                area.y + (area.height - height) / 2,
                width,
                height,
            );
            f.render_widget(Clear, dialog);
            let border = Block::bordered()
                .title(" New connection ")
                .border_style(Style::new().fg(Color::Cyan));
            let input = if height >= 3 {
                let inner = border.inner(dialog);
                f.render_widget(border, dialog);
                inner
            } else {
                dialog
            };
            let tail = target
                .chars()
                .rev()
                .take(usize::from(input.width.saturating_sub(1)))
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<String>();
            f.render_widget(
                Paragraph::new(vec![
                    Line::from(format!("{tail}▏")),
                    Line::from(message.as_str()).dim(),
                    Line::from("Enter open   Esc cancel").dim(),
                ]),
                input,
            );
        })?;
        match event::read()? {
            Event::Key(key) if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
                if keys.is(Action::Quit, key) || is_interrupt(key) {
                    return Err(console_core::terminal::Quit.into());
                }
                match key.code {
                    KeyCode::Esc => return Ok(None),
                    KeyCode::Enter => match new_target(config, &target) {
                        Ok(console) => return Ok(Some(console)),
                        Err(error) => message = error.to_string(),
                    },
                    KeyCode::Backspace => {
                        target.pop();
                    }
                    KeyCode::Char(c)
                        if !key
                            .modifiers
                            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                            && !c.is_control()
                            && target.len() < 4096 =>
                    {
                        target.push(c)
                    }
                    _ => {}
                }
            }
            Event::Paste(text) => {
                let text = text.trim();
                if !text.chars().any(char::is_control)
                    && target.len().saturating_add(text.len()) <= 4096
                {
                    let candidate = format!("{target}{text}");
                    if url::Url::parse(&target_uri(&candidate))
                        .is_ok_and(|url| url.password().is_some())
                    {
                        message = "Enter credentials only when prompted.".into();
                    } else {
                        target = candidate;
                    }
                }
            }
            _ => {}
        }
    }
}

/// The picker: choose a console and open it; back to the list afterwards.
pub fn pick(
    config: Config,
    read_only: bool,
    fullscreen: bool,
    query: Option<&str>,
    group: Option<&str>,
) -> Result<i32> {
    let keys = Keys::new(&config.tui.keys)?;
    let mut hosts = Hosts::new(config);
    let (mut config, info) = hosts.list();
    let mut picker = Picker::new(&config, read_only);
    picker.only_group = group.map(str::to_string);
    picker.search(query.unwrap_or_default());
    picker.check_keys(&keys);
    picker.discovers = !hosts.base.discover.is_empty();
    picker.info = info;
    if hosts.busy() {
        picker.status = hosts.progress().into();
    }
    let mut screen = Screen::enter();
    // Stop commands and extra commands still running, in the background.
    let cleanups: RefCell<Vec<Cleanup>> = RefCell::new(Vec::new());
    let mut ipmi_queries = ipmi::Queries::new();
    'picker: loop {
        ipmi_queries.update(&config, &mut picker);
        if picker.status == REFRESHING_STATUS && !ipmi_queries.busy() {
            picker.status.clear();
        }
        let mut powered = false;
        cleanups.borrow_mut().retain_mut(|cleanup| {
            let Some(outcome) = cleanup.poll() else {
                return true;
            };
            match (outcome, &cleanup.command) {
                (Err(error), _) => picker.status = format!("{}: {error:#}", cleanup.name),
                (Ok(()), Some(command)) => {
                    picker.status = format!("{}: {command} done", cleanup.name);
                }
                (Ok(()), None) => {}
            }
            powered |= matches!(cleanup.job, Job::Thread(_));
            false
        });
        // The hosts' ON and OFF are out of date after a power command.
        if powered {
            ipmi_queries.refresh(&mut picker);
        }
        picker.background = cleanups.borrow().iter().map(Cleanup::label).collect();
        if let Some(problems) = hosts.poll() {
            let (found, info) = hosts.list();
            config = found;
            picker.reload(&config, info);
            picker.check_keys(&keys);
            picker.status = if problems.is_empty() {
                hosts.progress().into()
            } else {
                problems.join("; ")
            };
        }
        screen.terminal().draw(|f| picker.draw(f, &keys))?;
        if (hosts.busy() || !picker.background.is_empty() || ipmi_queries.active())
            && !event::poll(Duration::from_millis(200))?
        {
            continue;
        }
        let mut temporary = None;
        let action = match event::read()? {
            Event::Mouse(mouse) => picker.mouse(mouse),
            Event::Key(k) if k.kind == KeyEventKind::Press => {
                picker.last_click = None;
                if keys.is(Action::Quit, k) || is_interrupt(k) {
                    break;
                }
                if picker.help {
                    match k.code {
                        KeyCode::Up => picker.help_scroll = picker.help_scroll.saturating_sub(1),
                        KeyCode::Down => picker.help_scroll = picker.help_scroll.saturating_add(1),
                        KeyCode::PageUp => {
                            picker.help_scroll = picker.help_scroll.saturating_sub(8)
                        }
                        KeyCode::PageDown => {
                            picker.help_scroll = picker.help_scroll.saturating_add(8)
                        }
                        _ => picker.help = false,
                    }
                    continue;
                }
                if k.modifiers.is_empty() {
                    match k.code {
                        KeyCode::Left => {
                            picker.focus_filter();
                            continue;
                        }
                        KeyCode::Right => {
                            picker.focus_details();
                            continue;
                        }
                        _ => {}
                    }
                }
                if keys.is(Action::NewConnection, k) {
                    let Some(console) = new_connection(&mut screen, &mut picker, &keys, &config)?
                    else {
                        continue;
                    };
                    temporary = Some(console);
                    Some(OpenView::Default)
                } else if keys.is(Action::Refresh, k) && !(picker.filtering && is_text(k)) {
                    let watching = ipmi_queries.refresh(&mut picker);
                    picker.status = if watching && hosts.base.discover.is_empty() {
                        REFRESHING_STATUS
                    } else {
                        hosts.refresh()
                    }
                    .into();
                    continue;
                } else if keys.is(Action::GlobalSearch, k) {
                    let known = hosts.cache.listed_ids(&hosts.base);
                    match search::show(&mut screen, &keys, &hosts.base, &config, &known)? {
                        search::Outcome::Back => continue,
                        search::Outcome::Quit => break,
                        search::Outcome::Open(console, view) => {
                            temporary = Some(*console);
                            Some(OpenView::View(view))
                        }
                    }
                } else if keys.is(Action::Filter, k) {
                    picker.focus_filter();
                    picker.status.clear();
                    continue;
                } else if keys.is(Action::Help, k) {
                    picker.help_scroll = 0;
                    picker.help = true;
                    continue;
                } else if keys.is(Action::Commands, k) {
                    let Some(console) = picker.selected_console().cloned() else {
                        continue;
                    };
                    if console.extra_commands.is_empty() {
                        picker.status = format!("{} has no extra commands", console.name);
                    } else if let Some(index) =
                        command_palette(&mut screen, &mut picker, &keys, &console)?
                    {
                        run_extra_command(&mut picker, &cleanups, &console, index);
                    }
                    continue;
                } else if let Some(index) = picker.extra_command_for(k) {
                    if let Some(console) = picker.selected_console().cloned() {
                        run_extra_command(&mut picker, &cleanups, &console, index);
                    }
                    continue;
                } else if picker.filtering
                    && !matches!(
                        k.code,
                        KeyCode::Enter
                            | KeyCode::Tab
                            | KeyCode::BackTab
                            | KeyCode::Up
                            | KeyCode::Down
                    )
                {
                    match k.code {
                        KeyCode::Esc if picker.filter.is_empty() => break,
                        KeyCode::Esc => picker.filter.clear(),
                        KeyCode::Backspace => {
                            picker.filter.pop();
                        }
                        KeyCode::Char(c)
                            if !k
                                .modifiers
                                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                        {
                            picker.filter.push(c);
                        }
                        _ => continue,
                    }
                    picker
                        .state
                        .select((!picker.visible().is_empty()).then_some(0));
                    continue;
                } else {
                    if matches!(k.code, KeyCode::Tab | KeyCode::BackTab) {
                        picker.toggle_focus();
                        continue;
                    }
                    if keys.is(Action::Back, k) {
                        break;
                    } else if keys.is(Action::Down, k) {
                        picker.step(1);
                        continue;
                    } else if keys.is(Action::Up, k) {
                        picker.step(-1);
                        continue;
                    } else if keys.is(Action::First, k) {
                        picker.step(isize::MIN / 2);
                        continue;
                    } else if keys.is(Action::Last, k) {
                        picker.step(isize::MAX / 2);
                        continue;
                    } else if keys.is(Action::Open, k) {
                        Some(picker.open_focused())
                    } else if keys.is(Action::Graphical, k) {
                        Some(OpenView::Graphical)
                    } else if keys.is(Action::Text, k) {
                        Some(OpenView::Text)
                    } else {
                        continue;
                    }
                }
            }
            _ => continue,
        };
        let Some(action) = action else { continue };
        let mut console = if let Some(console) = temporary {
            console
        } else {
            let Some(i) = picker.selected() else { continue };
            match &picker.rows[i].console {
                Ok(c) => c.clone(),
                Err(e) => {
                    picker.status = format!("{}: {e}", picker.rows[i].name);
                    continue;
                }
            }
        };
        if picker.read_only {
            force_read_only(&mut console);
        }
        let index = match action {
            OpenView::Default => Some(0),
            OpenView::View(index) => Some(index),
            OpenView::Graphical | OpenView::Text => console
                .views
                .iter()
                .position(|v| v.target.graphical() == (action == OpenView::Graphical)),
        };
        let Some(index) = index else {
            picker.status = format!(
                "{} has no {} view",
                console.name,
                if action == OpenView::Graphical {
                    "graphical"
                } else {
                    "text"
                }
            );
            continue;
        };
        if crate::run::needs_password(&console)
            && let Err(error) = screen.suspend(|| crate::run::prompt_for_password(&mut console))
        {
            picker.status = format!("{}: {error:#}", console.name);
            continue;
        }
        let unlock = |screen: &mut Screen, view: &View| {
            crate::run::unlock_view(view, |rbw| screen.suspend(|| crate::run::unlock_rbw(rbw)))
        };
        if let Err(error) = unlock(&mut screen, &console.views[index]) {
            picker.status = format!("{}: {error:#}", console.name);
            continue;
        }
        let mut quit = false;
        let result = crate::run::session_with(
            &console,
            &mut screen,
            |screen, field, command| {
                if field == "stop_command" {
                    // The picker comes back at once; the status line shows it.
                    cleanups.borrow_mut().push(Cleanup {
                        name: console.name.clone(),
                        command: None,
                        job: Job::Child(crate::run::spawn_hook(field, command)?),
                    });
                    return Ok(());
                }
                run_hook(screen, &console.name, field, command)
            },
            |screen, target| wait_for(screen, &console.name, target),
            |screen| {
                let mut view = console.views[index].clone();
                loop {
                    let more = console.views.len() > 1;
                    let exit = if let Some(endpoint) = openstack_log(&view) {
                        log::show(screen, &console.name, endpoint, more, &keys)?
                    } else if matches!(view.target, Target::OciSerial(_)) {
                        oci_serial(screen, &console, &view, &keys)?
                    } else if let Target::Ssh(target) = &view.target {
                        ssh_session(screen, &console, target, &keys)?
                    } else if let Target::Ipmi(ipmi) = &view.target {
                        ipmi_session(screen, &console, ipmi, more, &keys)?
                    } else if view.target.graphical() {
                        viewer_loop(screen, &console, &view, more, &keys, fullscreen)?
                    } else {
                        break screen.suspend(|| crate::run::external(&console, &view));
                    };
                    match exit {
                        Exit::Back => break Ok(0),
                        Exit::Restart => {}
                        Exit::Quit => {
                            quit = true;
                            break Ok(0);
                        }
                        Exit::Next => {
                            view = next_view(&console, &view);
                            unlock(screen, &view)?;
                        }
                    }
                }
            },
        );
        if quit
            || result
                .as_ref()
                .is_err_and(|e| e.is::<console_core::terminal::Quit>())
        {
            break 'picker;
        }
        picker.status = match result {
            Ok(0) => String::new(),
            Ok(code) => format!("{}: exited with status {code}", console.name),
            Err(e) => format!("{}: {e:#}", console.name),
        };
    }
    Ok(0)
}

/// Start extra command INDEX of CONSOLE in the background; the status line
/// shows it until it ends.
fn run_extra_command(
    picker: &mut Picker,
    cleanups: &RefCell<Vec<Cleanup>>,
    console: &Console,
    index: usize,
) {
    let command = &console.extra_commands[index];
    if picker.read_only {
        picker.status = format!(
            "{}: extra commands do not run in read-only mode",
            console.name
        );
        return;
    }
    let job = match &command.power {
        Some(power) => {
            let power = power.clone();
            Job::Thread(Some(thread::spawn(move || power.run())))
        }
        None => match crate::run::spawn_extra(&console.name, command) {
            Ok(child) => Job::Child(child),
            Err(error) => {
                picker.status = format!("{}: {error:#}", console.name);
                return;
            }
        },
    };
    picker.status.clear();
    cleanups.borrow_mut().push(Cleanup {
        name: console.name.clone(),
        command: Some(command.name.clone()),
        job,
    });
}

/// The extra commands of CONSOLE in a dialog over the picker: the one to
/// run, or `None` when the dialog is closed.
fn command_palette(
    screen: &mut Screen,
    picker: &mut Picker,
    keys: &Keys,
    console: &Console,
) -> Result<Option<usize>> {
    let commands = &console.extra_commands;
    let chords: Vec<Option<Chord>> = commands
        .iter()
        .map(|command| {
            command
                .key
                .as_deref()
                .and_then(|key| Chord::parse(key).ok())
        })
        .collect();
    let mut selected = 0usize;
    loop {
        screen.terminal().draw(|f| {
            picker.draw(f, keys);
            draw_palette(f, console, selected);
        })?;
        if !event::poll(Duration::from_millis(200))? {
            continue;
        }
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            continue;
        }
        if keys.is(Action::Quit, key) {
            return Err(console_core::terminal::Quit.into());
        }
        if is_interrupt(key) {
            return Ok(None);
        }
        if let Some(index) = chords
            .iter()
            .position(|chord| chord.is_some_and(|chord| chord.matches(key)))
        {
            return Ok(Some(index));
        }
        if keys.is(Action::Open, key) {
            return Ok(Some(selected));
        } else if keys.is(Action::Back, key) || keys.is(Action::Commands, key) {
            return Ok(None);
        } else if keys.is(Action::Down, key) || key.code == KeyCode::Tab {
            selected = (selected + 1) % commands.len();
        } else if keys.is(Action::Up, key) || key.code == KeyCode::BackTab {
            selected = selected.checked_sub(1).unwrap_or(commands.len() - 1);
        } else if keys.is(Action::First, key) {
            selected = 0;
        } else if keys.is(Action::Last, key) {
            selected = commands.len() - 1;
        }
    }
}

/// The command palette of CONSOLE, centred on the screen.
fn draw_palette(f: &mut ratatui::Frame, console: &Console, selected: usize) {
    let commands = &console.extra_commands;
    let key_width = commands
        .iter()
        .map(|command| command.key.as_deref().map_or(0, |key| key.chars().count()))
        .max()
        .unwrap_or(0);
    let name_width = commands
        .iter()
        .map(|command| command.name.chars().count())
        .max()
        .unwrap_or(0);
    let title = format!(" Commands · {} ", console.name);
    let footer = "Enter run · Esc close";
    let area = f.area();
    let inner_width = (name_width + key_width + 6)
        .max(title.chars().count())
        .max(footer.len() + 2);
    let width = u16::try_from(inner_width + 2)
        .unwrap_or(u16::MAX)
        .min(area.width);
    let height = u16::try_from(commands.len() + 4)
        .unwrap_or(u16::MAX)
        .min(area.height);
    let dialog = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    f.render_widget(Clear, dialog);
    let frame = Block::bordered()
        .border_type(BorderType::Rounded)
        .style(Style::new().fg(PICKER_TEXT).bg(PICKER_PANEL))
        .border_style(Style::new().fg(PICKER_FOCUS))
        .title(Span::raw(title).fg(PICKER_TEXT).bold());
    let inner = frame.inner(dialog);
    f.render_widget(frame, dialog);
    let [list, _, hints] = Layout::vertical([
        Constraint::Min(0),
        Constraint::Length(u16::from(inner.height > 2)),
        Constraint::Length(u16::from(inner.height > 1)),
    ])
    .areas(inner);
    let row_width = usize::from(list.width);
    let offset = (selected + 1).saturating_sub(usize::from(list.height));
    let lines = commands
        .iter()
        .enumerate()
        .skip(offset)
        .map(|(i, command)| {
            let focused = i == selected;
            let mut spans = vec![
                if focused {
                    Span::raw(" ▶ ").fg(PICKER_FOCUS)
                } else {
                    Span::raw(" • ").fg(PICKER_MINT)
                },
                Span::raw(command.name.as_str()),
            ];
            if let Some(key) = &command.key {
                let used = Line::from(spans.clone()).width() + key.chars().count() + 1;
                spans.push(Span::raw(" ".repeat(row_width.saturating_sub(used).max(1))));
                spans.push(Span::raw(key.as_str()).fg(PICKER_GOLD).bold());
            }
            let line = Line::from(spans);
            if focused {
                line.style(Style::new().bg(PICKER_SELECTION).bold())
            } else {
                line
            }
        })
        .collect::<Vec<_>>();
    f.render_widget(Paragraph::new(lines), list);
    f.render_widget(Line::from(format!(" {footer}")).fg(PICKER_MUTED), hints);
}

fn next_view(console: &Console, view: &View) -> View {
    let i = console.views.iter().position(|v| v == view).unwrap_or(0);
    console.views[(i + 1) % console.views.len()].clone()
}

/// Make every view of CONSOLE read-only (`console tui --read-only`).
fn force_read_only(console: &mut Console) {
    console.read_only = true;
    for view in &mut console.views {
        if let Target::Vnc(e) | Target::Rdp(e) = &mut view.target {
            e.read_only = true;
            e.view_only = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pikvm_graphical_view_is_labeled_kvm() {
        assert_eq!(connection_label(Kind::Pikvm, ViewKind::Vnc), "KVM");
        assert_eq!(connection_label(Kind::Ipmi, ViewKind::Vnc), "KVM");
        assert_eq!(connection_label(Kind::Oci, ViewKind::Vnc), "VNC");
    }

    #[test]
    fn new_connection_resolves_ephemeral_targets_and_rejects_credentials() {
        let config = Config::default();
        let vnc = new_target(&config, "127.0.0.1:5901").unwrap();
        assert_eq!(vnc.kind, console_core::config::Kind::Vnc);
        assert_eq!(vnc.views[0].kind, ViewKind::Vnc);
        let rdp = new_target(&config, "rdp://user@example.com:3390").unwrap();
        assert_eq!(rdp.views[0].kind, ViewKind::Rdp);
        assert!(config.consoles.is_empty());
        let error = new_target(&config, "rdp://user:fixture-value@example.com")
            .unwrap_err()
            .to_string();
        assert_eq!(error, "Enter credentials only when prompted.");
        assert!(new_target(&config, "rdp://example.com?password_command=fixture-value").is_err());
        assert!(new_target(&config, "vnc://example.com?allow_remote=true").is_ok());
    }

    fn config() -> Config {
        Config::parse(
            r#"
[consoles.lab]
type = "vnc"
description = "the lab desktop"

[consoles.web]
type = "openstack"

[consoles.broken]
type = "vnc"
host = "10.9.9.9"
"#,
            std::path::Path::new("c.toml"),
        )
        .unwrap()
    }

    #[test]
    fn server_states_have_colours() {
        assert_eq!(state_style("ACTIVE").1, PICKER_RUNNING);
        assert_eq!(state_style("Running").1, PICKER_RUNNING);
        assert_eq!(state_style("SHUTOFF").1, PICKER_MUTED);
        assert_eq!(state_style("STOPPED").1, PICKER_MUTED);
        assert_eq!(state_style("ERROR").1, PICKER_FAILED);
        assert_eq!(state_style("PROVISIONING").1, PICKER_GOLD);
        let details = vec![("Status".to_string(), "running".to_string())];
        assert_eq!(status_of(&details).unwrap().2, "RUNNING");
        let info = Info {
            source: "prod".into(),
            outdated: false,
            details,
        };
        let line = server_lines(&info, 40)[2].clone();
        assert!(
            line.spans
                .iter()
                .any(|s| s.style.fg == Some(PICKER_RUNNING))
        );
    }

    #[test]
    fn extra_command_keys_run_from_the_picker_and_are_checked() {
        let keys = Keys::new(&Default::default()).unwrap();
        let config = Config::parse(
            r#"
[consoles.kvm]
type = "command"
command = "true"
extra_commands = [
  { name = "Power on", command = "true", key = "alt-o" },
  { name = "Power off", command = "true", key = "O" },
  { name = "Reset", command = "true" },
]

[consoles.clash]
type = "command"
command = "true"
extra_commands = [{ name = "x", command = "true", key = "ctrl-p" }]

[consoles.typo]
type = "command"
command = "true"
extra_commands = [{ name = "x", command = "true", key = "hyper-x" }]
"#,
            std::path::Path::new("c.toml"),
        )
        .unwrap();
        let mut picker = Picker::new(&config, false);
        picker.check_keys(&keys);
        let error = |name: &str| {
            picker
                .rows
                .iter()
                .find(|row| row.name == name)
                .unwrap()
                .console
                .clone()
                .err()
        };
        assert!(error("kvm").is_none());
        assert!(error("clash").unwrap().contains("already uses ctrl-p"));
        assert!(error("typo").unwrap().contains("invalid key"));

        picker.filter = "kvm".into();
        picker.state.select(Some(0));
        let alt_o = KeyEvent::new(KeyCode::Char('o'), KeyModifiers::ALT);
        let shift_o = KeyEvent::new(KeyCode::Char('O'), KeyModifiers::SHIFT);
        assert_eq!(picker.extra_command_for(alt_o), Some(0));
        // A key that types text goes to the filter while it has the focus.
        assert_eq!(picker.extra_command_for(shift_o), None);
        picker.filtering = false;
        assert_eq!(picker.extra_command_for(shift_o), Some(1));
    }

    #[test]
    fn groups_head_their_consoles_and_metadata_is_shown_and_searched() {
        use ratatui::backend::TestBackend;
        let keys = Keys::new(&Default::default()).unwrap();
        let config = Config::parse(
            r#"
[consoles.b-1]
type = "command"
command = "true"
group = "edge-b"
metadata = { Role = "storage", NetBox = "https://netbox.example.com/dcim/devices/7/" }

[consoles.a-1]
type = "command"
command = "true"
group = "edge-a"
metadata = { Role = "compute" }

[consoles.b-2]
type = "command"
command = "true"
group = "edge-b"
"#,
            std::path::Path::new("c.toml"),
        )
        .unwrap();
        let mut picker = Picker::new(&config, false);
        let names = |p: &Picker| {
            p.visible()
                .iter()
                .map(|&i| p.rows[i].name.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&picker), ["a-1", "b-1", "b-2"]);
        picker.step(1);
        let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 25)).unwrap();
        terminal.draw(|f| picker.draw(f, &keys)).unwrap();
        let rendered = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        for text in [
            "edge-a",
            "edge-b",
            "Metadata",
            "storage",
            "netbox.example.com",
        ] {
            assert!(rendered.contains(text), "{text}: {rendered}");
        }
        picker.filter = "storage".into();
        assert_eq!(names(&picker), ["b-1"]);
        picker.filter = "edge-a".into();
        assert_eq!(names(&picker), ["a-1"]);
    }

    #[test]
    fn server_details_are_shown_searched_and_survive_a_reload() {
        use ratatui::backend::TestBackend;
        let keys = Keys::new(&Default::default()).unwrap();
        let mut picker = Picker::new(&config(), false);
        let info = BTreeMap::from([(
            "web".to_string(),
            Info {
                source: "prod".into(),
                outdated: true,
                details: vec![("FIP".into(), "192.0.2.7".into())],
            },
        )]);
        picker.step(1);
        picker.reload(&config(), info);
        assert_eq!(picker.selected(), Some(2));
        let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 25)).unwrap();
        terminal.draw(|f| picker.draw(f, &keys)).unwrap();
        let rendered = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        for text in ["Server", "(outdated)", "192.0.2.7", "prod"] {
            assert!(rendered.contains(text), "{text}: {rendered}");
        }
        picker.filter = "192.0.2".into();
        assert_eq!(picker.visible(), [2]);
    }

    #[test]
    fn the_picker_filters_by_name_and_description() {
        let mut p = Picker::new(&config(), false);
        // Grouped by type; the console that does not resolve comes last.
        assert_eq!(p.visible(), [1, 2, 0]);
        p.filter = "desk".into();
        assert_eq!(p.visible(), [1]);
        p.filter = "WEB".into();
        assert_eq!(p.visible(), [2]);
        assert!(
            p.rows[0].console.is_err(),
            "broken is listed, with its error"
        );
    }

    #[test]
    fn configured_keys_replace_defaults_and_quit_matches_only_its_chord() {
        let mut config = config();
        config
            .tui
            .keys
            .insert("graphical".into(), vec!["alt-v".into()]);
        let keys = Keys::new(&config.tui.keys).unwrap();
        assert!(!keys.is(
            Action::Graphical,
            KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE)
        ));
        assert!(keys.is(
            Action::Graphical,
            KeyEvent::new(KeyCode::Char('v'), KeyModifiers::ALT)
        ));
        assert!(!keys.is(
            Action::Quit,
            KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL)
        ));
        assert!(!keys.is(
            Action::Quit,
            KeyEvent::new(
                KeyCode::Char('q'),
                KeyModifiers::CONTROL | KeyModifiers::ALT
            )
        ));
        assert!(keys.is(
            Action::Quit,
            KeyEvent::new(KeyCode::Char('q'), KeyModifiers::SHIFT | KeyModifiers::ALT)
        ));
        assert!(keys.is(
            Action::Quit,
            KeyEvent::new(KeyCode::Char('Q'), KeyModifiers::ALT)
        ));
    }

    #[test]
    fn picker_renders_details_across_layouts() {
        let keys = Keys::new(&Default::default()).unwrap();
        let mut picker = Picker::new(&config(), false);
        picker.icons = true;
        for (w, h) in [(1, 1), (46, 10), (65, 22), (100, 25)] {
            use ratatui::backend::TestBackend;
            let mut terminal = ratatui::Terminal::new(TestBackend::new(w, h)).unwrap();
            terminal.draw(|f| picker.draw(f, &keys)).unwrap();
            let rendered = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>();
            if w >= 65 {
                assert!(rendered.contains("Hosts"), "{rendered}");
                assert!(rendered.contains("Details"), "{rendered}");
                assert!(rendered.contains("the lab desktop"), "{rendered}");
                assert!(rendered.contains("Connections"), "{rendered}");
                let rule = (picker.view_area.x, picker.view_area.y - 1);
                assert_eq!(
                    terminal.backend().buffer().cell(rule).unwrap().symbol(),
                    "┄"
                );
                assert!(
                    rendered.contains("╭") && rendered.contains("╯"),
                    "{rendered}"
                );
                // The groups have headings.
                assert!(rendered.contains("OpenStack"), "{rendered}");
                assert!(rendered.contains("Invalid"), "{rendered}");
                assert!(rendered.contains("• VNC"), "{rendered}");
                assert!(!rendered.contains("(default)"), "{rendered}");
                assert!(!rendered.contains("openstack"), "{rendered}");
                let kind = console_core::config::Kind::Vnc;
                let buffer = terminal.backend().buffer();
                // Below the VNC heading, after the selection mark and the indent.
                let host_row = picker.list_area.y + 1;
                let glyph = buffer.cell((picker.list_area.x + 3, host_row)).unwrap();
                assert_eq!(glyph.symbol(), crate::icons::glyph(kind));
                assert_eq!(glyph.fg, crate::icons::palette(kind).0);
                let name = buffer
                    .cell((
                        picker.list_area.x
                            + 3
                            + Line::raw(crate::icons::glyph(kind)).width() as u16
                            + 1,
                        host_row,
                    ))
                    .unwrap();
                assert_eq!(name.symbol(), "l");
                assert_eq!(name.fg, PICKER_TEXT);
                let cells = &buffer.content;
                let icon = cells
                    .iter()
                    .filter(|cell| cell.symbol() == crate::icons::glyph(kind))
                    .nth(1)
                    .unwrap();
                assert_eq!(icon.fg, crate::icons::palette(kind).0);
                let label = cells
                    .windows(3)
                    .find(|cells| cells.iter().map(|cell| cell.symbol()).eq(["v", "n", "c"]))
                    .unwrap();
                assert!(label.iter().all(|cell| cell.fg == PICKER_TEXT));
            }
        }
    }

    #[test]
    fn a_query_fills_the_filter_and_selects_the_first_match() {
        let mut picker = Picker::new(&config(), false);
        picker.search("WEB");
        assert_eq!(picker.filter, "WEB");
        let visible = picker.visible();
        assert!(!visible.is_empty());
        assert!(visible.iter().all(|&i| picker.rows[i].name != "lab"));
        assert_eq!(picker.state.selected(), Some(0));
        picker.search("no such console");
        assert_eq!(picker.state.selected(), None);
    }

    #[test]
    fn a_group_limits_the_picker_to_its_consoles() {
        let config = Config::parse(
            r#"
[consoles.a]
type = "vnc"
group = "Edge-1"

[consoles.b]
type = "vnc"
group = "edge-2"

[consoles.c]
type = "vnc"
"#,
            std::path::Path::new("c.toml"),
        )
        .unwrap();
        let mut picker = Picker::new(&config, false);
        picker.only_group = Some("edge-1".into());
        picker.search("");
        let names = |p: &Picker| {
            p.visible()
                .into_iter()
                .map(|i| p.rows[i].name.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&picker), ["a"]);
        picker.search("b");
        assert!(names(&picker).is_empty());
    }

    #[test]
    fn picker_mouse_uses_the_visible_row_offset() {
        let mut picker = Picker::new(&config(), false);
        picker.list_area = Rect::new(4, 4, 20, 1);
        *picker.list_state.offset_mut() = 1;
        let click = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 4,
            row: 4,
            modifiers: KeyModifiers::NONE,
        };
        assert_eq!(picker.mouse(click), None);
        assert_eq!(picker.selected(), Some(2));
        assert_eq!(
            picker.mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                ..click
            }),
            None
        );
        assert_eq!(picker.mouse(click), Some(picker.open_focused()));
        let scroll = MouseEvent {
            kind: MouseEventKind::ScrollDown,
            ..click
        };
        assert_eq!(picker.mouse(scroll), None);
        assert_eq!(picker.selected(), Some(0));
        // With headings, a click on one selects nothing.
        picker.display = vec![None, Some(0), Some(1)];
        picker.list_area = Rect::new(4, 4, 20, 3);
        *picker.list_state.offset_mut() = 0;
        assert_eq!(picker.mouse(click), None);
        assert_eq!(picker.selected(), Some(0));
        assert_eq!(
            picker.mouse(MouseEvent {
                row: click.row + 2,
                ..click
            }),
            None
        );
        assert_eq!(picker.selected(), Some(2));
    }

    #[test]
    fn detail_pane_focus_and_mouse_address_the_exact_view() {
        use ratatui::backend::TestBackend;
        let mut picker = Picker::new(&config(), false);
        picker.step(1);
        let keys = Keys::new(&Default::default()).unwrap();
        let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 25)).unwrap();
        terminal.draw(|f| picker.draw(f, &keys)).unwrap();
        let host = picker.selected();
        assert_eq!(picker.open_focused(), OpenView::Default);
        picker.toggle_focus();
        assert_eq!(picker.open_focused(), OpenView::View(0));
        picker.step(1);
        assert_eq!(picker.selected(), host);
        assert_eq!(picker.open_focused(), OpenView::View(1));
        picker.focus_details();
        assert_eq!(picker.open_focused(), OpenView::View(1));
        picker.focus_filter();
        assert!(picker.filtering);
        assert_eq!(picker.open_focused(), OpenView::Default);
        picker.focus_details();
        assert!(!picker.filtering);
        assert_eq!(picker.open_focused(), OpenView::View(0));
        picker.toggle_focus();
        assert_eq!(picker.open_focused(), OpenView::Default);
        let first = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: picker.view_area.x,
            row: picker.view_area.y,
            modifiers: KeyModifiers::NONE,
        };
        let second = MouseEvent {
            row: first.row + 1,
            ..first
        };
        assert_eq!(picker.mouse(first), None);
        assert_eq!(picker.mouse(second), None);
        assert_eq!(picker.open_focused(), OpenView::View(1));
        assert_eq!(picker.mouse(second), Some(OpenView::View(1)));
    }

    #[test]
    fn short_picker_places_details_beside_the_list_and_compact_picker_can_switch_panes() {
        use ratatui::backend::TestBackend;
        let keys = Keys::new(&Default::default()).unwrap();
        let mut picker = Picker::new(&config(), false);
        picker.step(1);
        for (width, height, side) in [(50, 9, true), (50, 25, false)] {
            let mut terminal = ratatui::Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|frame| picker.draw(frame, &keys)).unwrap();
            assert!(!picker.list_area.is_empty() && !picker.view_area.is_empty());
            let buffer = terminal.backend().buffer();
            // The key hints take the bottom row of the screen.
            assert_eq!(buffer[(1, height - 1)].symbol(), "?");
            assert_eq!(buffer[(3, height - 1)].symbol(), "k");
            if side {
                assert!(picker.view_area.x >= picker.list_area.right());
                // 24 columns, less the frame.
                assert_eq!(picker.list_area.width, 22);
                assert_eq!(picker.filter_area.right(), picker.list_area.right());
                assert_eq!(picker.filter_area.bottom(), height - 2);
                assert!(picker.filter_area.right() <= picker.view_area.x);
            } else {
                assert!(picker.view_area.y >= picker.filter_area.bottom());
            }
        }
        let mut terminal = ratatui::Terminal::new(TestBackend::new(28, 8)).unwrap();
        terminal.draw(|frame| picker.draw(frame, &keys)).unwrap();
        assert!(picker.view_area.is_empty());
        picker.toggle_focus();
        terminal.draw(|frame| picker.draw(frame, &keys)).unwrap();
        assert!(picker.list_area.is_empty());
        assert!(!picker.view_area.is_empty());
        assert_eq!(picker.open_focused(), OpenView::View(0));
    }

    #[test]
    fn mouse_drag_resizes_both_picker_layouts_without_activating_a_view() {
        use ratatui::backend::TestBackend;
        let keys = Keys::new(&Default::default()).unwrap();
        for height in [9, 25] {
            let mut picker = Picker::new(&config(), false);
            picker.step(1);
            let mut terminal = ratatui::Terminal::new(TestBackend::new(50, height)).unwrap();
            terminal.draw(|frame| picker.draw(frame, &keys)).unwrap();
            let divider = picker.divider.unwrap();
            let start = MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: divider.hit.x,
                row: divider.hit.y,
                modifiers: KeyModifiers::NONE,
            };
            let moved = match divider.axis {
                SplitAxis::Columns => MouseEvent {
                    column: start.column + 5,
                    ..start
                },
                SplitAxis::Rows => MouseEvent {
                    row: start.row - 2,
                    ..start
                },
            };
            assert_eq!(picker.mouse(start), None);
            assert_eq!(
                picker.mouse(MouseEvent {
                    kind: MouseEventKind::Drag(MouseButton::Left),
                    ..moved
                }),
                None
            );
            terminal.draw(|frame| picker.draw(frame, &keys)).unwrap();
            let after = picker.divider.unwrap();
            assert_eq!((after.hit.x, after.hit.y), (moved.column, moved.row));
            assert_eq!(
                picker.mouse(MouseEvent {
                    kind: MouseEventKind::Up(MouseButton::Left),
                    ..moved
                }),
                None
            );
            assert_eq!(picker.dragging, None);
        }
    }

    #[test]
    fn read_only_reaches_every_graphical_view() {
        let mut c = config().console("web").unwrap();
        force_read_only(&mut c);
        assert!(c.read_only);
        let vnc = c.view(Some(ViewKind::Vnc)).unwrap();
        let Target::Vnc(e) = &vnc.target else {
            panic!()
        };
        assert!(e.read_only && e.view_only);
        assert_eq!(next_view(&c, &c.views[1]).kind, c.views[0].kind);
    }
}
