//! Read-only OpenStack log view that stays in the picker terminal.

use std::time::Duration;

use anyhow::Result;
use console_core::endpoint::OpenStackConsole;
use console_core::serial::LogTail;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers, MouseEventKind};
use ratatui::layout::{Constraint, Layout};
use ratatui::style::Stylize;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use super::{Action, Exit, Keys, Screen, view_exit};

pub(super) fn show(
    screen: &mut Screen,
    name: &str,
    console: &OpenStackConsole,
    more: bool,
    keys: &Keys,
) -> Result<Exit> {
    let mut tail = LogTail::start(console)?;
    let mut lines = Vec::new();
    let mut status = Some("Loading console log".to_string());
    let mut from_bottom = 0usize;
    let mut page = 1usize;
    let mut dirty = true;
    loop {
        if let Some(update) = tail.poll() {
            match update {
                Ok(snapshot) => {
                    let next = snapshot
                        .is_empty()
                        .then(|| "No console output yet".to_string());
                    dirty |= lines != snapshot || status != next;
                    status = next;
                    lines = snapshot;
                }
                Err(error) => {
                    dirty |= status.as_ref() != Some(&error);
                    status = Some(error);
                }
            }
        }
        let limit = lines.len().saturating_sub(page);
        from_bottom = from_bottom.min(limit);
        if std::mem::take(&mut dirty) {
            screen.terminal().draw(|frame| {
                let [header, body, footer] = Layout::vertical([
                    Constraint::Length(1),
                    Constraint::Min(0),
                    Constraint::Length(1),
                ])
                .areas(frame.area());
                frame.render_widget(
                    Line::from(format!(" {name} · OpenStack log")).bold().cyan(),
                    header,
                );
                page = usize::from(body.height).max(1);
                let from = lines.len().saturating_sub(page + from_bottom);
                let text = lines
                    .iter()
                    .skip(from)
                    .take(page)
                    .map(|line| Line::raw(line.as_str()))
                    .collect::<Vec<_>>();
                frame.render_widget(Paragraph::new(text), body);
                let hint = match &status {
                    Some(status) => Line::raw(status).yellow(),
                    None => {
                        let mut spans = vec![
                            Span::raw(format!(" {} back", keys.hint(Action::Detach))),
                            Span::raw(format!("   {} refresh", keys.hint(Action::Restart))),
                        ];
                        if more {
                            spans.push(Span::raw(format!(
                                "   {} next view",
                                keys.hint(Action::Next)
                            )));
                        }
                        spans.push(Span::raw(format!("   {} quit", keys.hint(Action::Quit))));
                        Line::from(spans).dim()
                    }
                };
                frame.render_widget(hint, footer);
            })?;
        }
        if !event::poll(Duration::from_millis(100))? {
            continue;
        }
        match event::read()? {
            Event::Resize(_, _) => dirty = true,
            Event::Key(key) if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
                dirty = true;
                if let Some(exit) = view_exit(keys, key, more) {
                    return Ok(exit);
                }
                if keys.is(Action::Restart, key) {
                    tail = LogTail::start(console)?;
                    status = Some("Refreshing console log".to_string());
                    continue;
                }
                if key.modifiers != KeyModifiers::NONE {
                    continue;
                }
                match key.code {
                    KeyCode::Esc => return Ok(Exit::Back),
                    KeyCode::Up => from_bottom = from_bottom.saturating_add(1).min(limit),
                    KeyCode::Down => from_bottom = from_bottom.saturating_sub(1),
                    KeyCode::PageUp => from_bottom = from_bottom.saturating_add(page).min(limit),
                    KeyCode::PageDown => from_bottom = from_bottom.saturating_sub(page),
                    KeyCode::Home => from_bottom = limit,
                    KeyCode::End => from_bottom = 0,
                    _ => {}
                }
            }
            Event::Mouse(mouse) => {
                match mouse.kind {
                    MouseEventKind::ScrollUp => {
                        from_bottom = from_bottom.saturating_add(3).min(limit)
                    }
                    MouseEventKind::ScrollDown => from_bottom = from_bottom.saturating_sub(3),
                    _ => continue,
                }
                dirty = true;
            }
            _ => {}
        }
    }
}
