//! The picker (a list of the configured consoles) and the full-screen
//! graphical viewer.

use std::io;
use std::time::Duration;

use anyhow::Result;
use console_core::config::{Config, Console, Target, View};
use console_core::viewer::{PaneOptions, Viewer};
use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers,
};
use ratatui::crossterm::execute;
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph};

/// `Ctrl+]` (also reported as `Ctrl+5`) gives the keyboard back.
fn is_detach(k: &KeyEvent) -> bool {
    k.modifiers.contains(KeyModifiers::CONTROL) && matches!(k.code, KeyCode::Char(']' | '5'))
}

fn ctrl(k: &KeyEvent, c: char) -> bool {
    k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char(c)
}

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
}

/// Show a graphical view full-screen until the user leaves.
pub fn show(console: &Console, view: &View) -> Result<i32> {
    if !view.target.graphical() {
        return crate::run::external(console, view);
    }
    let mut screen = Screen::enter();
    let more = console.views.len() > 1;
    let exit = viewer_loop(&mut screen, console, view, more, true)?;
    drop(screen);
    if let Exit::Next = exit {
        let i = console.views.iter().position(|v| v == view).unwrap_or(0);
        let next = &console.views[(i + 1) % console.views.len()];
        return show(console, next);
    }
    Ok(0)
}

fn viewer_loop(
    screen: &mut Screen,
    console: &Console,
    view: &View,
    more_views: bool,
    standalone: bool,
) -> Result<Exit> {
    let (Target::Vnc(endpoint) | Target::Rdp(endpoint)) = &view.target else {
        anyhow::bail!("not a graphical view");
    };
    let mut viewer = Viewer::new(endpoint.clone());
    let title = match &console.description {
        Some(d) => format!(" {} · {} ", console.name, d),
        None => format!(" {} ", console.name),
    };
    let detach = if standalone {
        "Ctrl+] quit"
    } else {
        "Ctrl+] list"
    };
    let exit = loop {
        viewer.start();
        viewer.pump();
        screen.terminal().draw(|f| {
            let opts = PaneOptions {
                title: &title,
                captured: !viewer.view_only(),
                border: Style::new().dim(),
                obscured: false,
                fullscreen: true,
                detach_key: detach,
                more_views,
            };
            viewer.draw(f, f.area(), &opts);
        })?;
        viewer.draw_image();
        if !event::poll(Duration::from_millis(viewer.poll_ms()))? {
            continue;
        }
        match event::read()? {
            Event::Key(k) if matches!(k.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
                if is_detach(&k) {
                    break Exit::Back;
                } else if ctrl(&k, 't') {
                    viewer.toggle_view_only();
                } else if ctrl(&k, 'r') || k.code == KeyCode::F(5) {
                    viewer.restart();
                } else if k.code == KeyCode::F(6) && more_views {
                    break Exit::Next;
                } else if viewer.view_only() && matches!(k.code, KeyCode::Char('q') | KeyCode::Esc)
                {
                    // Nothing goes to the desktop: q and Esc are free.
                    break Exit::Back;
                } else {
                    viewer.send_key(k.code, k.modifiers);
                }
            }
            Event::Mouse(m) => {
                viewer.mouse(m);
            }
            Event::Resize(..) => viewer.resized(),
            Event::FocusLost => viewer.release(),
            _ => {}
        }
    };
    viewer.release();
    viewer.shutdown(true);
    Ok(exit)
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
    read_only: bool,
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
            read_only,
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

    fn draw(&mut self, f: &mut ratatui::Frame) {
        let [list_area, status_area] =
            Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(f.area());
        let visible = self.visible();
        let width = visible
            .iter()
            .map(|&i| self.rows[i].name.len())
            .max()
            .unwrap_or(0);
        let items: Vec<ListItem> = visible
            .iter()
            .map(|&i| {
                let r = &self.rows[i];
                let mut spans = vec![Span::raw(format!("{:width$}  ", r.name)).bold()];
                match &r.console {
                    Ok(c) => {
                        let views = c
                            .views
                            .iter()
                            .map(|v| v.kind.as_str())
                            .collect::<Vec<_>>()
                            .join(",");
                        spans.push(Span::raw(format!("{:9} ", c.kind.as_str())).cyan());
                        spans.push(Span::raw(format!("{views:16} ")).dim());
                        if let Some(d) = &c.description {
                            spans.push(Span::raw(d.clone()));
                        }
                    }
                    Err(e) => spans.push(Span::raw(format!("invalid: {e}")).red()),
                }
                ListItem::new(Line::from(spans))
            })
            .collect();
        let title = if self.filter.is_empty() && !self.filtering {
            " consoles ".to_string()
        } else {
            format!(" consoles · /{} ", self.filter)
        };
        let list = List::new(items)
            .block(Block::new().borders(Borders::TOP).title(title))
            .highlight_style(Style::new().reversed());
        f.render_stateful_widget(list, list_area, &mut self.state);
        let help = if self.filtering {
            "type to filter · Enter done · Esc clear".to_string()
        } else if self.status.is_empty() {
            format!(
                "Enter open · v graphical · s serial · / filter · q quit{}",
                if self.read_only { " · read-only" } else { "" }
            )
        } else {
            self.status.clone()
        };
        f.render_widget(Paragraph::new(help).dim(), status_area);
    }
}

/// The picker: choose a console and open it; back to the list afterwards.
pub fn pick(config: Config, read_only: bool) -> Result<i32> {
    let mut picker = Picker::new(&config, read_only);
    let mut screen = Screen::enter();
    loop {
        screen.terminal().draw(|f| picker.draw(f))?;
        let Event::Key(k) = event::read()? else {
            continue;
        };
        if k.kind != KeyEventKind::Press {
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
                KeyCode::Char(c) if !k.modifiers.contains(KeyModifiers::CONTROL) => {
                    picker.filter.push(c);
                }
                _ => {}
            }
            picker
                .state
                .select((!picker.visible().is_empty()).then_some(0));
            continue;
        }
        let want = match k.code {
            KeyCode::Char('q') | KeyCode::Esc => break,
            KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => break,
            KeyCode::Down | KeyCode::Char('j') => {
                picker.step(1);
                continue;
            }
            KeyCode::Up | KeyCode::Char('k') => {
                picker.step(-1);
                continue;
            }
            KeyCode::Home | KeyCode::Char('g') => {
                picker.state.select(Some(0));
                continue;
            }
            KeyCode::End | KeyCode::Char('G') => {
                picker.step(isize::MAX / 2);
                continue;
            }
            KeyCode::Char('/') => {
                picker.filtering = true;
                picker.status.clear();
                continue;
            }
            KeyCode::Enter => None,
            KeyCode::Char('v') => Some(true),
            KeyCode::Char('s') => Some(false),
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
        let view = match want {
            None => Some(console.views[0].clone()),
            Some(graphical) => console
                .views
                .iter()
                .find(|v| v.target.graphical() == graphical)
                .cloned(),
        };
        let Some(view) = view else {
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
        let result = crate::run::session(&console, || {
            let mut view = view.clone();
            loop {
                if !view.target.graphical() {
                    break screen.suspend(|| crate::run::external(&console, &view));
                }
                match viewer_loop(&mut screen, &console, &view, console.views.len() > 1, false)? {
                    Exit::Back => break Ok(0),
                    Exit::Next => view = next_view(&console, &view),
                }
            }
        });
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
