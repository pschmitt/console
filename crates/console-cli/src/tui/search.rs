//! The global search view: the hosts of every cloud login that the picker
//! does not list.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use console_core::config::{Config, Console};
use console_core::discovery::Info;
use console_core::search::{self, Found, Progress, Results};
use ratatui::crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind,
};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, List, ListItem, ListState, Paragraph};

use super::keys::{Action, Keys};
use super::{
    PICKER_BASE, PICKER_BORDER, PICKER_FOCUS, PICKER_GOLD, PICKER_MINT, PICKER_MUTED, PICKER_PANEL,
    PICKER_SELECTION, PICKER_TEXT, Screen, connection_label, is_interrupt, key_chip, rule_line,
    server_lines, status_of,
};

/// How long a host stays selected before more is asked about it.
const SETTLE: Duration = Duration::from_millis(600);

/// How the view was left.
pub enum Outcome {
    Back,
    /// Open this view of the console.
    Open(Box<Console>, usize),
    Quit,
}

/// A thread that is stopped, and waited for, when dropped.
struct Task<T> {
    answers: Receiver<T>,
    cancel: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl<T: Send + 'static> Task<T> {
    fn start(run: impl FnOnce(&AtomicBool, &mpsc::Sender<T>) + Send + 'static) -> Self {
        let (send, answers) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        Self {
            answers,
            cancel,
            thread: Some(thread::spawn(move || run(&flag, &send))),
        }
    }
}

impl<T> Drop for Task<T> {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct View<'a> {
    config: &'a Config,
    listed: &'a Config,
    known: &'a BTreeSet<String>,
    results: Results,
    /// Indices into the results: not listed, matching the filter, by name.
    shown: Vec<usize>,
    filter: String,
    state: ListState,
    /// The selected connection of the selected host.
    view: usize,
    /// What was asked about single hosts, by ID.
    details: BTreeMap<String, Result<Info, String>>,
    done: usize,
    total: usize,
    problems: Vec<String>,
    status: String,
}

impl View<'_> {
    fn selected(&self) -> Option<&Found> {
        let index = *self.shown.get(self.state.selected()?)?;
        self.results.found.get(index)
    }

    /// Recompute what is shown, keeping the selected host.
    fn update(&mut self) {
        let selected = self.selected().map(|f| f.host.id.clone());
        let needle = self.filter.to_lowercase();
        let mut shown: Vec<usize> = (0..self.results.found.len())
            .filter(|&i| {
                let found = &self.results.found[i];
                !found.is_listed(self.listed, self.known)
                    && (needle.is_empty()
                        || [&found.host.name, &found.host.id, &found.account]
                            .into_iter()
                            .chain(found.host.details.iter().map(|(_, value)| value))
                            .any(|text| text.to_lowercase().contains(&needle)))
            })
            .collect();
        shown.sort_by(|&a, &b| {
            let key = |i: usize| {
                let host = &self.results.found[i].host;
                (host.name.to_lowercase(), &host.id)
            };
            key(a).cmp(&key(b))
        });
        self.shown = shown;
        let kept = selected.as_ref().and_then(|id| {
            self.shown
                .iter()
                .position(|&i| &self.results.found[i].host.id == id)
        });
        if kept.is_none() {
            self.view = 0;
        }
        self.state
            .select(kept.or_else(|| (!self.shown.is_empty()).then_some(0)));
    }

    fn step(&mut self, by: isize) {
        let Some(last) = self.shown.len().checked_sub(1) else {
            return;
        };
        let current = self.state.selected().unwrap_or(0);
        self.state
            .select(Some(current.saturating_add_signed(by).min(last)));
        self.view = 0;
    }

    fn record(&mut self, progress: Progress, seen: &mut BTreeSet<String>) {
        self.done = progress.done;
        self.total = progress.total;
        self.problems.extend(progress.problem);
        seen.extend(progress.found.iter().map(|f| f.host.id.clone()));
        if !progress.projects.is_empty() {
            self.results.add_projects(progress.projects);
        }
        if !progress.found.is_empty() {
            self.results.add(progress.found);
            self.update();
        }
    }

    fn save(&mut self) {
        if let Some(path) = Results::path()
            && let Err(error) = self.results.store(&path)
        {
            self.status = format!("{error:#}");
        }
    }

    fn draw(&mut self, f: &mut ratatui::Frame, keys: &Keys, searching: bool) {
        let body = f.area();
        f.render_widget(
            Block::new().style(Style::new().fg(PICKER_TEXT).bg(PICKER_BASE)),
            body,
        );
        let [main, status, input, hints] = Layout::vertical([
            Constraint::Min(0),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(body);
        let [list, detail] = if main.width >= 70 {
            Layout::horizontal([Constraint::Percentage(45), Constraint::Min(0)]).areas(main)
        } else {
            Layout::vertical([Constraint::Percentage(55), Constraint::Min(0)]).areas(main)
        };
        let frame = Block::bordered()
            .border_type(BorderType::Rounded)
            .style(Style::new().bg(PICKER_PANEL))
            .border_style(Style::new().fg(PICKER_FOCUS))
            .title(Line::from(vec![
                Span::raw(" Global search ").bold(),
                Span::raw(format!("{} not listed ", self.shown.len())).fg(PICKER_MINT),
            ]));
        let inner = frame.inner(list);
        f.render_widget(frame, list);
        if self.shown.is_empty() {
            let empty = if searching {
                "Nothing yet."
            } else {
                "No hosts beyond the listed ones match."
            };
            f.render_widget(Line::from(empty).fg(PICKER_MUTED), inner);
        } else {
            let items = self.shown.iter().map(|&i| {
                let found = &self.results.found[i];
                let from = found
                    .host
                    .details
                    .iter()
                    .find(|(label, _)| label == "Project")
                    .map_or(found.account.as_str(), |(_, project)| project);
                let mut spans = Vec::new();
                if let Some(kind) = found.kind()
                    && crate::icons::enabled()
                {
                    spans.push(
                        Span::raw(crate::icons::glyph(kind)).fg(crate::icons::palette(kind).0),
                    );
                    spans.push(Span::raw(" "));
                }
                spans.push(Span::raw(found.host.name.as_str()).bold());
                spans.push(Span::raw(format!("  {from}")).fg(PICKER_MUTED));
                if let Some((dot, colour, _)) = status_of(&found.host.details) {
                    spans.push(Span::raw(format!("  {dot}")).fg(colour));
                }
                ListItem::new(Line::from(spans))
            });
            let items = List::new(items)
                .highlight_symbol("▌ ")
                .highlight_style(Style::new().bg(PICKER_SELECTION).bold());
            f.render_stateful_widget(items, inner, &mut self.state);
        }
        let frame = Block::bordered()
            .border_type(BorderType::Rounded)
            .style(Style::new().bg(PICKER_PANEL))
            .border_style(Style::new().fg(PICKER_BORDER))
            .title(Span::raw(" Details ").bold());
        let inner = frame.inner(detail);
        let inner = Rect {
            x: inner.x + u16::from(inner.width > 20),
            width: inner.width - 2 * u16::from(inner.width > 20),
            ..inner
        };
        f.render_widget(frame, detail);
        if let Some(found) = self.selected() {
            let basic = Info {
                source: format!("{} {}", found.provider, found.account),
                outdated: false,
                details: found.host.details.clone(),
            };
            let (info, note) = match self.details.get(&found.host.id) {
                Some(Ok(info)) => (info, None),
                Some(Err(error)) => (&basic, Some(error.as_str())),
                None => (&basic, Some("Loading details…")),
            };
            let mut lines = vec![Line::from(
                Span::raw(found.host.name.as_str()).fg(PICKER_MINT).bold(),
            )];
            lines.push(Line::from(
                Span::raw(format!("{} · {}", found.provider, found.account)).fg(PICKER_MUTED),
            ));
            lines.push(rule_line("Connections", inner.width, Vec::new()));
            match found.console(self.config) {
                Ok(console) => lines.extend(console.views.iter().enumerate().map(|(i, v)| {
                    let line = Line::from(vec![
                        if i == self.view {
                            Span::raw(" ▶ ").fg(PICKER_FOCUS)
                        } else {
                            Span::raw(" • ").fg(PICKER_MINT)
                        },
                        Span::raw(connection_label(console.kind, v.kind)),
                    ]);
                    if i == self.view {
                        line.style(Style::new().bg(PICKER_SELECTION).bold())
                    } else {
                        line
                    }
                })),
                Err(error) => lines.push(Line::from(format!("{error:#}")).red()),
            }
            lines.extend(server_lines(info, inner.width));
            if let Some(note) = note {
                lines.push(Line::from(note).fg(PICKER_GOLD));
            }
            f.render_widget(Paragraph::new(lines), inner);
        }
        let mut state = if searching {
            format!("Searching… {}/{}", self.done, self.total.max(1))
        } else {
            "Search complete".to_string()
        };
        if let Some(last) = self.problems.last() {
            state.push_str(&format!(" · {} failed, last: {last}", self.problems.len()));
        }
        if !self.status.is_empty() {
            state.clone_from(&self.status);
        }
        f.render_widget(Line::from(state).fg(PICKER_GOLD), status);
        f.render_widget(
            Line::from(vec![
                Span::raw("search ❯ ").fg(PICKER_MINT).bold(),
                Span::raw(self.filter.as_str()),
                Span::raw("▏"),
            ]),
            input,
        );
        let mut footer = vec![Span::raw(" ")];
        for (key, label) in [
            (keys.hint(Action::Open), "open"),
            ("Tab", "connection"),
            (keys.hint(Action::Refresh), "search again"),
            ("esc", "back"),
            (keys.hint(Action::Quit), "exit"),
        ] {
            if !key.is_empty() {
                footer.extend(key_chip(key, label).spans);
                footer.push(Span::raw("  "));
            }
        }
        f.render_widget(Line::from(footer), hints);
    }

    /// Act on KEY; `Some` leaves the view.
    fn key(&mut self, key: KeyEvent, keys: &Keys) -> Option<Outcome> {
        if keys.is(Action::Quit, key) || is_interrupt(key) {
            return Some(Outcome::Quit);
        }
        match key.code {
            KeyCode::Esc => return Some(Outcome::Back),
            KeyCode::Up => self.step(-1),
            KeyCode::Down => self.step(1),
            KeyCode::PageUp => self.step(-10),
            KeyCode::PageDown => self.step(10),
            KeyCode::Tab | KeyCode::BackTab => {
                let count = self
                    .selected()
                    .and_then(|f| f.console(self.config).ok())
                    .map_or(1, |c| c.views.len().max(1));
                let by = if key.code == KeyCode::Tab {
                    1
                } else {
                    count - 1
                };
                self.view = (self.view + by) % count;
            }
            KeyCode::Backspace => {
                self.filter.pop();
                self.update();
            }
            _ if keys.is(Action::Open, key) => match self.selected()?.console(self.config) {
                Ok(console) => {
                    return Some(Outcome::Open(Box::new(console), self.view));
                }
                Err(error) => self.status = format!("{error:#}"),
            },
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.filter.push(c);
                self.update();
            }
            _ => {}
        }
        None
    }
}

fn start_search(config: &Config) -> Task<Progress> {
    let config = config.clone();
    Task::start(move |cancel, send| {
        search::run(&config, cancel, &|progress| {
            let _ = send.send(progress);
        });
    })
}

/// Show the view until the user leaves it. CONFIG is the configuration as
/// written, LISTED what the picker shows, and KNOWN the IDs of its discovered
/// hosts. Leaving stops the search.
pub(super) fn show(
    screen: &mut Screen,
    keys: &Keys,
    config: &Config,
    listed: &Config,
    known: &BTreeSet<String>,
) -> Result<Outcome> {
    let mut view = View {
        config,
        listed,
        known,
        results: Results::path().map_or_else(Results::default, |p| Results::load(&p)),
        shown: Vec::new(),
        filter: String::new(),
        state: ListState::default(),
        view: 0,
        details: BTreeMap::new(),
        done: 0,
        total: 0,
        problems: Vec::new(),
        status: String::new(),
    };
    view.update();
    let mut searching = view.results.is_stale().then(|| start_search(config));
    let mut seen = BTreeSet::new();
    // The host being asked about, and since when the selection is as it is.
    let mut asking: Option<(String, Task<Result<Info, String>>)> = None;
    let mut resting: (Option<String>, Instant) = (None, Instant::now());
    loop {
        while let Some(task) = &searching {
            match task.answers.try_recv() {
                Ok(progress) => view.record(progress, &mut seen),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    view.results.complete(&seen, !view.problems.is_empty());
                    view.update();
                    view.save();
                    searching = None;
                }
            }
        }
        if let Some((id, task)) = &asking {
            match task.answers.try_recv() {
                Ok(answer) => {
                    view.details.insert(id.clone(), answer);
                    asking = None;
                }
                Err(TryRecvError::Disconnected) => asking = None,
                Err(TryRecvError::Empty) => {}
            }
        }
        let selected = view.selected().map(|f| f.host.id.clone());
        if selected != resting.0 {
            resting = (selected.clone(), Instant::now());
            // Whoever moved on does not wait for the last host.
            if asking
                .as_ref()
                .is_some_and(|(id, _)| Some(id) != selected.as_ref())
            {
                asking = None;
            }
        } else if asking.is_none()
            && resting.1.elapsed() >= SETTLE
            && let Some(found) = view.selected()
            && !view.details.contains_key(&found.host.id)
        {
            let (found, config) = (found.clone(), config.clone());
            let id = found.host.id.clone();
            let task = Task::start(move |cancel, send| {
                let answer = search::details(&config, &found, cancel)
                    .map(|host| Info {
                        source: format!("{} {}", found.provider, found.account),
                        outdated: false,
                        details: host.details,
                    })
                    .map_err(|e| format!("{e:#}"));
                let _ = send.send(answer);
            });
            asking = Some((id, task));
        }
        screen
            .terminal()
            .draw(|f| view.draw(f, keys, searching.is_some()))?;
        if !event::poll(Duration::from_millis(200))? {
            continue;
        }
        let outcome = match event::read()? {
            Event::Key(key) if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
                view.status.clear();
                if keys.is(Action::Refresh, key) {
                    if searching.is_none() {
                        seen.clear();
                        view.problems.clear();
                        view.details.clear();
                        (view.done, view.total) = (0, 0);
                        searching = Some(start_search(config));
                    }
                    None
                } else {
                    view.key(key, keys)
                }
            }
            Event::Mouse(mouse) => {
                match mouse.kind {
                    MouseEventKind::ScrollUp => view.step(-1),
                    MouseEventKind::ScrollDown => view.step(1),
                    _ => {}
                }
                None
            }
            _ => None,
        };
        if let Some(outcome) = outcome {
            // What an unfinished search found is worth keeping.
            view.save();
            return Ok(outcome);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use console_core::discovery::Host;
    use ratatui::backend::TestBackend;

    fn found(name: &str, id: &str) -> Found {
        Found {
            provider: "openstack".into(),
            account: "lab".into(),
            file: "/nonexistent/clouds.yaml".into(),
            host: Host {
                name: name.into(),
                id: id.into(),
                details: vec![("Project".into(), "infra".into())],
                ..Host::default()
            },
        }
    }

    #[test]
    fn only_unlisted_hosts_are_shown_filtered_and_opened() {
        let config = Config::default();
        let listed = Config::default();
        let known = BTreeSet::from(["id-known".to_string()]);
        let mut view = View {
            config: &config,
            listed: &listed,
            known: &known,
            results: Results::default(),
            shown: Vec::new(),
            filter: String::new(),
            state: ListState::default(),
            view: 0,
            details: BTreeMap::new(),
            done: 0,
            total: 0,
            problems: Vec::new(),
            status: String::new(),
        };
        let progress = Progress {
            done: 1,
            total: 2,
            found: vec![
                found("web", "id-web"),
                found("listed", "id-known"),
                found("db", "id-db"),
            ],
            problem: None,
            projects: Vec::new(),
        };
        view.record(progress, &mut BTreeSet::new());
        assert_eq!(view.shown.len(), 2);
        assert_eq!(view.selected().unwrap().host.name, "db");
        let keys = Keys::new(&Default::default()).unwrap();
        let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 25)).unwrap();
        terminal.draw(|f| view.draw(f, &keys, true)).unwrap();
        let rendered: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        for text in ["Global search", "2 not listed", "Searching… 1/2", "infra"] {
            assert!(rendered.contains(text), "{text}: {rendered}");
        }
        for c in "we".chars() {
            let key = KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
            assert!(view.key(key, &keys).is_none());
        }
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let Some(Outcome::Open(console, 0)) = view.key(enter, &keys) else {
            panic!("Enter opens the selected host");
        };
        assert_eq!(console.name, "web");
    }
}
