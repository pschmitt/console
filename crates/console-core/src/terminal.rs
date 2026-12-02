//! Local terminal control and the quit shortcut shared by terminal consoles.

use std::fs::{File, OpenOptions};
use std::io::{self, IsTerminal, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicI32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

/// The user requested that the application exit from an interactive console.
#[derive(Debug, thiserror::Error)]
#[error("console quit requested")]
pub struct Quit;

/// How long a console subprocess has to exit after SIGTERM.
const EXIT_GRACE: Duration = Duration::from_secs(3);
pub(crate) static RUN_LOCK: Mutex<()> = Mutex::new(());
pub(crate) static SIGNAL: AtomicI32 = AtomicI32::new(0);

// ---------------------------------------------------------------- signals

#[derive(Debug)]
pub(crate) struct Interrupted(pub(crate) i32);

impl std::fmt::Display for Interrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "interrupted by signal {}", self.0)
    }
}

impl std::error::Error for Interrupted {}

extern "C" fn on_signal(sig: libc::c_int) {
    SIGNAL.store(sig, Ordering::SeqCst);
}

/// Catches SIGINT, SIGTERM and SIGHUP into [`SIGNAL`] for its lifetime, and
/// puts the previous handlers back afterwards.
pub(crate) struct SignalGuard {
    saved: Vec<(libc::c_int, libc::sigaction)>,
}

impl SignalGuard {
    pub(crate) fn install() -> Self {
        SIGNAL.store(0, Ordering::SeqCst);
        let mut saved = Vec::new();
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            // SAFETY: plain sigaction(2) with an async-signal-safe handler
            // that only stores into an atomic.
            unsafe {
                let mut new: libc::sigaction = std::mem::zeroed();
                new.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
                libc::sigemptyset(&mut new.sa_mask);
                new.sa_flags = 0;
                let mut old: libc::sigaction = std::mem::zeroed();
                if libc::sigaction(sig, &new, &mut old) == 0 {
                    saved.push((sig, old));
                }
            }
        }
        Self { saved }
    }
}

impl Drop for SignalGuard {
    fn drop(&mut self) {
        for (sig, old) in &self.saved {
            // SAFETY: restores what sigaction returned earlier.
            unsafe { libc::sigaction(*sig, old, std::ptr::null_mut()) };
        }
        SIGNAL.store(0, Ordering::SeqCst);
    }
}

pub(crate) fn check_signal() -> Result<()> {
    match SIGNAL.load(Ordering::SeqCst) {
        0 => Ok(()),
        sig => Err(Interrupted(sig).into()),
    }
}

/// Run an interactive local command and reserve Console's quit shortcut.
pub fn run_command(command: &str) -> Result<i32> {
    let _lock = RUN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _signals = SignalGuard::install();
    let mut child = Command::new("sh");
    child.arg("-c").arg(command);
    match run(child) {
        Err(error) if error.is::<Interrupted>() => Ok(128 + error.downcast::<Interrupted>()?.0),
        result => result,
    }
}

/// Run COMMAND on this terminal until it ends, like [`run_command`].
pub fn run_process(command: Command) -> Result<i32> {
    let _lock = RUN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _signals = SignalGuard::install();
    match run(command) {
        Err(error) if error.is::<Interrupted>() => Ok(128 + error.downcast::<Interrupted>()?.0),
        result => result,
    }
}

/// Run a subprocess on our terminal until it ends. A signal for us is passed on to it
/// (SIGTERM, then SIGKILL after a grace period).
pub(crate) fn run(mut cmd: Command) -> Result<i32> {
    let mut terminal = Terminal::attach(&mut cmd)?;
    let mut child = spawn(cmd)?;
    let mut terminated: Option<Instant> = None;
    let mut killed = false;
    let mut quit = false;
    let mut relay_error = None;
    let status = loop {
        if let Some(status) = child
            .try_wait()
            .context("waiting for the console subprocess")?
        {
            break status;
        }
        if SIGNAL.load(Ordering::SeqCst) != 0 || quit || relay_error.is_some() {
            let target = if terminal.is_some() {
                -(child.id() as i32)
            } else {
                child.id() as i32
            };
            match terminated {
                None => {
                    // SAFETY: signalling the child or its private process group.
                    unsafe { libc::kill(target, libc::SIGTERM) };
                    terminated = Some(Instant::now());
                }
                Some(at) if !killed && at.elapsed() >= EXIT_GRACE => {
                    // SAFETY: signalling the same child or private process group.
                    unsafe { libc::kill(target, libc::SIGKILL) };
                    killed = true;
                }
                Some(_) => {}
            }
        }
        if let Some(terminal) = &mut terminal
            && relay_error.is_none()
        {
            match terminal.step(terminated.is_none()) {
                Ok(pressed) => quit |= pressed,
                Err(error) => relay_error = Some(error),
            }
        } else {
            thread::sleep(Duration::from_millis(50));
        }
    };
    if quit {
        return Err(Quit.into());
    }
    let sig = SIGNAL.load(Ordering::SeqCst);
    if sig != 0 {
        return Err(Interrupted(sig).into());
    }
    if let Some(error) = relay_error {
        return Err(error).context("relaying the console terminal");
    }
    if let Some(terminal) = &mut terminal {
        terminal
            .drain()
            .context("reading the end of the console session")?;
    }
    Ok(status
        .code()
        .or_else(|| status.signal().map(|s| 128 + s))
        .unwrap_or(1))
}

fn spawn(mut cmd: Command) -> Result<Child> {
    let parent = std::process::id() as libc::pid_t;
    // SAFETY: the parent-death signal is set with an async-signal-safe syscall.
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) == -1 {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() != parent {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
    let child = cmd
        .spawn()
        .with_context(|| format!("cannot run {}", cmd.get_program().to_string_lossy()))?;
    Ok(child)
}

const ESCAPE_WAIT: Duration = Duration::from_millis(60);
const QUIT_KEYS: &[&[u8]] = &[
    b"\x1bQ",
    b"\x1b[81;4u",
    b"\x1b[113;4u",
    b"\x1b[113:81;4u",
    b"\x1b[27;4;81~",
    b"\x1b[27;4;113~",
];

#[derive(Default)]
pub(crate) struct Input {
    prefix: Vec<u8>,
    since: Option<Instant>,
}

impl Input {
    pub(crate) fn append(&mut self, bytes: &[u8], now: Instant, output: &mut Vec<u8>) -> bool {
        if self
            .since
            .is_some_and(|since| now.duration_since(since) >= ESCAPE_WAIT)
        {
            output.append(&mut self.prefix);
            self.since = None;
        }
        for &byte in bytes {
            self.prefix.push(byte);
            loop {
                if QUIT_KEYS.contains(&self.prefix.as_slice()) {
                    return true;
                }
                if self.prefix.is_empty() {
                    self.since = None;
                    break;
                }
                if QUIT_KEYS.iter().any(|key| key.starts_with(&self.prefix)) {
                    self.since.get_or_insert(now);
                    break;
                }
                output.push(self.prefix.remove(0));
                self.since = None;
            }
        }
        false
    }
}

/// Read stdin only when poll reports data. `Some(0)` means it has closed.
pub(crate) fn poll_stdin(bytes: &mut [u8]) -> io::Result<Option<usize>> {
    let mut fd = libc::pollfd {
        fd: libc::STDIN_FILENO,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: the poll descriptor and the read buffer cover their stated size.
    match unsafe { libc::poll(&mut fd, 1, 0) } {
        -1 => return Err(io::Error::last_os_error()),
        0 => return Ok(None),
        _ => {}
    }
    if fd.revents & libc::POLLIN == 0 {
        return Ok(Some(0));
    }
    let count = unsafe { libc::read(fd.fd, bytes.as_mut_ptr().cast(), bytes.len()) };
    if count == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(Some(count as usize))
    }
}

/// Watch for the shortcut while a direct terminal console is still connecting.
pub(crate) struct SetupKeys {
    saved: libc::termios,
    input: Input,
}

impl SetupKeys {
    pub(crate) fn start() -> Option<Self> {
        let mut saved = read_settings(libc::STDIN_FILENO).ok()?;
        // Keep the signal-generating keys active during setup.
        let original = saved;
        saved.c_lflag &= !(libc::ICANON | libc::ECHO);
        saved.c_cc[libc::VMIN] = 1;
        saved.c_cc[libc::VTIME] = 0;
        // SAFETY: the attributes were obtained from the same descriptor.
        (unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &saved) } == 0).then(|| Self {
            saved: original,
            input: Input::default(),
        })
    }

    pub(crate) fn poll(&mut self) -> Result<()> {
        let mut bytes = [0; 1024];
        let count = match poll_stdin(&mut bytes) {
            Ok(count) => count.unwrap_or(0),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => return Ok(()),
            Err(error) => return Err(error).context("reading the console keyboard"),
        };
        if self
            .input
            .append(&bytes[..count], Instant::now(), &mut Vec::new())
        {
            return Err(Quit.into());
        }
        Ok(())
    }
}

impl Drop for SetupKeys {
    fn drop(&mut self) {
        // SAFETY: saved contains the original stdin terminal settings.
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.saved) };
    }
}

fn read_settings(fd: RawFd) -> io::Result<libc::termios> {
    // SAFETY: tcgetattr writes terminal settings to the initialized buffer.
    let mut settings = unsafe { std::mem::zeroed() };
    if unsafe { libc::tcgetattr(fd, &mut settings) } == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(settings)
    }
}

fn attach_pty(
    command: &mut Command,
    settings: Option<&libc::termios>,
    window: &libc::winsize,
) -> Result<File> {
    let (mut master, mut slave) = (-1, -1);
    // SAFETY: openpty initializes both descriptors on success. The terminal
    // settings and window size live until the call returns.
    if unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            settings.map_or(std::ptr::null(), std::ptr::from_ref),
            window,
        )
    } == -1
    {
        return Err(io::Error::last_os_error()).context("cannot open an pseudoterminal");
    }
    // SAFETY: both descriptors are newly opened and independently owned.
    let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
    for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
        // SAFETY: fd is live. Only the explicitly attached stdio is inherited.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
            return Err(io::Error::last_os_error())
                .context("cannot protect pseudoterminal descriptors");
        }
    }
    // SAFETY: master is an open PTY descriptor.
    if unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } == -1 {
        return Err(io::Error::last_os_error())
            .context("cannot configure the pseudoterminal relay");
    }
    command
        .stdin(Stdio::from(slave.try_clone()?))
        .stdout(Stdio::from(slave.try_clone()?))
        .stderr(Stdio::from(slave));
    // SAFETY: these syscalls are safe between fork and exec. The slave is
    // installed as stdin before this callback runs.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 || libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(master)
}

/// A child attached to a private PTY for a console rendered inside the TUI.
pub struct PtyProcess {
    master: File,
    child: Option<Child>,
}

impl PtyProcess {
    pub fn start(mut command: Command, rows: u16, cols: u16) -> Result<Self> {
        command.env("TERM", "xterm-256color");
        let master = attach_pty(&mut command, None, &window(rows, cols))?;
        let child = spawn(command)?;
        Ok(Self {
            master,
            child: Some(child),
        })
    }

    pub fn resize(&self, rows: u16, cols: u16) -> io::Result<()> {
        let size = window(rows, cols);
        // SAFETY: master is the PTY descriptor and size is an initialized winsize.
        if unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ, &size) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn read_available(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self.master.read(buffer) {
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) || error.raw_os_error() == Some(libc::EIO) =>
            {
                Ok(0)
            }
            result => result,
        }
    }

    pub fn write_available(&mut self, buffer: &[u8]) -> io::Result<usize> {
        match self.master.write(buffer) {
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) || error.raw_os_error() == Some(libc::EIO) =>
            {
                Ok(0)
            }
            result => result,
        }
    }

    pub fn exit_status(&mut self) -> Result<Option<i32>> {
        check_signal()?;
        let child = self
            .child
            .as_mut()
            .context("console subprocess already ended")?;
        Ok(child.try_wait()?.map(|status| {
            self.child.take();
            status
                .code()
                .or_else(|| status.signal().map(|signal| 128 + signal))
                .unwrap_or(1)
        }))
    }
}

impl Drop for PtyProcess {
    fn drop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        let group = -(child.id() as libc::pid_t);
        // SAFETY: the live child owns this private process group.
        unsafe { libc::kill(group, libc::SIGTERM) };
        let _ = thread::Builder::new()
            .name("console-pty-close".into())
            .spawn(move || {
                let deadline = Instant::now() + EXIT_GRACE;
                while !matches!(child.try_wait(), Ok(Some(_))) {
                    if Instant::now() >= deadline {
                        // SAFETY: this is the same private child process group.
                        unsafe { libc::kill(group, libc::SIGKILL) };
                        let _ = child.wait();
                        break;
                    }
                    thread::sleep(Duration::from_millis(25));
                }
            });
    }
}

fn window(rows: u16, cols: u16) -> libc::winsize {
    libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

pub(super) struct Terminal {
    outer: File,
    master: File,
    saved: libc::termios,
    window: libc::winsize,
    input: Input,
    pending: Vec<u8>,
}

impl Terminal {
    pub(super) fn attach(command: &mut Command) -> Result<Option<Self>> {
        if !(io::stdin().is_terminal() && io::stdout().is_terminal() && io::stderr().is_terminal())
        {
            return Ok(None);
        }
        let outer = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .context("cannot open the controlling terminal")?;
        // SAFETY: termios and winsize are initialized by the respective ioctl.
        let saved = read_settings(outer.as_raw_fd()).context("cannot read terminal settings")?;
        let mut window = unsafe { std::mem::zeroed::<libc::winsize>() };
        // SAFETY: window points to writable storage for the size.
        unsafe { libc::ioctl(outer.as_raw_fd(), libc::TIOCGWINSZ, &mut window) };
        let master = attach_pty(command, Some(&saved), &window)?;
        let mut raw = saved;
        // SAFETY: raw is owned and outer is a live terminal descriptor.
        unsafe { libc::cfmakeraw(&mut raw) };
        if unsafe { libc::tcsetattr(outer.as_raw_fd(), libc::TCSANOW, &raw) } == -1 {
            return Err(io::Error::last_os_error()).context("cannot put the terminal in raw mode");
        }
        Ok(Some(Self {
            outer,
            master,
            saved,
            window,
            input: Input::default(),
            pending: Vec::new(),
        }))
    }

    pub(super) fn step(&mut self, accept_input: bool) -> io::Result<bool> {
        self.resize();
        let mut fds = [
            libc::pollfd {
                fd: self.master.as_raw_fd(),
                events: libc::POLLIN
                    | if self.pending.is_empty() {
                        0
                    } else {
                        libc::POLLOUT
                    },
                revents: 0,
            },
            libc::pollfd {
                fd: self.outer.as_raw_fd(),
                events: if accept_input && self.pending.is_empty() {
                    libc::POLLIN
                } else {
                    0
                },
                revents: 0,
            },
        ];
        // SAFETY: fds covers both entries and is initialized.
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 25) } == -1 {
            let err = io::Error::last_os_error();
            return if err.kind() == io::ErrorKind::Interrupted {
                Ok(false)
            } else {
                Err(err)
            };
        }
        if fds[0].revents & (libc::POLLIN | libc::POLLHUP) != 0 {
            self.drain()?;
        }
        if !accept_input {
            return Ok(false);
        }
        let mut input = [0; 4096];
        let count = if fds[1].revents & libc::POLLIN != 0 {
            self.outer.read(&mut input)?
        } else {
            0
        };
        if self
            .input
            .append(&input[..count], Instant::now(), &mut self.pending)
        {
            return Ok(true);
        }
        if !self.pending.is_empty() {
            match self.master.write(&self.pending) {
                Ok(count) => {
                    self.pending.drain(..count);
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) || err.raw_os_error() == Some(libc::EIO) => {}
                Err(err) => return Err(err),
            }
        }
        Ok(false)
    }

    pub(super) fn drain(&mut self) -> io::Result<()> {
        let mut output = [0; 8192];
        for _ in 0..8 {
            match self.master.read(&mut output) {
                Ok(0) => return Ok(()),
                Ok(count) => self.outer.write_all(&output[..count])?,
                Err(err)
                    if err.kind() == io::ErrorKind::WouldBlock
                        || err.raw_os_error() == Some(libc::EIO) =>
                {
                    return Ok(());
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }

    fn resize(&mut self) {
        let mut size = self.window;
        // SAFETY: size is an initialized winsize for both ioctls.
        unsafe {
            if libc::ioctl(self.outer.as_raw_fd(), libc::TIOCGWINSZ, &mut size) == 0
                && (size.ws_row, size.ws_col, size.ws_xpixel, size.ws_ypixel)
                    != (
                        self.window.ws_row,
                        self.window.ws_col,
                        self.window.ws_xpixel,
                        self.window.ws_ypixel,
                    )
                && libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ, &size) == 0
            {
                self.window = size;
            }
        }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        // SAFETY: the outer terminal remains open and saved came from it.
        unsafe { libc::tcsetattr(self.outer.as_raw_fd(), libc::TCSANOW, &self.saved) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_split_quit_chords_without_consuming_other_keys() {
        let now = Instant::now();
        for key in QUIT_KEYS {
            let mut input = Input::default();
            let mut output = Vec::new();
            assert!(!input.append(b"hello\x1bq\x1b[A", now, &mut output));
            assert!(!input.append(&key[..1], now, &mut output));
            assert!(input.append(&key[1..], now, &mut output));
            assert_eq!(output, b"hello\x1bq\x1b[A");
        }
    }

    #[test]
    fn standalone_escape_expires_before_later_uppercase_q() {
        let now = Instant::now();
        let mut input = Input::default();
        let mut output = Vec::new();
        assert!(!input.append(b"\x1b", now, &mut output));
        assert!(!input.append(b"Q", now + ESCAPE_WAIT, &mut output));
        assert_eq!(output, b"\x1bQ");
    }
}
