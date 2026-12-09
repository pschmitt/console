//! What a lifecycle command prints, for the loading screen: the last lines
//! of its stdout and stderr, as plain text, in a box that follows the end.
//!
//! The text is only drawn on the screen; it never goes into an error or a
//! log, since a command can print anything.

use std::collections::VecDeque;
use std::io::Read;
use std::sync::{Arc, Mutex};
use std::thread;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph};

use super::{PICKER_BORDER, PICKER_MUTED, PICKER_TEXT};

/// Lines kept; the box shows the last of them.
const KEEP: usize = 500;
/// A line longer than this is cut.
const LINE: usize = 512;

#[derive(Default)]
struct Lines {
    done: VecDeque<String>,
    /// The line being written, per stream (stdout, stderr).
    current: [String; 2],
}

/// The output of a running command, filled by a reader thread per stream.
#[derive(Clone, Default)]
pub struct Output(Arc<Mutex<Lines>>);

impl Output {
    /// Read the stdout and stderr of CHILD until they close.
    pub fn follow(child: &mut std::process::Child) -> Self {
        let output = Self::default();
        if let Some(stdout) = child.stdout.take() {
            output.read(0, stdout);
        }
        if let Some(stderr) = child.stderr.take() {
            output.read(1, stderr);
        }
        output
    }

    fn read(&self, stream: usize, mut from: impl Read + Send + 'static) {
        let output = self.clone();
        thread::spawn(move || {
            let mut buffer = [0u8; 4096];
            while let Ok(n) = from.read(&mut buffer) {
                if n == 0 {
                    break;
                }
                output.push(stream, &String::from_utf8_lossy(&buffer[..n]));
            }
            output.push(stream, "\n");
        });
    }

    fn push(&self, stream: usize, text: &str) {
        let mut lines = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let mut escape = Escape::None;
        for c in text.chars() {
            match escape {
                Escape::None => {}
                Escape::Start => {
                    escape = if c == '[' { Escape::Csi } else { Escape::None };
                    continue;
                }
                Escape::Csi => {
                    if ('@'..='~').contains(&c) {
                        escape = Escape::None;
                    }
                    continue;
                }
            }
            match c {
                '\x1b' => escape = Escape::Start,
                '\n' => {
                    let line = std::mem::take(&mut lines.current[stream]);
                    if !line.trim().is_empty() {
                        lines.done.push_back(line);
                        if lines.done.len() > KEEP {
                            lines.done.pop_front();
                        }
                    }
                }
                // A progress bar redraws its line.
                '\r' => lines.current[stream].clear(),
                '\t' => lines.current[stream].push_str("    "),
                c if c.is_control() => {}
                c if lines.current[stream].len() < LINE => lines.current[stream].push(c),
                _ => {}
            }
        }
    }

    /// The last N lines, the ones still being written included.
    pub fn tail(&self, n: usize) -> Vec<String> {
        let lines = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<String> = lines
            .done
            .iter()
            .cloned()
            .chain(
                lines
                    .current
                    .iter()
                    .filter(|l| !l.trim().is_empty())
                    .cloned(),
            )
            .collect();
        out.drain(..out.len().saturating_sub(n));
        out
    }

    pub fn is_empty(&self) -> bool {
        self.tail(1).is_empty()
    }
}

#[derive(Clone, Copy)]
enum Escape {
    None,
    Start,
    Csi,
}

/// LINES (the loading screen) above a box with the end of OUTPUT, the two
/// centred together in AREA. Without output, only the lines.
pub fn draw(
    frame: &mut Frame,
    area: Rect,
    lines: Vec<Line<'static>>,
    title: &str,
    output: &Output,
) {
    let shown = lines.len() as u16;
    if output.is_empty() || area.height < shown + 5 || area.width < 20 {
        console_core::viewer::render_loading(frame, area, lines);
        return;
    }
    let height = (area.height - shown - 1).clamp(3, 14);
    let width = area.width.saturating_sub(4).min(100);
    let top = area.y + (area.height - shown - 1 - height) / 2;
    console_core::viewer::render_loading(
        frame,
        Rect {
            y: top,
            height: shown,
            ..area
        },
        lines,
    );
    let rect = Rect::new(
        area.x + (area.width - width) / 2,
        top + shown + 1,
        width,
        height,
    );
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(PICKER_BORDER))
        .title(Span::raw(format!(" {title} ")).fg(PICKER_MUTED));
    let inner = block.inner(rect);
    frame.render_widget(Clear, rect);
    frame.render_widget(block, rect);
    let text: Vec<Line> = output
        .tail(usize::from(inner.height))
        .into_iter()
        .map(|line| Line::from(line).fg(PICKER_TEXT))
        .collect();
    frame.render_widget(Paragraph::new(text), inner);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_is_plain_text_and_follows_the_end() {
        let output = Output::default();
        output.push(0, "one\n\x1b[1;32mtwo\x1b[0m\n");
        output.push(1, "progress 10%\rprogress 90%");
        assert_eq!(output.tail(5), ["one", "two", "progress 90%"]);
        assert_eq!(output.tail(1), ["progress 90%"]);
        for i in 0..KEEP + 10 {
            output.push(0, &format!("{i}\n"));
        }
        assert_eq!(output.tail(2)[0], format!("{}", KEEP + 9));
    }
}
