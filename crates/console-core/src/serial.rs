//! Serial consoles that run on this terminal: OpenStack's serial console
//! (over the console proxy's WebSocket) or, without one, its console log.

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::endpoint::OpenStackConsole;

/// What an OpenStack console view shows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogMode {
    /// The serial console, else the console log.
    #[default]
    Auto,
    /// The serial console only.
    Serial,
    /// The console log only, polled.
    Log,
}

/// Ctrl+] ends the session (the dashboard takes it first, so this matters
/// only when run by hand).
const DETACH: u8 = 0x1d;

/// Puts the terminal on stdin into raw mode, and back at the end.
struct RawMode(Option<libc::termios>);

impl RawMode {
    fn enter() -> Self {
        // SAFETY: tcgetattr/tcsetattr work on fd 0 and an owned termios.
        unsafe {
            if libc::isatty(0) != 1 {
                return Self(None);
            }
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut t) != 0 {
                return Self(None);
            }
            let saved = t;
            libc::cfmakeraw(&mut t);
            if libc::tcsetattr(0, libc::TCSANOW, &t) != 0 {
                return Self(None);
            }
            Self(Some(saved))
        }
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        if let Some(t) = &self.0 {
            // SAFETY: restores the attributes read by `enter`.
            unsafe { libc::tcsetattr(0, libc::TCSANOW, t) };
        }
    }
}

/// One line of an OpenStack console log, made fit for a terminal.
///
/// Nova returns the log with the ESC bytes of the guest's escape sequences
/// taken out, which leaves their visible rest (`[0;32m`, `[?7h`, `]104\`) in
/// the text. Colours (`[…m`) get their ESC back, so the log keeps them; every
/// other control sequence (cursor movement, erasing, modes, OSC and DCS
/// strings, the ESC 7/8 around a cursor probe) is dropped. `None` for a line
/// with nothing left to show. Text such as `[  OK  ]`, `[   1.234]` or
/// `[Install]` stays.
fn clean_log_line(line: &str, keep_colours: bool) -> Option<String> {
    let mut line = line.strip_prefix("M[K").unwrap_or(line);
    // ESC M (reverse index) in front of systemd's status marks.
    if let Some(rest) = line.strip_prefix('M')
        && (rest.starts_with("[  OK  ]") || rest.starts_with("[ *") || rest.starts_with("[**"))
    {
        line = rest;
    }
    let b = line.as_bytes();
    let mut out = String::with_capacity(line.len() + 8);
    let mut colour = false;
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            0x1b => {
                // An ESC that survived: what follows is parsed as if it had not.
                i += 1;
                if matches!(b.get(i), Some(b'7' | b'8')) {
                    i += 1;
                }
                continue;
            }
            b'[' => {
                let start = i + 1;
                let mut j = start;
                while j < b.len()
                    && matches!(b[j], b'0'..=b'9' | b';' | b':' | b'?' | b'=' | b'>' | b'!')
                {
                    j += 1;
                }
                let params = &line[start..j];
                while !params.is_empty() && j < b.len() && (b' '..=b'/').contains(&b[j]) {
                    j += 1;
                }
                if let Some(&fin) = b.get(j) {
                    let next_alpha = b.get(j + 1).is_some_and(u8::is_ascii_alphabetic);
                    let sgr = fin == b'm'
                        && params
                            .bytes()
                            .all(|c| c.is_ascii_digit() || c == b';' || c == b':')
                        && (!params.is_empty() || !next_alpha);
                    if sgr {
                        out.push_str("\x1b[");
                        out.push_str(params);
                        out.push('m');
                        colour = true;
                        i = j + 1;
                        continue;
                    }
                    let bare_erase = params.is_empty() && matches!(fin, b'K' | b'J') && !next_alpha;
                    if (!params.is_empty()
                        && (fin.is_ascii_alphabetic() || matches!(fin, b'@' | b'~')))
                        || bare_erase
                    {
                        // The ESC 7 before a cursor-position probe, and the ESC 8
                        // after it.
                        if fin == b'H' && out.ends_with('7') {
                            out.pop();
                        }
                        i = j + 1;
                        if fin == b'n' && b.get(i) == Some(&b'8') {
                            i += 1;
                        }
                        continue;
                    }
                }
            }
            b']' if b.get(i + 1).is_some_and(u8::is_ascii_digit) => {
                if let Some(end) = line[i..].find(['\\', '\x07']) {
                    let body = &line[i + 1..i + end];
                    let digits = body.bytes().take_while(u8::is_ascii_digit).count();
                    if body[digits..].is_empty() || body[digits..].starts_with(';') {
                        i += end + 1;
                        continue;
                    }
                }
            }
            b'P' if line[i..].starts_with("P+q") => {
                if let Some(end) = line[i..].find('\\')
                    && line[i + 3..i + end].bytes().all(|c| c.is_ascii_hexdigit())
                {
                    // The ESC 7 / ESC 8 (save, restore cursor) around the query.
                    while out.ends_with(['7', '8']) {
                        out.pop();
                    }
                    i += end + 1;
                    continue;
                }
            }
            _ => {}
        }
        let ch = line[i..].chars().next().expect("in bounds");
        if !ch.is_control() || ch == '\t' {
            out.push(ch);
        }
        i += ch.len_utf8();
    }
    // Nothing but colours and blanks: nothing to show.
    let mut visible = out.clone();
    while let Some(at) = visible.find("\x1b[") {
        let end = visible[at..]
            .find('m')
            .map_or(visible.len(), |e| at + e + 1);
        visible.replace_range(at..end, "");
    }
    if visible.trim().is_empty() {
        return None;
    }
    if !keep_colours {
        return Some(visible);
    }
    if colour {
        // A colour must not run on into the next line.
        out.push_str("\x1b[0m");
    }
    Some(out)
}

const LOG_LINES: u16 = 200;
const LOG_INTERVAL: std::time::Duration = std::time::Duration::from_secs(3);

/// A background poller for the OpenStack log shown in the TUI. Dropping it
/// cancels any in-flight query.
pub struct LogTail {
    results: std::sync::mpsc::Receiver<Result<Vec<String>, String>>,
    _cancel: tokio::sync::oneshot::Sender<()>,
}

impl LogTail {
    pub fn start(console: &OpenStackConsole) -> Result<Self> {
        let options = console.options();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("cannot start the console log runtime")?;
        let (sender, results) = std::sync::mpsc::sync_channel(1);
        let (cancel, stopped) = tokio::sync::oneshot::channel();
        std::thread::Builder::new().name("console-log".into()).spawn(move || {
            runtime.block_on(async {
                tokio::select! {
                    _ = stopped => {}
                    _ = async {
                        loop {
                            let snapshot = crate::openstack::fetch_log(&options, LOG_LINES).await
                                .map(|text| text.replace('\r', "\n").lines()
                                    .filter_map(|line| clean_log_line(line, false)).collect())
                                .map_err(|error| error.to_string());
                            if let Err(std::sync::mpsc::TrySendError::Disconnected(_)) = sender.try_send(snapshot) {
                                break;
                            }
                            tokio::time::sleep(LOG_INTERVAL).await;
                        }
                    } => {}
                }
            });
            runtime.shutdown_background();
        }).context("cannot start the console log poller")?;
        Ok(Self {
            results,
            _cancel: cancel,
        })
    }

    pub fn poll(&self) -> Option<Result<Vec<String>, String>> {
        self.results.try_recv().ok()
    }
}

/// Show the server's console log, and what is added to it, until killed.
async fn stream_log(console: &OpenStackConsole) -> i32 {
    use std::io::Write;
    let opts = console.options();
    // Output only: the dashboard keeps the keyboard, and nothing typed shows.
    crate::progress::read_only();
    let mut prev = String::new();
    let mut failures = 0;
    loop {
        match crate::openstack::fetch_log(&opts, LOG_LINES).await {
            Ok(text) => {
                if failures == 0 && prev.is_empty() {
                    crate::progress::ready();
                }
                failures = 0;
                // Redraws (carriage returns) count as lines; what is left of
                // each line after cleaning is compared and shown.
                let text = text
                    .replace("\r\n", "\n")
                    .replace('\r', "\n")
                    .lines()
                    .filter_map(|line| clean_log_line(line, true))
                    .collect::<Vec<_>>()
                    .join("\n");
                let old: Vec<&str> = prev.lines().collect();
                let new: Vec<&str> = text.lines().collect();
                let mut out = std::io::stdout().lock();
                for line in crate::openstack::new_log_lines(&old, &new) {
                    // A raw terminal: lines need the carriage return too.
                    let _ = write!(out, "{line}\r\n");
                }
                let _ = out.flush();
                prev = text;
            }
            Err(e) => {
                failures += 1;
                let _ = writeln!(std::io::stderr(), "console log: {e}\r");
                if failures >= 5 {
                    return 1;
                }
            }
        }
        tokio::time::sleep(LOG_INTERVAL).await;
    }
}

/// Read the keyboard without leaving a reader behind when the session exits.
async fn keyboard(
    mut guest: Option<tokio::io::DuplexStream>,
    read_only: bool,
) -> crate::terminal::Quit {
    use std::io::IsTerminal;
    use tokio::io::AsyncWriteExt;

    let interactive = std::io::stdin().is_terminal();
    let mut chord = crate::terminal::Input::default();
    let mut bytes = [0; 1024];
    let mut forward = Vec::new();
    let mut timer = tokio::time::interval(std::time::Duration::from_millis(20));
    loop {
        timer.tick().await;
        let count = match crate::terminal::poll_stdin(&mut bytes) {
            Ok(Some(0)) => break,
            Ok(count) => count.unwrap_or(0),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        if interactive {
            if guest.is_none() && bytes[..count].contains(&3) {
                return crate::terminal::Quit;
            }
            if chord.append(&bytes[..count], std::time::Instant::now(), &mut forward) {
                return crate::terminal::Quit;
            }
        } else {
            forward.extend_from_slice(&bytes[..count]);
        }
        if let Some(guest) = &mut guest {
            let input: &[u8] = if !read_only {
                forward.as_slice()
            } else if forward.contains(&DETACH) {
                &[DETACH]
            } else {
                &[]
            };
            if guest.write_all(input).await.is_err() {
                break;
            }
        }
        forward.clear();
    }
    drop(guest);
    std::future::pending().await
}

async fn log_with_keyboard(console: &OpenStackConsole) -> Result<i32> {
    let _raw = RawMode::enter();
    tokio::select! {
        code = stream_log(console) => Ok(code),
        quit = keyboard(None, true) => Err(quit.into()),
    }
}

/// Run the serial console of an OpenStack server on this terminal until it
/// closes or the user detaches (Ctrl+]). With READ_ONLY nothing typed is
/// sent, except the detach key. Returns the exit status.
pub fn run_openstack(console: &OpenStackConsole, mode: LogMode, read_only: bool) -> Result<i32> {
    use crate::openstack::{Kind, RelayEnd};
    use std::io::Write;
    use tokio::io::AsyncReadExt;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("cannot start the runtime")?;
    let handle = runtime.handle().clone();
    if mode == LogMode::Log {
        crate::progress::step("", &format!("Console log of {}:", console.server));
    } else {
        crate::progress::step(
            "",
            &format!(
                "Connecting to the serial console of {} (Ctrl+] detaches)...",
                console.server
            ),
        );
    }
    let code = runtime.block_on(async {
        if mode == LogMode::Log {
            return log_with_keyboard(console).await;
        }
        let opts = console.options();
        let _raw = RawMode::enter();
        let opened = tokio::select! {
            opened = crate::openstack::open(&opts, Kind::Serial) => opened,
            quit = keyboard(None, true) => return Err(quit.into()),
        };
        let established = match opened {
            Ok(e) => e,
            Err(crate::openstack::Error::Cancelled) => return Ok(1),
            Err(e) if mode == LogMode::Auto => {
                crate::progress::step(
                    "",
                    &format!("No serial console ({e}); showing the console log instead."),
                );
                return log_with_keyboard(console).await;
            }
            Err(e) => {
                let _ = writeln!(std::io::stderr(), "{e}");
                return Ok(1);
            }
        };
        if !established.encrypted {
            let _ = writeln!(
                std::io::stderr(),
                "warning: the console connection is not encrypted"
            );
        }
        crate::progress::ready();
        if read_only {
            let _ = writeln!(std::io::stderr(), "Connected (read-only).");
        } else {
            let _ = writeln!(std::io::stderr(), "Connected. Press Enter to get a prompt.");
        }
        let (in_w, in_r) = tokio::io::duplex(1024);
        let (out_w, mut out_r) = tokio::io::duplex(8192);
        let writer = std::thread::spawn({
            let handle = handle.clone();
            move || {
                let mut buf = vec![0u8; 8192];
                let mut stdout = std::io::stdout();
                while let Ok(n) = handle.block_on(out_r.read(&mut buf)) {
                    if n == 0
                        || stdout
                            .write_all(&buf[..n])
                            .and_then(|()| stdout.flush())
                            .is_err()
                    {
                        break;
                    }
                }
            }
        });
        let end = tokio::select! {
            end = crate::openstack::relay(established.stream, in_r, out_w, Some(DETACH)) => Ok(end),
            quit = keyboard(Some(in_w), read_only) => Err(quit),
        };
        // `relay` consumed the stream and the output half: the writer thread
        // sees the end once what is left is written.
        let _ = writer.join();
        let _ = writeln!(std::io::stderr());
        Ok(match end? {
            Ok(RelayEnd::Detached) => {
                let _ = writeln!(std::io::stderr(), "[detached]");
                0
            }
            Ok(RelayEnd::InputClosed) => 0,
            Ok(RelayEnd::ConsoleClosed) => match established.outcome.get() {
                Some(Err(reason)) => {
                    let _ = writeln!(std::io::stderr(), "console connection failed: {reason}");
                    1
                }
                _ => {
                    let _ = writeln!(std::io::stderr(), "[console closed]");
                    0
                }
            },
            Err(e) => {
                let _ = writeln!(std::io::stderr(), "console error: {e}");
                1
            }
        })
    });
    runtime.shutdown_background();
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn console_log_lines_keep_their_colours_and_lose_other_controls() {
        let c = |l: &str| clean_log_line(l, true);
        assert_eq!(
            clean_log_line("\x1b[31mred\x1b[0m", false).as_deref(),
            Some("red")
        );
        assert_eq!(
            c("[[0;32m  OK  [0m] Started [0;1;39mfoo[0m.").as_deref(),
            Some("[\x1b[0;32m  OK  \x1b[0m] Started \x1b[0;1;39mfoo\x1b[0m.\x1b[0m")
        );
        assert_eq!(c("x[!p]104\\[?7h[1G[0Jy").as_deref(), Some("xy"));
        assert_eq!(c("a]3008;start=bf06\\b").as_deref(), Some("ab"));
        assert_eq!(c("P+q544e\\text").as_deref(), Some("text"));
        assert_eq!(c("7878P+q6E616D65\\"), None);
        // A cursor probe (ESC 7, position, query, ESC 8) and colour-only lines vanish.
        assert_eq!(c("7[32766;32766H[6n8"), None);
        assert_eq!(c("[0m  [0;1m"), None);
        assert_eq!(c("   "), None);
        assert_eq!(c("M[K[  OK  ] up").as_deref(), Some("[  OK  ] up"));
        assert_eq!(c("M[  OK  ] up").as_deref(), Some("[  OK  ] up"));
        // An ESC that is still there is handled the same way.
        assert_eq!(
            c("\x1b[31mred\x1b[0m").as_deref(),
            Some("\x1b[31mred\x1b[0m\x1b[0m")
        );
        // Text that only looks a bit like it stays.
        for keep in [
            "[   1.234] kernel",
            "[  OK  ]",
            "array[3] = x",
            "ä [Ü] ö",
            "a]b",
            "[Install]",
            "[Kernel] [Journal]",
            "Mail",
        ] {
            assert_eq!(c(keep).as_deref(), Some(keep));
        }
    }
}
