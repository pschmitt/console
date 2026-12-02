//! Render a console's pseudoterminal (the OCI serial console, an SSH
//! session) inside the Console screen.

use std::num::NonZeroU16;
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::Result;
use console_core::terminal::PtyProcess;
use ratatui::crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind,
};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::Line;

use super::{Action, BracketedPaste, DOUBLE_ESCAPE_WINDOW, Exit, Keys, Screen, view_exit};

const INPUT_LIMIT: usize = 1024 * 1024;

pub(super) fn show(
    screen: &mut Screen,
    name: &str,
    title: &str,
    command: Command,
    more: bool,
    keys: &Keys,
) -> Result<(Exit, i32)> {
    let _paste = BracketedPaste::enable(true);
    let [_, area, _] = regions(screen.terminal().size()?.into());
    let (mut rows, mut cols) = dimensions(area);
    let mut connection = PtyProcess::start(command, rows.get(), cols.get())?;
    let mut parser = vt100::Parser::new(rows, cols, 2_000);
    let mut output = [0; 8192];
    let mut pending = Vec::new();
    let mut escape = None;
    let mut dirty = true;
    // A session that failed stays on screen, so that its last words can be read.
    let mut ended: Option<i32> = None;
    loop {
        for _ in 0..8 {
            if ended.is_some() {
                break;
            }
            let count = connection.read_available(&mut output)?;
            if count == 0 {
                break;
            }
            parser.process(&output[..count]);
            dirty = true;
        }
        if ended.is_none()
            && let Some(code) = connection.exit_status()?
        {
            if code == 0 {
                return Ok((Exit::Back, code));
            }
            ended = Some(code);
            pending.clear();
            dirty = true;
        }
        if escape.is_some_and(|until| Instant::now() >= until) {
            enqueue(&mut pending, b"\x1b");
            escape = None;
        }
        if !pending.is_empty() {
            let count = connection.write_available(&pending)?;
            pending.drain(..count);
        }
        if std::mem::take(&mut dirty) {
            screen.terminal().draw(|frame| {
                let [header, body, footer] = regions(frame.area());
                frame.render_widget(
                    Line::from(format!(" {name} · {title}")).bold().cyan(),
                    header,
                );
                draw(frame, body, parser.screen());
                let next = if more {
                    format!("   {} next view", keys.hint(Action::Next))
                } else {
                    String::new()
                };
                let footer_line = match ended {
                    Some(code) => Line::from(format!(
                        " exited with status {code}   any key back   {} reconnect{next}   {} quit",
                        keys.hint(Action::Restart),
                        keys.hint(Action::Quit),
                    ))
                    .yellow(),
                    None => Line::from(format!(
                        " {} back   {} reconnect{next}   {} quit",
                        keys.hint(Action::Detach),
                        keys.hint(Action::Restart),
                        keys.hint(Action::Quit),
                    ))
                    .dim(),
                };
                frame.render_widget(footer_line, footer);
            })?;
        }
        if !event::poll(Duration::from_millis(25))? {
            continue;
        }
        match event::read()? {
            Event::Resize(cols_new, rows_new) => {
                dirty = true;
                let [_, body, _] = regions(Rect::new(0, 0, cols_new, rows_new));
                let size = dimensions(body);
                if size != (rows, cols) {
                    (rows, cols) = size;
                    if ended.is_none() {
                        connection.resize(rows.get(), cols.get())?;
                    }
                    parser.set_size(rows, cols);
                }
            }
            Event::Key(key) if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
                if let Some(exit) = view_exit(keys, key, more) {
                    return Ok((exit, 0));
                }
                if keys.is(Action::Restart, key) {
                    return Ok((Exit::Restart, 0));
                }
                if let Some(code) = ended {
                    return Ok((Exit::Back, code));
                }
                if key.code == KeyCode::Esc && key.modifiers.is_empty() {
                    if escape.take().is_some() {
                        return Ok((Exit::Back, 0));
                    }
                    escape = Some(Instant::now() + DOUBLE_ESCAPE_WINDOW);
                    continue;
                }
                if escape.take().is_some() {
                    enqueue(&mut pending, b"\x1b");
                }
                enqueue(
                    &mut pending,
                    &encode(key, parser.screen().application_cursor()),
                );
                parser.screen_mut().set_scrollback(0);
                dirty = true;
            }
            Event::Paste(_) if ended.is_some() => {}
            Event::Paste(text) => {
                if escape.take().is_some() {
                    enqueue(&mut pending, b"\x1b");
                }
                if parser.screen().bracketed_paste() {
                    let paste = format!("\x1b[200~{text}\x1b[201~");
                    enqueue(&mut pending, paste.as_bytes());
                } else {
                    enqueue(&mut pending, text.as_bytes());
                }
                parser.screen_mut().set_scrollback(0);
                dirty = true;
            }
            Event::Mouse(mouse) => {
                dirty = true;
                let position = parser.screen().scrollback();
                match mouse.kind {
                    MouseEventKind::ScrollUp => parser
                        .screen_mut()
                        .set_scrollback(position.saturating_add(3)),
                    MouseEventKind::ScrollDown => parser
                        .screen_mut()
                        .set_scrollback(position.saturating_sub(3)),
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

fn enqueue(pending: &mut Vec<u8>, bytes: &[u8]) {
    if pending.len().saturating_add(bytes.len()) <= INPUT_LIMIT {
        pending.extend_from_slice(bytes);
    }
}

fn regions(area: Rect) -> [Rect; 3] {
    let chrome = u16::from(area.height >= 4);
    Layout::vertical([
        Constraint::Length(chrome),
        Constraint::Min(0),
        Constraint::Length(chrome),
    ])
    .areas(area)
}

fn dimensions(area: Rect) -> (NonZeroU16, NonZeroU16) {
    (
        NonZeroU16::new(area.height).unwrap_or(NonZeroU16::MIN),
        NonZeroU16::new(area.width).unwrap_or(NonZeroU16::MIN),
    )
}

fn colour(color: vt100::Color) -> Color {
    match color {
        vt100::Color::Default => Color::Reset,
        vt100::Color::Idx(index) => Color::Indexed(index),
        vt100::Color::Rgb(red, green, blue) => Color::Rgb(red, green, blue),
    }
}

fn draw(frame: &mut ratatui::Frame, area: Rect, terminal: &vt100::Screen) {
    for y in 0..area.height {
        for x in 0..area.width {
            let Some(source) = terminal.cell(y, x) else {
                continue;
            };
            if source.is_wide_continuation() {
                continue;
            }
            let Some(target) = frame.buffer_mut().cell_mut((area.x + x, area.y + y)) else {
                continue;
            };
            let mut modifiers = Modifier::empty();
            modifiers.set(Modifier::BOLD, source.bold());
            modifiers.set(Modifier::DIM, source.dim());
            modifiers.set(Modifier::ITALIC, source.italic());
            modifiers.set(Modifier::UNDERLINED, source.underline());
            modifiers.set(Modifier::REVERSED, source.inverse());
            let content = source.contents();
            target.set_symbol(if content.is_empty() { " " } else { content });
            target.set_style(
                Style::new()
                    .fg(colour(source.fgcolor()))
                    .bg(colour(source.bgcolor()))
                    .add_modifier(modifiers),
            );
        }
    }
    let (y, x) = terminal.cursor_position();
    if !terminal.hide_cursor() && terminal.scrollback() == 0 && x < area.width && y < area.height {
        frame.set_cursor_position((area.x + x, area.y + y));
    }
}

fn encode(key: KeyEvent, application_cursor: bool) -> Vec<u8> {
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    let modifier = 1 + u8::from(shift) + 2 * u8::from(alt) + 4 * u8::from(control);
    let final_byte = match key.code {
        KeyCode::Up => Some('A'),
        KeyCode::Down => Some('B'),
        KeyCode::Right => Some('C'),
        KeyCode::Left => Some('D'),
        KeyCode::Home => Some('H'),
        KeyCode::End => Some('F'),
        KeyCode::F(n @ 1..=4) => Some(char::from(b'P' + n - 1)),
        _ => None,
    };
    if let Some(final_byte) = final_byte {
        return if modifier != 1 {
            format!("\x1b[1;{modifier}{final_byte}").into_bytes()
        } else if application_cursor || matches!(key.code, KeyCode::F(_)) {
            format!("\x1bO{final_byte}").into_bytes()
        } else {
            format!("\x1b[{final_byte}").into_bytes()
        };
    }
    let parameter = match key.code {
        KeyCode::Insert => Some(2),
        KeyCode::Delete => Some(3),
        KeyCode::PageUp => Some(5),
        KeyCode::PageDown => Some(6),
        KeyCode::F(n @ 5..=12) => Some([15, 17, 18, 19, 20, 21, 23, 24][usize::from(n - 5)]),
        _ => None,
    };
    if let Some(parameter) = parameter {
        return if modifier != 1 {
            format!("\x1b[{parameter};{modifier}~").into_bytes()
        } else {
            format!("\x1b[{parameter}~").into_bytes()
        };
    }
    let mut utf8 = [0; 4];
    let value = match key.code {
        KeyCode::Char(c) if control && (c.is_ascii_alphabetic() || ('@'..='_').contains(&c)) => {
            utf8[0] = c.to_ascii_uppercase() as u8 & 0x1f;
            &utf8[..1]
        }
        KeyCode::Char(' ') if control => b"\0",
        KeyCode::Char(c) => c.encode_utf8(&mut utf8).as_bytes(),
        KeyCode::Enter => b"\r",
        KeyCode::Backspace => b"\x7f",
        KeyCode::Tab => b"\t",
        KeyCode::BackTab => return b"\x1b[Z".to_vec(),
        KeyCode::Esc => b"\x1b",
        _ => return Vec::new(),
    };
    if alt {
        [b"\x1b", value].concat()
    } else {
        value.to_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_input_has_the_guest_control_and_cursor_sequences() {
        let key = |code, modifiers| KeyEvent::new(code, modifiers);
        assert_eq!(
            encode(key(KeyCode::Char('c'), KeyModifiers::CONTROL), false),
            b"\x03"
        );
        assert_eq!(
            encode(key(KeyCode::Up, KeyModifiers::NONE), true),
            b"\x1bOA"
        );
        assert_eq!(
            encode(key(KeyCode::Up, KeyModifiers::CONTROL), false),
            b"\x1b[1;5A"
        );
        assert_eq!(
            encode(key(KeyCode::Char('é'), KeyModifiers::NONE), false),
            "é".as_bytes()
        );
    }
}
