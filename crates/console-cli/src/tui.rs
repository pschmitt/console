//! The picker (a list of the configured consoles) and the full-screen
//! graphical viewer.

use std::cell::{Cell, RefCell};
use std::io::{self, Write};
use std::time::{Duration, Instant};

use base64::Engine as _;

use anyhow::Result;
use console_core::config::{Config, Console, Target, View};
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
use ratatui::widgets::{Block, BorderType, Borders, List, ListItem, ListState, Paragraph, Wrap};

mod keys;
use keys::{Action, Keys};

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
enum Exit {
    /// The user left (Ctrl+]).
    Back,
    /// The user asked for another view (F6).
    Next,
    Quit,
}

/// Show a graphical view full-screen until the user leaves.
pub fn show(
    console: &Console,
    view: &View,
    settings: &console_core::config::TuiSettings,
    fullscreen: bool,
) -> Result<i32> {
    if !view.target.graphical() {
        return crate::run::external(console, view);
    }
    let keys = Keys::new(&settings.keys)?;
    let mut screen = Screen::enter();
    let more = console.views.len() > 1;
    let exit = viewer_loop(&mut screen, console, view, more, &keys, fullscreen)?;
    drop(screen);
    if let Exit::Next = exit {
        let i = console.views.iter().position(|v| v == view).unwrap_or(0);
        let next = &console.views[(i + 1) % console.views.len()];
        crate::run::unlock_view(next, crate::run::unlock_rbw)?;
        return show(console, next, settings, fullscreen);
    }
    Ok(0)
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
                if keys.is(Action::Quit, k) || (!viewer.framed() && is_interrupt(k)) {
                    break Exit::Quit;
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
    viewer.shutdown(!matches!(exit, Exit::Quit));
    Ok(exit)
}

/// Keep the picker on screen during OCI setup. OpenSSH still owns the
/// terminal once the serial connection is ready.
fn oci_serial(screen: &mut Screen, console: &Console, view: &View, keys: &Keys) -> Result<i32> {
    let Target::OciSerial(opts) = &view.target else {
        return screen.suspend(|| crate::run::external(console, view));
    };
    if console.read_only {
        return crate::run::external(console, view);
    }

    let started = Instant::now();
    let last_draw = Cell::new(None);
    let cancelled = Cell::new(false);
    let note = RefCell::new(String::new());
    let screen = RefCell::new(screen);
    let heading = format!("Opening the OCI serial console · {}", console.name);
    let result = console_core::oci::run_with_progress(
        opts,
        &|| {
            let mut cancel = false;
            if event::poll(Duration::ZERO)?
                && let Event::Key(key) = event::read()?
                && key.kind == KeyEventKind::Press
            {
                if keys.is(Action::Quit, key) {
                    return Err(console_core::terminal::Quit.into());
                }
                cancel = is_interrupt(key) || keys.is(Action::Detach, key);
            }
            if cancel {
                cancelled.set(true);
                note.replace("Cancelling the console connection".into());
            }
            let now = Instant::now();
            if cancel
                || last_draw
                    .get()
                    .is_none_or(|last| now - last >= Duration::from_millis(100))
            {
                last_draw.set(Some(now));
                screen.borrow_mut().terminal().draw(|frame| {
                    let mut lines = loading_screen(&heading, &note.borrow(), started.elapsed(), "");
                    lines.truncate(4);
                    if !cancel {
                        lines.push(Line::from("Ctrl+C cancels".dim()));
                    }
                    render_loading(frame, frame.area(), lines);
                })?;
            }
            if cancel {
                anyhow::bail!("OCI console setup cancelled");
            }
            Ok(())
        },
        &|status| {
            note.replace(status.to_owned());
        },
        &|| screen.borrow_mut().leave(),
    );
    let screen = screen.into_inner();
    if screen.0.is_none()
        && !result
            .as_ref()
            .is_err_and(|e| e.is::<console_core::terminal::Quit>())
    {
        *screen = Screen::enter();
    }
    if cancelled.get() { Ok(0) } else { result }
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

struct Picker {
    rows: Vec<Row>,
    filter: String,
    filtering: bool,
    state: ListState,
    status: String,
    help: bool,
    read_only: bool,
    icons: bool,
    search_area: Rect,
    list_area: Rect,
    last_click: Option<(usize, Instant)>,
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
            filtering: false,
            state,
            status,
            help: false,
            read_only,
            icons: crate::icons::enabled(),
            search_area: Rect::default(),
            list_area: Rect::default(),
            last_click: None,
        }
    }

    fn visible(&self) -> Vec<usize> {
        let needle = self.filter.to_lowercase();
        self.rows
            .iter()
            .enumerate()
            .filter(|(_, r)| {
                needle.is_empty()
                    || r.name.to_lowercase().contains(&needle)
                    || r.console
                        .as_ref()
                        .is_ok_and(|c| c.kind.as_str().contains(&needle))
                    || r.console.as_ref().is_ok_and(|c| {
                        c.description
                            .as_deref()
                            .is_some_and(|d| d.to_lowercase().contains(&needle))
                    })
            })
            .map(|(i, _)| i)
            .collect()
    }

    fn selected(&self) -> Option<usize> {
        let visible = self.visible();
        self.state.selected().and_then(|i| visible.get(i).copied())
    }

    fn step(&mut self, by: isize) {
        let n = self.visible().len();
        if n == 0 {
            self.state.select(None);
            return;
        }
        let cur = self.state.selected().unwrap_or(0) as isize;
        self.state
            .select(Some((cur + by).clamp(0, n as isize - 1) as usize));
    }

    /// A double click activates a row. All other mouse gestures stay in the picker.
    fn mouse(&mut self, event: MouseEvent) -> bool {
        let point = Position::new(event.column, event.row);
        if self.help {
            if event.kind == MouseEventKind::Down(MouseButton::Left) {
                self.help = false;
            }
            return false;
        }
        if self.search_area.contains(point) && event.kind == MouseEventKind::Down(MouseButton::Left)
        {
            self.last_click = None;
            self.filtering = true;
            self.status.clear();
            return false;
        }
        if !self.list_area.contains(point) {
            self.last_click = None;
            return false;
        }
        match event.kind {
            MouseEventKind::ScrollUp => self.step(-1),
            MouseEventKind::ScrollDown => self.step(1),
            MouseEventKind::Down(MouseButton::Left) => {
                let row = self.state.offset() + usize::from(point.y - self.list_area.y);
                let Some(index) = self.visible().get(row).copied() else {
                    self.last_click = None;
                    return false;
                };
                self.filtering = false;
                self.state.select(Some(row));
                let now = Instant::now();
                if self.last_click.take().is_some_and(|(previous, time)| {
                    previous == index && now.duration_since(time) < Duration::from_millis(400)
                }) {
                    return true;
                }
                self.last_click = Some((index, now));
                return false;
            }
            _ => return false,
        }
        self.last_click = None;
        false
    }

    fn draw(&mut self, f: &mut ratatui::Frame, keys: &Keys) {
        let area = f.area();
        let [header_area, body, status] = Layout::vertical([
            Constraint::Length(3),
            Constraint::Min(1),
            Constraint::Length(2),
        ])
        .areas(area);
        let visible = self.visible();
        self.list_area = Rect::default();
        let search = if self.filter.is_empty() && !self.filtering {
            "Search by name, provider, or description".into()
        } else {
            format!("{}▏", self.filter)
        };
        let header = Block::bordered()
            .border_type(BorderType::Rounded)
            .title(Line::from(vec![
                Span::raw(" Console ").bold().cyan(),
                Span::raw(format!(
                    " {} / {} consoles ",
                    visible.len(),
                    self.rows.len()
                ))
                .dim(),
                if self.read_only {
                    Span::raw(" Read-only ").yellow()
                } else {
                    Span::raw("")
                },
            ]));
        self.search_area = header.inner(header_area);
        f.render_widget(
            Paragraph::new(search)
                .block(header)
                .style(if self.filtering {
                    Style::new().fg(Color::White)
                } else {
                    Style::new().dim()
                }),
            header_area,
        );
        let (list_area, detail_area) = if body.width >= 76 {
            let [list, detail] =
                Layout::horizontal([Constraint::Fill(3), Constraint::Fill(2)]).areas(body);
            (list, Some(detail))
        } else if body.height >= 12 {
            let [list, detail] =
                Layout::vertical([Constraint::Fill(1), Constraint::Length(7)]).areas(body);
            (list, Some(detail))
        } else {
            (body, None)
        };
        if self.help {
            let rows = keys
                .help()
                .map(|(name, bindings)| {
                    Line::from(vec![
                        Span::raw(format!("{:16}", name.replace('_', " "))).cyan(),
                        Span::raw(bindings),
                    ])
                })
                .collect::<Vec<_>>();
            f.render_widget(
                Paragraph::new(rows).block(panel(" Key bindings ", Color::Cyan)),
                body,
            );
        } else {
            let items = visible
                .iter()
                .map(|&i| {
                    let row = &self.rows[i];
                    let mut spans = Vec::new();
                    let width = if self.icons { 12 } else { 10 };
                    match &row.console {
                        Ok(c) => {
                            if self.icons {
                                spans.push(
                                    Span::raw(crate::icons::glyph(c.kind))
                                        .fg(crate::icons::palette(c.kind).0),
                                );
                                spans.push(Span::raw(" "));
                            }
                            spans.push(Span::raw(format!("{:10}", c.kind.as_str())));
                        }
                        Err(_) => spans.push(Span::raw(format!("{:width$}", "invalid")).red()),
                    }
                    spans.push(Span::raw(row.name.as_str()).bold());
                    ListItem::new(Line::from(spans))
                })
                .collect::<Vec<_>>();
            if items.is_empty() {
                let empty = if self.rows.is_empty() {
                    self.status.as_str()
                } else {
                    "No consoles match this search."
                };
                f.render_widget(
                    Paragraph::new(empty)
                        .wrap(Wrap { trim: true })
                        .block(panel(" Consoles ", Color::DarkGray)),
                    list_area,
                );
            } else {
                let border = panel(" Consoles ", Color::Cyan);
                self.list_area = border.inner(list_area);
                let list = List::new(items)
                    .block(border)
                    .highlight_symbol("▌ ")
                    .highlight_style(Style::new().bg(Color::Rgb(31, 48, 65)));
                f.render_stateful_widget(list, list_area, &mut self.state);
            }
            if let (Some(area), Some(i)) = (detail_area, self.selected()) {
                let row = &self.rows[i];
                let (lines, accent) = match &row.console {
                    Ok(c) => {
                        let mut lines = vec![Line::from(row.name.as_str()).bold()];
                        if let Some(description) = &c.description {
                            lines.push(Line::from(description.as_str()).dim());
                        }
                        lines.push(Line::from(""));
                        for (i, view) in c.views.iter().enumerate() {
                            lines.push(Line::from(vec![
                                Span::raw(if i == 0 { "● " } else { "○ " }).cyan(),
                                Span::raw(view.kind.as_str()),
                                if i == 0 {
                                    Span::raw("   default").dim()
                                } else {
                                    Span::raw("")
                                },
                            ]));
                        }
                        if c.read_only {
                            lines.push(Line::from("Read-only").yellow());
                        }
                        (lines, Color::DarkGray)
                    }
                    Err(error) => (
                        vec![
                            Line::from(row.name.as_str()).bold(),
                            Line::from(error.as_str()).red(),
                        ],
                        Color::Red,
                    ),
                };
                f.render_widget(
                    Paragraph::new(lines)
                        .wrap(Wrap { trim: true })
                        .block(panel(" Selected console ", accent)),
                    area,
                );
            }
        }
        let shortcuts = [
            (Action::Open, "open"),
            (Action::Graphical, "graphical"),
            (Action::Text, "text"),
            (Action::Filter, "filter"),
            (Action::Help, "keys"),
            (Action::Quit, "exit"),
        ];
        let hints = if self.filtering {
            Line::from("Enter apply  ·  Esc clear").dim()
        } else {
            Line::from(
                shortcuts
                    .into_iter()
                    .filter_map(|(action, label)| {
                        let key = keys.hint(action);
                        (!key.is_empty()).then(|| {
                            [
                                Span::raw(key).cyan().bold(),
                                Span::raw(format!(" {label}   ")).dim(),
                            ]
                        })
                    })
                    .flatten()
                    .collect::<Vec<_>>(),
            )
        };
        f.render_widget(
            Paragraph::new(vec![hints, Line::from(self.status.as_str()).yellow()]),
            status,
        );
    }
}

fn panel(title: &str, accent: Color) -> Block<'_> {
    Block::new()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(accent))
        .title(title)
}

fn is_interrupt(key: KeyEvent) -> bool {
    key.code == KeyCode::Char('c') && key.modifiers == KeyModifiers::CONTROL
}

/// The picker: choose a console and open it; back to the list afterwards.
pub fn pick(config: Config, read_only: bool, fullscreen: bool) -> Result<i32> {
    let keys = Keys::new(&config.tui.keys)?;
    let mut picker = Picker::new(&config, read_only);
    let mut screen = Screen::enter();
    'picker: loop {
        screen.terminal().draw(|f| picker.draw(f, &keys))?;
        let want = match event::read()? {
            Event::Mouse(mouse) if picker.mouse(mouse) => None,
            Event::Key(k) if k.kind == KeyEventKind::Press => {
                picker.last_click = None;
                if keys.is(Action::Quit, k) || is_interrupt(k) {
                    break;
                }
                if picker.help {
                    picker.help = false;
                    continue;
                }
                if picker.filtering {
                    match k.code {
                        KeyCode::Enter => picker.filtering = false,
                        KeyCode::Esc => {
                            picker.filtering = false;
                            picker.filter.clear();
                        }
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
                        _ => {}
                    }
                    picker
                        .state
                        .select((!picker.visible().is_empty()).then_some(0));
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
                } else if keys.is(Action::Filter, k) {
                    picker.filtering = true;
                    picker.status.clear();
                    continue;
                } else if keys.is(Action::Help, k) {
                    picker.help = true;
                    continue;
                } else if keys.is(Action::Open, k) {
                    None
                } else if keys.is(Action::Graphical, k) {
                    Some(true)
                } else if keys.is(Action::Text, k) {
                    Some(false)
                } else {
                    continue;
                }
            }
            _ => continue,
        };
        let Some(i) = picker.selected() else { continue };
        let mut console = match &picker.rows[i].console {
            Ok(c) => c.clone(),
            Err(e) => {
                picker.status = format!("{}: {e}", picker.rows[i].name);
                continue;
            }
        };
        if picker.read_only {
            force_read_only(&mut console);
        }
        let index = match want {
            None => Some(0),
            Some(graphical) => console
                .views
                .iter()
                .position(|v| v.target.graphical() == graphical),
        };
        let Some(index) = index else {
            picker.status = format!(
                "{} has no {} view",
                console.name,
                if want == Some(true) {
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
        let result = crate::run::session(&console, || {
            let mut view = console.views[index].clone();
            loop {
                if !view.target.graphical() {
                    break oci_serial(&mut screen, &console, &view, &keys);
                }
                match viewer_loop(
                    &mut screen,
                    &console,
                    &view,
                    console.views.len() > 1,
                    &keys,
                    fullscreen,
                )? {
                    Exit::Back => break Ok(0),
                    Exit::Quit => {
                        quit = true;
                        break Ok(0);
                    }
                    Exit::Next => {
                        view = next_view(&console, &view);
                        unlock(&mut screen, &view)?;
                    }
                }
            }
        });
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
    use console_core::config::ViewKind;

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
    fn the_picker_filters_by_name_and_description() {
        let mut p = Picker::new(&config(), false);
        assert_eq!(p.visible().len(), 3);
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
        picker.step(1);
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
                assert!(rendered.contains("the lab desktop"), "{rendered}");
            }
        }
    }

    #[test]
    fn picker_mouse_uses_the_visible_row_offset() {
        let mut picker = Picker::new(&config(), false);
        picker.list_area = Rect::new(4, 4, 20, 1);
        *picker.state.offset_mut() = 1;
        let click = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 4,
            row: 4,
            modifiers: KeyModifiers::NONE,
        };
        assert!(!picker.mouse(click));
        assert_eq!(picker.selected(), Some(1));
        assert!(picker.mouse(click));
        let scroll = MouseEvent {
            kind: MouseEventKind::ScrollDown,
            ..click
        };
        assert!(!picker.mouse(scroll));
        assert_eq!(picker.selected(), Some(2));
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
