//! The picker (a list of the configured consoles) and the full-screen
//! graphical viewer.

use std::cell::{Cell, RefCell};
use std::io::{self, Write};
use std::time::{Duration, Instant};

use base64::Engine as _;

use anyhow::Result;
use console_core::config::{Config, Console, Target, View};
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
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap};

mod keys;
mod log;
mod serial;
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
#[derive(Clone, Copy)]
enum Exit {
    /// The user left (Ctrl+]).
    Back,
    /// The user asked for another view (F6).
    Next,
    Restart,
    Quit,
}

/// Show a graphical view full-screen until the user leaves.
pub fn show(
    console: &Console,
    view: &View,
    settings: &console_core::config::TuiSettings,
    fullscreen: bool,
) -> Result<i32> {
    if !view.target.graphical() && openstack_log(view).is_none() {
        return crate::run::external(console, view);
    }
    let keys = Keys::new(&settings.keys)?;
    let mut screen = Screen::enter();
    let mut view = view;
    loop {
        let more = console.views.len() > 1;
        let exit = if let Some(endpoint) = openstack_log(view) {
            log::show(&mut screen, &console.name, endpoint, more, &keys)?
        } else if matches!(view.target, Target::OciSerial(_)) {
            oci_serial(&mut screen, console, view, &keys)?
        } else if view.target.graphical() {
            viewer_loop(&mut screen, console, view, more, &keys, fullscreen)?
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
            let (exit, status) =
                serial::show(&mut screen.borrow_mut(), &console.name, command, more, keys)?;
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OpenView {
    Default,
    Graphical,
    Text,
    View(usize),
}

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
    filter_before: Option<String>,
    state: ListState,
    status: String,
    help: bool,
    help_scroll: u16,
    read_only: bool,
    icons: bool,
    divider: Option<Divider>,
    dragging: Option<SplitAxis>,
    list_width: Option<u16>,
    detail_height: Option<u16>,
    list_area: Rect,
    view_area: Rect,
    view_offset: usize,
    focused_view: Option<usize>,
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
            filter_before: None,
            state,
            status,
            help: false,
            help_scroll: 0,
            read_only,
            icons: crate::icons::enabled(),
            divider: None,
            dragging: None,
            list_width: None,
            detail_height: None,
            list_area: Rect::default(),
            view_area: Rect::default(),
            view_offset: 0,
            focused_view: None,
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
        self.focused_view = (self.focused_view.is_none()
            && self
                .selected()
                .is_some_and(|index| self.rows[index].console.is_ok()))
        .then_some(0);
    }

    fn open_focused(&self) -> OpenView {
        self.focused_view.map_or(OpenView::Default, OpenView::View)
    }

    /// A double click activates a row. All other mouse gestures stay in the picker.
    fn mouse(&mut self, event: MouseEvent) -> Option<OpenView> {
        let point = Position::new(event.column, event.row);
        if self.filter_before.is_some() {
            return None;
        }
        if self.help {
            if event.kind == MouseEventKind::Down(MouseButton::Left) {
                self.help = false;
            }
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
            let index = self.view_offset + usize::from(point.y - self.view_area.y);
            self.last_click = None;
            self.focused_view = Some(index);
            return Some(OpenView::View(index));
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
                let row = self.state.offset() + usize::from(point.y - self.list_area.y);
                let Some(index) = self.visible().get(row).copied() else {
                    self.last_click = None;
                    return None;
                };
                self.focused_view = None;
                self.state.select(Some(row));
                let now = Instant::now();
                if self.last_click.take().is_some_and(|(previous, time)| {
                    previous == index && now.duration_since(time) < Duration::from_millis(400)
                }) {
                    return Some(OpenView::Default);
                }
                self.last_click = Some((index, now));
                return None;
            }
            _ => return None,
        }
        self.last_click = None;
        None
    }

    fn draw(&mut self, f: &mut ratatui::Frame, keys: &Keys) {
        let area = f.area();
        let chrome = u16::from(area.height >= 3);
        let footer = u16::from(!self.status.is_empty() && area.height >= 4);
        let [header, body, status] = Layout::vertical([
            Constraint::Length(chrome),
            Constraint::Min(0),
            Constraint::Length(footer),
        ])
        .areas(area);
        let visible = self.visible();
        self.list_area = Rect::default();
        self.view_area = Rect::default();
        self.view_offset = 0;
        self.divider = None;
        f.render_widget(
            Line::from(vec![
                Span::raw(" Console").bold().cyan(),
                Span::raw(format!(" {}/{}", visible.len(), self.rows.len())).dim(),
                Span::raw(if self.read_only { "  read-only" } else { "" }).yellow(),
                Span::raw(if self.filter_before.is_none() && !self.filter.is_empty() {
                    format!("  Filter: {}", self.filter)
                } else {
                    String::new()
                })
                .dim(),
            ]),
            header,
        );

        let selected = self.selected();
        let side = body.width >= 76 || (body.height < 12 && body.width >= 34);
        let stacked = !side && body.height >= 12;
        let (list_area, details, separator) = if selected.is_none() {
            (body, None, Borders::NONE)
        } else if side {
            let width = self
                .list_width
                .unwrap_or(body.width.saturating_mul(3) / 5)
                .clamp(12, body.width - 12);
            let [list, detail] =
                Layout::horizontal([Constraint::Length(width), Constraint::Min(0)]).areas(body);
            self.divider = Some(Divider {
                axis: SplitAxis::Columns,
                area: body,
                hit: Rect { width: 1, ..detail },
            });
            (list, Some(detail), Borders::LEFT)
        } else if stacked {
            let preferred = selected
                .and_then(|i| self.rows[i].console.as_ref().ok())
                .map_or(4, |c| {
                    2 + c.views.len() as u16 + u16::from(c.description.is_some())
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
            (list, Some(detail), Borders::TOP)
        } else if self.focused_view.is_some() {
            (Rect::default(), Some(body), Borders::NONE)
        } else {
            (body, None, Borders::NONE)
        };
        if self.help {
            let rows = std::iter::once(("switch panes", "Tab, Shift+Tab".to_string()))
                .chain(keys.help())
                .map(|(name, bindings)| {
                    Line::from(vec![
                        Span::raw(format!("{:16}", name.replace('_', " "))).cyan(),
                        Span::raw(bindings),
                    ])
                })
                .collect::<Vec<_>>();
            self.help_scroll = self
                .help_scroll
                .min((rows.len() as u16).saturating_sub(body.height));
            f.render_widget(Paragraph::new(rows).scroll((self.help_scroll, 0)), body);
        } else {
            let items = visible
                .iter()
                .map(|&i| {
                    let row = &self.rows[i];
                    let mut spans = Vec::new();
                    if row.console.is_err() {
                        spans.push(Span::raw("! ").red());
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
                f.render_widget(Paragraph::new(empty).wrap(Wrap { trim: true }), list_area);
            } else if !list_area.is_empty() {
                self.list_area = list_area;
                let list = List::new(items)
                    .highlight_symbol(if self.focused_view.is_none() {
                        "▌ "
                    } else {
                        "  "
                    })
                    .highlight_style(Style::new().bg(Color::Rgb(31, 48, 65)).bold());
                f.render_stateful_widget(list, list_area, &mut self.state);
            }
            if let (Some(area), Some(i)) = (details, selected) {
                let row = &self.rows[i];
                let accent = match &row.console {
                    Ok(_) if self.focused_view.is_some() => Color::Cyan,
                    Ok(_) => Color::DarkGray,
                    Err(_) => Color::Red,
                };
                let divider = Block::new()
                    .borders(separator)
                    .border_style(Style::new().fg(accent));
                let inner = divider.inner(area);
                f.render_widget(divider, area);
                match &row.console {
                    Ok(c) => {
                        let available = inner.height.saturating_sub(c.views.len() as u16);
                        let heading = available.min(1 + u16::from(c.description.is_some()));
                        let [header, views, footer] = Layout::vertical([
                            Constraint::Length(heading),
                            Constraint::Length(c.views.len() as u16),
                            Constraint::Min(0),
                        ])
                        .areas(inner);
                        let mut title = vec![
                            Span::raw(row.name.as_str()).bold().fg(
                                if self.focused_view.is_some() {
                                    Color::Cyan
                                } else {
                                    Color::Reset
                                },
                            ),
                            Span::raw("   "),
                        ];
                        if self.icons {
                            title.push(
                                Span::raw(crate::icons::glyph(c.kind))
                                    .fg(crate::icons::palette(c.kind).0),
                            );
                            title.push(Span::raw(" "));
                        }
                        title.push(Span::raw(c.kind.as_str()).dim());
                        let heading = vec![
                            Line::from(title),
                            Line::from(c.description.as_deref().unwrap_or_default()).dim(),
                        ];
                        f.render_widget(Paragraph::new(heading), header);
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
                                let line = Line::from(vec![
                                    Span::raw(if i == 0 { "● " } else { "○ " }).cyan(),
                                    Span::raw(view.kind.as_str()),
                                    if i == 0 {
                                        Span::raw("   default").dim()
                                    } else {
                                        Span::raw("")
                                    },
                                ]);
                                if self.focused_view == Some(i) {
                                    line.style(Style::new().bg(Color::Rgb(31, 48, 65)).bold())
                                } else {
                                    line
                                }
                            })
                            .collect::<Vec<_>>();
                        f.render_widget(Paragraph::new(lines), views);
                        if c.read_only {
                            f.render_widget(
                                Paragraph::new(Line::from("Read-only").yellow()),
                                footer,
                            );
                        }
                    }
                    Err(error) => f.render_widget(
                        Paragraph::new(vec![
                            Line::from(row.name.as_str()).bold(),
                            Line::from(error.as_str()).red(),
                        ])
                        .wrap(Wrap { trim: true }),
                        inner,
                    ),
                }
            }
        }
        f.render_widget(Line::from(self.status.as_str()).yellow(), status);
        if self.filter_before.is_some() && !area.is_empty() {
            let width = area.width.min(50);
            let height = area.height.min(3);
            let dialog = Rect::new(
                area.x + (area.width - width) / 2,
                area.y + (area.height - height) / 2,
                width,
                height,
            );
            f.render_widget(Clear, dialog);
            let border = Block::bordered()
                .title(" Search ")
                .border_style(Style::new().fg(Color::Cyan));
            let input = if height == 3 {
                border.inner(dialog)
            } else {
                dialog
            };
            if height == 3 {
                f.render_widget(border, dialog);
            }
            let tail = self
                .filter
                .chars()
                .rev()
                .take(usize::from(input.width.saturating_sub(1)))
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<String>();
            f.render_widget(Line::from(format!("{tail}▏")), input);
        }
    }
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
                if picker.filter_before.is_some() {
                    match k.code {
                        KeyCode::Enter => {
                            picker.filter_before = None;
                        }
                        KeyCode::Esc => {
                            picker.filter = picker.filter_before.take().unwrap_or_default();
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
                } else if keys.is(Action::Filter, k) {
                    picker.focused_view = None;
                    picker.filter_before = Some(picker.filter.clone());
                    picker.status.clear();
                    continue;
                } else if keys.is(Action::Help, k) {
                    picker.focused_view = None;
                    picker.help_scroll = 0;
                    picker.help = true;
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
            _ => continue,
        };
        let Some(action) = action else { continue };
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
        let result = crate::run::session(&console, || {
            let mut view = console.views[index].clone();
            loop {
                let more = console.views.len() > 1;
                let exit = if let Some(endpoint) = openstack_log(&view) {
                    log::show(&mut screen, &console.name, endpoint, more, &keys)?
                } else if matches!(view.target, Target::OciSerial(_)) {
                    oci_serial(&mut screen, &console, &view, &keys)?
                } else if view.target.graphical() {
                    viewer_loop(&mut screen, &console, &view, more, &keys, fullscreen)?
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
                assert!(!rendered.contains("openstack"), "{rendered}");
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
        assert_eq!(picker.mouse(click), None);
        assert_eq!(picker.selected(), Some(1));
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
        assert_eq!(picker.selected(), Some(2));
    }

    #[test]
    fn detail_pane_focus_and_mouse_address_the_exact_view() {
        use ratatui::backend::TestBackend;
        let mut picker = Picker::new(&config(), false);
        picker.step(2);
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
        picker.toggle_focus();
        assert_eq!(picker.open_focused(), OpenView::Default);
        assert_eq!(
            picker.mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: picker.view_area.x,
                row: picker.view_area.y + 1,
                modifiers: KeyModifiers::NONE,
            }),
            Some(OpenView::View(1))
        );
    }

    #[test]
    fn short_picker_places_details_beside_the_list_and_compact_picker_can_switch_panes() {
        use ratatui::backend::TestBackend;
        let keys = Keys::new(&Default::default()).unwrap();
        let mut picker = Picker::new(&config(), false);
        picker.step(2);
        for (width, height, side) in [(50, 9, true), (50, 25, false)] {
            let mut terminal = ratatui::Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|frame| picker.draw(frame, &keys)).unwrap();
            assert!(!picker.list_area.is_empty() && !picker.view_area.is_empty());
            if side {
                assert!(picker.view_area.x >= picker.list_area.right());
            } else {
                assert!(picker.view_area.y >= picker.list_area.bottom());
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
            picker.step(2);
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
                    column: start.column - 5,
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
