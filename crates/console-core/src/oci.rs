//! Serial console of an Oracle Cloud (OCI) instance, through the external
//! `oci` CLI and `ssh`.
//!
//! A port of the `oci::console` shell helper, with these differences:
//!
//! * Only a connection this run created is ever used or deleted. Existing
//!   connections (possibly someone else's) are never listed, reused or
//!   removed.
//! * The connection string the service returns is never handed to a shell. It
//!   is tokenised, validated against the exact shape Oracle documents, and the
//!   `ssh` command line is rebuilt from the validated parts.
//! * Errors from `oci` are reduced to the service's error code and HTTP
//!   status: raw output (which may hold tokens or connection strings) is never
//!   echoed.
//! * The connection is owned by a small helper (`sh`) in a session of its own.
//!   It creates the connection (tagged with a nonce), reports its OCID, and
//!   deletes it as soon as its stdin is closed. Whatever happens to us (a
//!   SIGTERM to the process group, the SIGKILL that follows it, a crash), the
//!   pipe closes and the helper still deletes the connection, also when a
//!   create request was still in flight: it then waits for the request, finds
//!   the connection by its nonce and deletes it.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, BufRead, Read};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;

use crate::util::shell_quote;

use crate::terminal::{self, Interrupted, RUN_LOCK, SIGNAL, SignalGuard, check_signal};

pub(crate) mod discover;
mod signature;
pub mod vnc;

/// How long one read-only `oci` call may take.
const LIST_TIMEOUT: Duration = Duration::from_secs(120);
const GET_TIMEOUT: Duration = Duration::from_secs(60);
/// How long we wait for the helper to report the new connection (it gives the
/// create request 90 s itself).
const CREATE_WAIT: Duration = Duration::from_secs(120);
/// How long we wait for the helper to delete the connection after a normal
/// end of the session, and after a signal. The helper goes on regardless.
const DELETE_WAIT: Duration = Duration::from_secs(75);
const CLEANUP_WAIT: Duration = Duration::from_secs(8);
/// How long a new connection may take to become ACTIVE.
const ACTIVE_TIMEOUT: Duration = Duration::from_secs(300);
const POLL_INTERVAL: Duration = Duration::from_secs(2);
/// Time for the VNC tunnel's SSH process to stop after SIGTERM.
const SSH_GRACE: Duration = Duration::from_secs(3);
const MAX_OUTPUT: u64 = 8 * 1024 * 1024;
/// Size of a throwaway RSA key, unless the options say otherwise.
pub const DEFAULT_RSA_BITS: u32 = 4096;
/// The sizes a throwaway RSA key may have.
pub const RSA_BITS_RANGE: std::ops::RangeInclusive<u32> = 2048..=16384;

/// Settings of one serial console session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Options {
    /// Instance display name, or its OCID (`ocid1.instance.`...). Required.
    pub instance: String,
    /// RSA private key; `<identity>.pub` must exist next to it. Default:
    /// `~/.ssh/id_rsa`, or a throwaway key made with `ssh-keygen` for this
    /// session when that pair is not there. A leading `~` is expanded.
    pub identity: Option<PathBuf>,
    /// Command that prints the public half of an agent-backed RSA key.
    pub identity_command: Option<String>,
    /// Size of the throwaway RSA key. Default: [`DEFAULT_RSA_BITS`].
    pub rsa_bits: Option<u32>,
    /// `oci --config-file`
    pub config_file: Option<PathBuf>,
    /// `oci --cli-rc-file`
    pub cli_rc_file: Option<PathBuf>,
    /// `oci --profile`
    pub profile: Option<String>,
    /// Where `config` and `cli_rc` are looked for when the two options above
    /// are not given, as the shell `oci` wrapper does. Default:
    /// `$XDG_CONFIG_HOME/oci` (`~/.config/oci`). A file that is not there is
    /// skipped, and so is one the CLI's own environment variable
    /// (`OCI_CLI_CONFIG_FILE`, `OCI_CLI_RC_FILE`) already names.
    pub config_dir: Option<PathBuf>,
    /// `--compartment-id` for the lookup by name (default: what the CLI
    /// configuration says, as with the shell helper)
    pub compartment_id: Option<String>,
    /// Do not delete the console connection on exit
    pub keep: bool,
    /// Legacy setting, ignored. Conflicting OCI console connections are replaced.
    pub keep_others: bool,
    /// The `oci` binary (default: `oci` from the PATH)
    pub oci_bin: Option<PathBuf>,
    /// The `ssh` binary (default: `ssh` from the PATH)
    pub ssh_bin: Option<PathBuf>,
}

/// Open the serial console and block until the session ends. Returns the exit
/// code: `ssh`'s own, or 128 plus the signal number when a signal ended the
/// session. Errors are already sanitised.
pub fn run(opts: &Options) -> Result<i32> {
    run_serial(opts, None)
}

/// Run serial setup with progress callbacks, then hand the terminal to SSH.
/// `poll` runs periodically during OCI setup and may return an error to cancel.
/// `ready` runs only after setup, just before SSH takes the terminal.
pub fn run_with_progress(
    opts: &Options,
    poll: &dyn Fn() -> Result<()>,
    status: &dyn Fn(&str),
    ready: &dyn Fn(),
) -> Result<i32> {
    let run_terminal = |command| {
        ready();
        run_attached(command)
    };
    run_serial(
        opts,
        Some(SerialProgress {
            poll,
            status,
            run_terminal: &run_terminal,
            detached_cleanup: false,
        }),
    )
}

/// Run OCI setup and give the configured SSH command to an embedded terminal.
/// Returning from the callback releases the OCI connection in the background.
pub fn run_with_terminal(
    opts: &Options,
    poll: &dyn Fn() -> Result<()>,
    status: &dyn Fn(&str),
    run_terminal: &dyn Fn(Command) -> Result<i32>,
) -> Result<i32> {
    run_serial(
        opts,
        Some(SerialProgress {
            poll,
            status,
            run_terminal,
            detached_cleanup: true,
        }),
    )
}

struct SerialProgress<'a> {
    poll: &'a dyn Fn() -> Result<()>,
    status: &'a dyn Fn(&str),
    run_terminal: &'a dyn Fn(Command) -> Result<i32>,
    detached_cleanup: bool,
}

fn run_serial(opts: &Options, ui: Option<SerialProgress<'_>>) -> Result<i32> {
    // The signal state is process-wide: one session at a time.
    let _lock = RUN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _signals = SignalGuard::install();
    match session(opts, ui) {
        Ok(code) => Ok(code),
        Err(err) => match err.downcast_ref::<Interrupted>() {
            Some(Interrupted(sig)) => {
                info(&format!("interrupted (signal {sig})"));
                Ok(128 + sig)
            }
            None => Err(err),
        },
    }
}

fn info(msg: &str) {
    crate::progress::step("oci: ", msg);
}

/// Sleep for TOTAL, in short steps, ending early with INTERRUPT's error.
fn sleep_with(total: Duration, interrupt: &dyn Fn() -> Result<()>) -> Result<()> {
    let end = Instant::now() + total;
    loop {
        interrupt()?;
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(());
        }
        thread::sleep(left.min(Duration::from_millis(100)));
    }
}

// ------------------------------------------------------- running commands

#[derive(Debug)]
enum RunError {
    Spawn(io::Error),
    Timeout,
    Interrupted(i32),
    Cancelled(anyhow::Error),
    Failed { code: Option<i32>, stderr: String },
}

fn read_bounded<R: Read + Send + 'static>(mut r: R) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = (&mut r).take(MAX_OUTPUT).read_to_end(&mut buf);
        let _ = io::copy(&mut r, &mut io::sink());
        buf
    })
}

/// Run the read-only command CMD to the end and return its stdout. It is
/// killed when a signal arrives (there is nothing to clean up after it). A
/// non-zero exit is an error that carries stderr (never shown as is, see
/// [`explain`]).
fn capture(
    mut cmd: Command,
    timeout: Duration,
    poll: &dyn Fn() -> Result<()>,
) -> Result<Vec<u8>, RunError> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(RunError::Spawn)?;
    let stdout = child.stdout.take().map(read_bounded);
    let stderr = child.stderr.take().map(read_bounded);
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(e) => return Err(RunError::Spawn(e)),
        }
        let sig = SIGNAL.load(Ordering::SeqCst);
        if sig != 0 {
            let _ = child.kill();
            let _ = child.wait();
            return Err(RunError::Interrupted(sig));
        }
        if let Err(error) = poll() {
            let _ = child.kill();
            let _ = child.wait();
            return Err(RunError::Cancelled(error));
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(RunError::Timeout);
        }
        thread::sleep(Duration::from_millis(20));
    };
    let out = stdout.and_then(|h| h.join().ok()).unwrap_or_default();
    let err = stderr.and_then(|h| h.join().ok()).unwrap_or_default();
    if status.success() {
        Ok(out)
    } else {
        Err(RunError::Failed {
            code: status.code(),
            stderr: String::from_utf8_lossy(&err).into_owned(),
        })
    }
}

/// Turn a failure of WHAT into an error that is safe to print.
fn explain(what: &str, err: RunError) -> anyhow::Error {
    match err {
        RunError::Spawn(e) => anyhow!("cannot run {what}: {e}"),
        RunError::Timeout => anyhow!("{what} timed out"),
        RunError::Interrupted(sig) => Interrupted(sig).into(),
        RunError::Cancelled(error) => error,
        RunError::Failed { code, stderr } => {
            let code = code.map_or_else(|| "killed".to_string(), |c| format!("exit {c}"));
            anyhow!("{what} failed ({code}): {}", describe_failure(&stderr))
        }
    }
}

/// A short word safe to print: what the service uses for error codes and
/// lifecycle states.
fn is_safe_token(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
}

/// What the stderr of a failed `oci` is reduced to. The raw text is never
/// shown, not even redacted: it can carry anything (request signatures,
/// tokens, key material, connection strings), and no filter catches all of
/// it. Only the service error's code and HTTP status are kept, and only when
/// they look like a code and a number.
fn describe_failure(stderr: &str) -> String {
    const NO_DETAILS: &str = "no details (run the oci command by hand to see the error)";
    let Some(start) = stderr.find('{') else {
        return NO_DETAILS.to_string();
    };
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&stderr[start..]) else {
        return NO_DETAILS.to_string();
    };
    let code = obj
        .get("code")
        .and_then(Value::as_str)
        .filter(|c| is_safe_token(c));
    let status = obj.get("status").and_then(|s| match s {
        Value::Number(n) => n.as_u64(),
        Value::String(t) => t.parse().ok(),
        _ => None,
    });
    match (code, status) {
        (Some(c), Some(s)) => format!("{c} (HTTP {s})"),
        (Some(c), None) => c.to_string(),
        (None, Some(s)) => format!("HTTP {s}"),
        (None, None) => NO_DETAILS.to_string(),
    }
}

/// Make TEXT (typed by the user) safe to print on a terminal: no control
/// characters (escape sequences), bounded. This is not a redactor: it is never
/// applied to output of the service or of `oci`.
fn sanitize(text: &str) -> String {
    let joined: String = text
        .split_whitespace()
        .map(|w| {
            w.chars()
                .map(|c| if c.is_control() { '?' } else { c })
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join(" ");
    if joined.chars().count() > 300 {
        let mut short: String = joined.chars().take(300).collect();
        short.push_str("...");
        short
    } else {
        joined
    }
}

// ------------------------------------------------------------- oci client

struct OciCli<'a> {
    poll: &'a dyn Fn() -> Result<()>,
    bin: PathBuf,
    global: Vec<OsString>,
}

impl OciCli<'_> {
    fn new(opts: &Options) -> Self {
        let mut global: Vec<OsString> = Vec::new();
        let mut push = |flag: &str, value: &OsStr| {
            let mut arg = OsString::from(format!("--{flag}="));
            arg.push(value);
            global.push(arg);
        };
        let dir = opts.config_dir.clone().or_else(default_config_dir);
        let fallback = |name: &str, env: &str| {
            dir.as_ref()
                .map(|d| d.join(name))
                .filter(|p| std::env::var_os(env).is_none() && p.is_file())
        };
        if let Some(p) = opts
            .config_file
            .clone()
            .or_else(|| fallback("config", "OCI_CLI_CONFIG_FILE"))
        {
            push("config-file", p.as_os_str());
        }
        if let Some(p) = opts
            .cli_rc_file
            .clone()
            .or_else(|| fallback("cli_rc", "OCI_CLI_RC_FILE"))
        {
            push("cli-rc-file", p.as_os_str());
        }
        if let Some(p) = &opts.profile {
            push("profile", OsStr::new(p));
        }
        Self {
            poll: &|| Ok(()),
            bin: opts.oci_bin.clone().unwrap_or_else(|| PathBuf::from("oci")),
            global,
        }
    }

    fn command<I, S>(&self, args: I) -> Command
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut cmd = Command::new(&self.bin);
        cmd.args(&self.global).args(args);
        cmd
    }

    /// The `oci` command with its global options: what the helper runs.
    fn prefix(&self) -> Vec<OsString> {
        let mut v = vec![self.bin.clone().into_os_string()];
        v.extend(self.global.iter().cloned());
        v
    }

    /// Run a read-only `oci` command and parse its JSON output. Empty output
    /// (what the CLI prints for an empty list) is `null`.
    fn json(&self, what: &str, cmd: Command, timeout: Duration) -> Result<Value> {
        let out = capture(cmd, timeout, self.poll).map_err(|e| explain(what, e))?;
        if out.iter().all(u8::is_ascii_whitespace) {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&out).map_err(|_| anyhow!("{what}: the output is not JSON"))
    }

    fn resolve_instance(&self, opts: &Options) -> Result<Target> {
        let name = opts.instance.trim();
        if name.is_empty() {
            bail!("no instance given (name or OCID)");
        }
        if name.starts_with("ocid1.") {
            if !name.starts_with("ocid1.instance.") || !is_ocid_text(name) {
                bail!("not an instance OCID: {}", sanitize(name));
            }
            let compartment = match &opts.compartment_id {
                Some(c) => Some(c.clone()),
                None => self.instance_compartment(name)?,
            };
            return Ok(Target {
                id: name.to_string(),
                compartment,
            });
        }
        if name.starts_with('-') || name.chars().any(char::is_control) {
            bail!("invalid instance name: {}", sanitize(name));
        }
        let mut args = vec![
            "compute".to_string(),
            "instance".to_string(),
            "list".to_string(),
            format!("--display-name={name}"),
            "--all".to_string(),
        ];
        if let Some(c) = &opts.compartment_id {
            args.push(format!("--compartment-id={c}"));
        }
        let listed = self.json("listing instances", self.command(&args), LIST_TIMEOUT)?;
        let mut found = Vec::new();
        for item in listed
            .get("data")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default()
        {
            let text = |k: &str| item.get(k).and_then(Value::as_str);
            let live = !matches!(text("lifecycle-state"), Some("TERMINATED" | "TERMINATING"));
            if live
                && text("display-name") == Some(name)
                && let Some(id) = text("id")
                && id.starts_with("ocid1.instance.")
                && is_ocid_text(id)
            {
                let compartment = opts.compartment_id.clone().or_else(|| {
                    text("compartment-id")
                        .filter(|c| c.starts_with("ocid1.") && is_ocid_text(c))
                        .map(str::to_string)
                });
                found.push(Target {
                    id: id.to_string(),
                    compartment,
                });
            }
        }
        match found.len() {
            0 => bail!("instance not found: {}", sanitize(name)),
            1 => Ok(found.remove(0)),
            n => bail!("{n} instances are named {}: use the OCID", sanitize(name)),
        }
    }

    /// The compartment of instance ID, which the helper needs to find a
    /// connection again by its tag. `None` when it cannot be told (the CLI's
    /// own default compartment applies then).
    fn instance_compartment(&self, id: &str) -> Result<Option<String>> {
        let id_arg = format!("--instance-id={id}");
        let cmd = self.command([
            "compute",
            "instance",
            "get",
            &id_arg,
            "--query",
            "data.\"compartment-id\"",
            "--raw-output",
        ]);
        match capture(cmd, LIST_TIMEOUT, self.poll) {
            Ok(out) => Ok(Some(String::from_utf8_lossy(&out).trim().to_string())
                .filter(|c| c.starts_with("ocid1.") && is_ocid_text(c))),
            Err(RunError::Interrupted(sig)) => Err(Interrupted(sig).into()),
            Err(RunError::Cancelled(error)) => Err(error),
            Err(_) => Ok(None),
        }
    }

    /// Wait until connection ID is ACTIVE; return its string FIELD
    /// (`connection-string`: serial, `vnc-connection-string`: graphical).
    /// INTERRUPT is checked between the steps and ends the wait with its error.
    fn wait_active_field(
        &self,
        id: &str,
        field: &str,
        interrupt: &dyn Fn() -> Result<()>,
    ) -> Result<String> {
        let deadline = Instant::now() + ACTIVE_TIMEOUT;
        loop {
            interrupt()?;
            let cmd = self.command([
                "compute".to_string(),
                "instance-console-connection".to_string(),
                "get".to_string(),
                format!("--instance-console-connection-id={id}"),
            ]);
            let got = self.json("reading the console connection", cmd, GET_TIMEOUT)?;
            let data = got.get("data");
            let state = data
                .and_then(|d| d.get("lifecycle-state"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            match state {
                "ACTIVE" => {
                    return data
                        .and_then(|d| d.get(field))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .ok_or_else(|| anyhow!("the console connection has no {field}"));
                }
                "FAILED" | "DELETING" | "DELETED" => {
                    bail!("the console connection is {state} (not usable)")
                }
                _ => {}
            }
            if Instant::now() >= deadline {
                bail!("the console connection did not become active in time");
            }
            sleep_with(POLL_INTERVAL, interrupt)?;
        }
    }
}

/// The instance a console connection is made for.
struct Target {
    id: String,
    compartment: Option<String>,
}

/// The public and private addresses of the instance OPTS names, for an SSH
/// session. Read-only; ends early once CANCEL is set.
pub(crate) fn addresses(
    opts: &Options,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<crate::ssh::Addresses> {
    let check = || {
        if cancel.load(std::sync::atomic::Ordering::SeqCst) {
            bail!("cancelled");
        }
        Ok(())
    };
    let mut cli = OciCli::new(opts);
    cli.poll = &check;
    let target = cli.resolve_instance(opts)?;
    let args = [
        "compute".to_string(),
        "instance".to_string(),
        "list-vnics".to_string(),
        format!("--instance-id={}", target.id),
    ];
    let listed = cli.json("listing addresses", cli.command(&args), LIST_TIMEOUT)?;
    let vnics = listed
        .get("data")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let list = |key: &str| {
        vnics
            .iter()
            .filter_map(|v| v.get(key).and_then(Value::as_str))
            .filter(|a| crate::endpoint::valid_host(a))
            .map(str::to_string)
            .collect()
    };
    Ok(crate::ssh::Addresses {
        public: list("public-ip"),
        private: list("private-ip"),
    })
}

/// Start the instance OPTS names, or stop it (`SOFTSTOP`: an ACPI
/// shutdown). Blocks.
pub fn power(opts: &Options, action: crate::power::Action) -> Result<()> {
    use crate::power::Action;
    let cli = OciCli::new(opts);
    let target = cli.resolve_instance(opts)?;
    let (what, verb) = match action {
        Action::On => ("starting the instance", "START"),
        Action::Off => ("stopping the instance", "SOFTSTOP"),
        Action::ForceOff | Action::Cycle | Action::Reset => {
            unreachable!("{} is offered for IPMI only", action.name())
        }
    };
    let args = [
        "compute".to_string(),
        "instance".to_string(),
        "action".to_string(),
        format!("--instance-id={}", target.id),
        format!("--action={verb}"),
    ];
    capture(cli.command(args), GET_TIMEOUT, cli.poll).map_err(|e| explain(what, e))?;
    Ok(())
}

/// `$XDG_CONFIG_HOME/oci`, else `~/.config/oci`.
fn default_config_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            home_dir(&|var| std::env::var_os(var))
                .ok()
                .map(|h| h.join(".config"))
        })?;
    Some(base.join("oci"))
}

/// Characters an OCID may contain.
fn is_ocid_text(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 256
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

// ------------------------------------------------------ connection owner

/// The helper that owns one console connection, run with `sh -c` in a session
/// of its own (so that signals to our process group, SIGKILL included, do not
/// reach it) with the `oci` command and its global options as arguments.
///
/// It creates the connection, tagged with a nonce, and prints `id OCID`. Then
/// it waits for a line or EOF on stdin: that is the end of the session, or of
/// its owner (a closed pipe is also what a killed parent leaves behind). It
/// then deletes the connection (unless CONSOLE_OCI_KEEP is 1), printing `deleted`,
/// `delete-failed N` or `kept`.
///
/// When the create request fails or its answer cannot be read, the request may
/// have gone through nevertheless (it is not known whether it is still in
/// flight, whether it timed out on our side, or whether the answer got lost).
/// The helper then looks for a connection of the instance that carries the
/// nonce, and takes that one. It never lists anything else, and deletes
/// nothing but the one connection it created or found by its nonce.
///
/// The service's answers are only ever compared with a strict OCID pattern,
/// never evaluated.
const SUPERVISOR: &str = r##"
trap '' PIPE HUP INT
tc= to=
if command -v timeout >/dev/null 2>&1; then
  tc='timeout -k 5 90'
  to='timeout -k 5 60'
fi
cleanup_timeout=$to
tag="{\"console\":\"$CONSOLE_OCI_NONCE\"}"

valid_id() {
  case $1 in
    ocid1.instanceconsoleconnection.*) ;;
    *) return 1 ;;
  esac
  case $1 in
    *[!A-Za-z0-9._-]*) return 1 ;;
  esac
  return 0
}

find_ours() {
  set -- "$@" compute instance-console-connection list
  if [ -n "$CONSOLE_OCI_COMPARTMENT" ]; then
    set -- "$@" "--compartment-id=$CONSOLE_OCI_COMPARTMENT"
  fi
  found=$($to "$@" \
    "--instance-id=$CONSOLE_OCI_INSTANCE" --all \
    --query "data[?\"freeform-tags\".\"console\"=='$CONSOLE_OCI_NONCE'].id | [0]" \
    --raw-output </dev/null 2>/dev/null)
  if valid_id "$found"; then
    printf '%s\n' "$found"
  fi
}

# Connections that can be deleted. OCI may already be deleting the previous one.
others() {
  set -- "$@" compute instance-console-connection list
  if [ -n "$CONSOLE_OCI_COMPARTMENT" ]; then
    set -- "$@" "--compartment-id=$CONSOLE_OCI_COMPARTMENT"
  fi
  $to "$@" \
    "--instance-id=$CONSOLE_OCI_INSTANCE" --all \
    --query "data[?\"lifecycle-state\"=='ACTIVE' || \"lifecycle-state\"=='FAILED'].id | join(' ', @)" \
    --raw-output </dev/null
}

remaining() {
  printf '%s\n' "$((conflict_deadline - $(date +%s)))"
}

conflict_timeout() {
  printf 'conflict-timeout\n' 2>/dev/null
  exit 1
}

# A connection that is still there (another session's, a leftover, or console's
# own closing after a view switch) makes OCI refuse a new one with 409.
# Delete the connections OCI still reports as available or failed.
conflict_deadline=
closed=
while :; do
  if [ -n "$conflict_deadline" ]; then
    left=$(remaining)
    [ "$left" -gt 0 ] || conflict_timeout
    if [ -n "$to" ]; then
      tc="timeout -k 1 $left"
      to=$tc
    fi
  fi
  out=$($tc "$@" --no-retry compute instance-console-connection create \
    "--instance-id=$CONSOLE_OCI_INSTANCE" "--ssh-public-key-file=$CONSOLE_OCI_PUBKEY" \
    "--freeform-tags=$tag" --query data.id --raw-output </dev/null 2>&1)
  rc=$?
  case $out in
    *"already exists or has not been terminated"*) ;;
    *) break ;;
  esac
  if [ -z "$conflict_deadline" ]; then
    conflict_deadline=$(($(date +%s) + 60))
  fi
  left=$(remaining)
  [ "$left" -gt 0 ] || conflict_timeout
  if [ -n "$to" ]; then
    to="timeout -k 1 $left"
  fi
  old=$(others "$@")
  case $? in
    0) ;;
    124|137) conflict_timeout ;;
    *) printf 'conflict-list-failed\n' 2>/dev/null; exit 1 ;;
  esac
  replaced=
  for other in $old; do
    if ! valid_id "$other"; then
      continue
    fi
    case " $closed " in
      *" $other "*) continue ;;
    esac
    printf 'closing\n' 2>/dev/null
    left=$(remaining)
    [ "$left" -gt 0 ] || conflict_timeout
    if [ -n "$to" ]; then
      to="timeout -k 1 $left"
    fi
    printf 'retiring\n' 2>/dev/null
    $to "$@" compute instance-console-connection delete \
      "--instance-console-connection-id=$other" --force \
      --wait-for-state DELETED --wait-interval-seconds 2 \
      "--max-wait-seconds=$left" </dev/null >/dev/null
    case $? in
      0) closed="$closed $other"; replaced=1 ;;
      2|124|137) conflict_timeout ;;
      *) printf 'conflict-delete-failed\n' 2>/dev/null; exit 1 ;;
    esac
  done
  if [ "$replaced" = 1 ]; then
    continue
  fi
  printf 'waiting\n' 2>/dev/null
  left=$(remaining)
  [ "$left" -gt 0 ] || conflict_timeout
  if [ "$left" -gt 5 ]; then
    left=5
  fi
  sleep "$left"
done
to=$cleanup_timeout
id=
if [ "$rc" -eq 0 ] && valid_id "$out"; then
  id=$out
else
  # The CLI's error, for the caller's message (never shown verbatim).
  printf '%s\n' "$out" >&2
  id=$(find_ours "$@")
fi
if [ -z "$id" ]; then
  printf 'failed %s\n' "$rc" 2>/dev/null
  exit 1
fi
printf 'id %s\n' "$id" 2>/dev/null

read -r _line
if [ "$CONSOLE_OCI_KEEP" = 1 ]; then
  printf 'kept\n' 2>/dev/null
  exit 0
fi
n=0
while :; do
  $to "$@" compute instance-console-connection delete \
    "--instance-console-connection-id=$id" --force </dev/null >/dev/null 2>&1
  rc=$?
  if [ "$rc" -eq 0 ]; then
    break
  fi
  n=$((n + 1))
  if [ "$n" -ge 3 ]; then
    break
  fi
  sleep 2
done
if [ "$rc" -eq 0 ]; then
  printf 'deleted\n' 2>/dev/null
else
  printf 'delete-failed %s\n' "$rc" 2>/dev/null
fi
exit 0
"##;

#[derive(Debug, PartialEq, Eq)]
enum Event {
    Id(String),
    Failed(i32),
    Kept,
    Deleted,
    DeleteFailed(i32),
    /// An earlier connection is still closing; the helper waits for it.
    Waiting,
    /// The instance's other connections are being closed to make room.
    Closing,
    Retiring,
    ConflictTimeout,
    ConflictListFailed,
    ConflictDeleteFailed,
}

fn is_connection_ocid(s: &str) -> bool {
    s.starts_with("ocid1.instanceconsoleconnection.") && is_ocid_text(s)
}

fn parse_event(line: &str) -> Option<Event> {
    let line = line.trim_end();
    let num = |s: &str| s.trim().parse::<i32>().unwrap_or(-1);
    match line.split_once(' ') {
        Some(("id", id)) if is_connection_ocid(id) => Some(Event::Id(id.to_string())),
        Some(("failed", n)) => Some(Event::Failed(num(n))),
        Some(("delete-failed", n)) => Some(Event::DeleteFailed(num(n))),
        None if line == "kept" => Some(Event::Kept),
        None if line == "deleted" => Some(Event::Deleted),
        None if line == "waiting" => Some(Event::Waiting),
        None if line == "closing" => Some(Event::Closing),
        None if line == "retiring" => Some(Event::Retiring),
        None if line == "conflict-timeout" => Some(Event::ConflictTimeout),
        None if line == "conflict-list-failed" => Some(Event::ConflictListFailed),
        None if line == "conflict-delete-failed" => Some(Event::ConflictDeleteFailed),
        _ => None,
    }
}

/// A running helper: the owner of the console connection of this session.
/// Closing it (explicitly with [`Supervisor::finish`], or by dropping it, or by
/// our death) makes the helper delete the connection.
struct Supervisor {
    child: Child,
    stdin: Option<ChildStdin>,
    events: Receiver<Event>,
    stderr: Option<thread::JoinHandle<Vec<u8>>>,
    id: Option<String>,
    keep: bool,
    /// The helper gave up (the request failed): nothing to clean up
    ended: bool,
    /// Print no notices (a full-screen UI owns the terminal)
    quiet: bool,
}

impl Supervisor {
    fn start(cli: &OciCli<'_>, target: &Target, pubkey: &Path, keep: bool) -> Result<Self> {
        let nonce = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        );
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(SUPERVISOR)
            .arg("console-oci")
            .args(cli.prefix())
            .env("CONSOLE_OCI_INSTANCE", &target.id)
            .env("CONSOLE_OCI_PUBKEY", pubkey)
            .env("CONSOLE_OCI_NONCE", &nonce)
            .env(signature::USER_AGENT_ENV, signature::user_agent(&target.id))
            .env(
                "CONSOLE_OCI_COMPARTMENT",
                target.compartment.as_deref().unwrap_or(""),
            )
            .env("CONSOLE_OCI_KEEP", if keep { "1" } else { "0" })
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // SAFETY: setsid is async-signal-safe.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        let mut child = cmd
            .spawn()
            .context("cannot run sh for the console helper")?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().context("no stdout for the helper")?;
        let stderr = child.stderr.take().map(read_bounded);
        let (tx, events) = mpsc::channel();
        thread::spawn(move || {
            let lines = io::BufReader::new(stdout.take(64 * 1024)).lines();
            for line in lines.map_while(Result::ok) {
                if let Some(event) = parse_event(&line)
                    && tx.send(event).is_err()
                {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            stdin,
            events,
            stderr,
            id: None,
            keep,
            ended: false,
            quiet: false,
        })
    }

    /// Wait for the new connection; return its OCID.
    #[cfg(test)]
    fn wait_created(&mut self) -> Result<String> {
        self.wait_created_with(&check_signal, None)
    }

    /// Wait for the new connection and report progress while OCI frees the slot.
    /// An interrupt ends the wait without abandoning the helper’s cleanup.
    fn wait_created_with(
        &mut self,
        interrupt: &dyn Fn() -> Result<()>,
        status: Option<&dyn Fn(&str)>,
    ) -> Result<String> {
        let deadline = Instant::now() + CREATE_WAIT;
        let mut recovery = None;
        loop {
            interrupt()?;
            if Instant::now() >= deadline {
                bail!(
                    "creating the console connection timed out; if the request goes \
                     through after all, the connection is deleted in the background"
                );
            }
            match self.events.recv_timeout(Duration::from_millis(50)) {
                Ok(Event::Id(id)) => {
                    self.id = Some(id.clone());
                    return Ok(id);
                }
                Ok(Event::Failed(rc)) => {
                    self.ended = true;
                    if rc == 0 {
                        bail!("creating the console connection: unexpected response from oci");
                    }
                    bail!(
                        "creating the console connection failed (exit {rc}): {}",
                        describe_failure(&self.failure_text())
                    );
                }
                Ok(Event::ConflictTimeout) => {
                    self.ended = true;
                    bail!(
                        "OCI did not release the previous console connection within 60 seconds; \
                         check its state under Console connection in OCI"
                    );
                }
                Ok(event @ (Event::ConflictListFailed | Event::ConflictDeleteFailed)) => {
                    self.ended = true;
                    let operation = if event == Event::ConflictListFailed {
                        "listing existing OCI console connections"
                    } else {
                        "deleting the previous OCI console connection"
                    };
                    bail!(
                        "{operation} failed: {}",
                        describe_failure(&self.failure_text())
                    );
                }
                Ok(event @ (Event::Closing | Event::Waiting | Event::Retiring)) => {
                    let message = match event {
                        Event::Closing => "Closing the previous console connection",
                        Event::Retiring => "Waiting for OCI to confirm deletion",
                        _ => "Waiting for OCI to release the console slot",
                    };
                    if let Some((_, current, _)) = recovery
                        && current == message
                    {
                        continue;
                    }
                    let now = Instant::now();
                    let start = recovery.map_or(now, |(start, _, _)| start);
                    recovery = Some((start, message, now));
                    if let Some(status) = status {
                        status(message);
                    } else if !self.quiet {
                        crate::progress::waiting("oci: ", message);
                    }
                }
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => {
                    if let Some((start, message, last)) = &mut recovery
                        && last.elapsed() >= Duration::from_secs(10)
                    {
                        *last = Instant::now();
                        let message = format!("{message} ({}s elapsed)", start.elapsed().as_secs());
                        if let Some(status) = status {
                            status(&message);
                        } else if !self.quiet {
                            crate::progress::waiting("oci: ", &message);
                        }
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    self.ended = true;
                    bail!(
                        "the console helper ended unexpectedly: {}",
                        describe_failure(&self.failure_text())
                    );
                }
            }
        }
    }

    /// Wait up to WAIT for the helper to end; true if it has.
    fn reap(&mut self, wait: Duration) -> bool {
        let end = Instant::now() + wait;
        loop {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return true;
            }
            if Instant::now() >= end {
                return false;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// What the helper's `oci` calls wrote to stderr.
    fn failure_text(&mut self) -> String {
        if !self.reap(Duration::from_secs(5)) {
            return String::new();
        }
        self.stderr
            .take()
            .and_then(|h| h.join().ok())
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default()
    }

    fn say(&self, msg: &str) {
        if !self.quiet {
            info(msg);
        }
    }

    /// Close the helper's lifetime pipe immediately. The helper owns cleanup
    /// and survives the app. Reap it and hold the public key while it finishes.
    fn finish_in_background(mut self, identity: ResolvedIdentity) {
        drop(self.stdin.take());
        let _ = thread::Builder::new()
            .name("console-oci-cleanup".into())
            .spawn(move || {
                let _ = self.child.wait();
                drop(identity);
            });
    }

    /// End of the session: have the connection deleted (kept, with `keep`),
    /// and wait for that, not for long after a signal. The helper does the
    /// job in any case, also when we are gone before it is done.
    fn finish(&mut self, interrupted: bool) {
        drop(self.stdin.take());
        if self.ended {
            self.reap(Duration::from_secs(2));
            return;
        }
        match (&self.id, self.keep) {
            (Some(_), false) => self.say("cleaning up the console connection"),
            (None, false) => self.say(
                "the console connection, if it is created after all, is deleted in \
                 the background",
            ),
            _ => {}
        }
        let wait = if interrupted {
            CLEANUP_WAIT
        } else {
            DELETE_WAIT
        };
        let mut deadline = Instant::now() + wait;
        let mut shortened = interrupted;
        loop {
            if !shortened && SIGNAL.load(Ordering::SeqCst) != 0 {
                deadline = deadline.min(Instant::now() + CLEANUP_WAIT);
                shortened = true;
            }
            match self.events.recv_timeout(Duration::from_millis(50)) {
                Ok(Event::Id(id)) => self.id = Some(id),
                // The helper gave up on creating one: nothing to clean up.
                Ok(
                    Event::Failed(_)
                    | Event::Deleted
                    | Event::ConflictTimeout
                    | Event::ConflictListFailed
                    | Event::ConflictDeleteFailed,
                ) => break,
                Ok(Event::Waiting | Event::Closing | Event::Retiring) => {}
                Ok(Event::Kept) => {
                    self.say(&format!(
                        "keeping console connection {}",
                        self.id.as_deref().unwrap_or("?")
                    ));
                    break;
                }
                Ok(Event::DeleteFailed(rc)) => {
                    self.say(&format!(
                        "could not delete console connection {} (oci exit {rc}): delete it by hand",
                        self.id.as_deref().unwrap_or("?")
                    ));
                    break;
                }
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {
                    if Instant::now() >= deadline {
                        self.say("the console connection is deleted in the background");
                        return;
                    }
                }
            }
        }
        self.reap(Duration::from_secs(2));
    }
}

// ------------------------------------------------- connection string parse

/// What a serial console connection string contains, validated.
#[derive(Debug, PartialEq, Eq)]
struct Console {
    /// The instance OCID `ssh` connects to (through the proxy)
    target: String,
    /// The connection OCID: the user name at the console service
    proxy_user: String,
    proxy_host: String,
    proxy_port: Option<u16>,
}

fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || "-_./:@%=,+".contains(c)
}

/// Split S into words like a POSIX shell would, but accept only the plainest
/// syntax: bare words of safe characters, '...' and "..." without any
/// expansion. Everything a shell could act on (`$`, backticks, `\`, `;`, `&`,
/// `|`, redirections, globs, newlines, ...) is an error.
fn split_words(s: &str) -> Result<Vec<String>, &'static str> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' => {
                if in_word {
                    words.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            '\'' | '"' => {
                in_word = true;
                loop {
                    match chars.next() {
                        None => return Err("unterminated quote"),
                        Some(q) if q == c => break,
                        Some(q) if q.is_control() => return Err("control character"),
                        Some('$' | '`' | '\\') if c == '"' => {
                            return Err("shell expansion in a quoted string");
                        }
                        Some(q) => cur.push(q),
                    }
                }
            }
            c if is_word_char(c) => {
                in_word = true;
                cur.push(c);
            }
            _ => return Err("unexpected character"),
        }
    }
    if in_word {
        words.push(cur);
    }
    Ok(words)
}

fn is_host_text(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 253
        && s.split('.').all(|label| {
            !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
}

/// Parse and strictly validate the ProxyCommand of a console connection string
/// (`ssh -W %h:%p [-p PORT] CONN@instance-console.HOST`, the same for the
/// serial and the graphical console): returns the user (EXPECTED_CONN), the
/// host and the optional port.
fn parse_proxy_command(proxy: &str, expected_conn: &str) -> Result<(String, String, Option<u16>)> {
    let bad = bad_string;
    let inner = split_words(proxy).map_err(bad)?;
    let mut it = inner.iter();
    if it.next().map(String::as_str) != Some("ssh") {
        return Err(bad("the ProxyCommand is not ssh"));
    }
    let (mut forward, mut port, mut dest) = (false, None, None);
    while let Some(word) = it.next() {
        match word.as_str() {
            "-W" => {
                if it.next().map(String::as_str) != Some("%h:%p") || forward {
                    return Err(bad("an unexpected -W in the ProxyCommand"));
                }
                forward = true;
            }
            "-p" => {
                let p = it
                    .next()
                    .and_then(|p| p.parse::<u16>().ok())
                    .filter(|p| *p != 0)
                    .ok_or_else(|| bad("an invalid port in the ProxyCommand"))?;
                if port.replace(p).is_some() {
                    return Err(bad("more than one port in the ProxyCommand"));
                }
            }
            w if w.starts_with('-') => {
                return Err(bad("an unsupported option in the ProxyCommand"));
            }
            w => {
                if dest.replace(w).is_some() {
                    return Err(bad("more than one destination in the ProxyCommand"));
                }
            }
        }
    }
    if !forward {
        return Err(bad("the ProxyCommand does not forward (-W)"));
    }
    let dest = dest.ok_or_else(|| bad("no destination in the ProxyCommand"))?;
    let (user, host) = dest
        .split_once('@')
        .ok_or_else(|| bad("no user in the ProxyCommand"))?;
    if user != expected_conn {
        return Err(bad("it belongs to another console connection"));
    }
    if !host.starts_with("instance-console.") || !is_host_text(host) {
        return Err(bad(
            "the console service host is not an instance-console host",
        ));
    }
    Ok((user.to_string(), host.to_string(), port))
}

fn bad_string(what: &str) -> anyhow::Error {
    anyhow!("unexpected console connection string: {what}")
}

/// Parse and strictly validate the serial console connection string.
///
/// Accepted shape (what the service returns):
/// `ssh -o ProxyCommand='ssh -W %h:%p -p 443 CONN@instance-console.REGION.HOST' INSTANCE`
/// where CONN must be EXPECTED_CONN, the connection this run created, and
/// INSTANCE must be EXPECTED_INSTANCE, the instance it was created for.
fn parse_connection_string(
    s: &str,
    expected_conn: &str,
    expected_instance: &str,
) -> Result<Console> {
    let bad = bad_string;
    let outer = split_words(s.trim()).map_err(bad)?;
    let mut it = outer.iter();
    if it.next().map(String::as_str) != Some("ssh") {
        return Err(bad("not an ssh command"));
    }
    let mut proxy: Option<&str> = None;
    let mut target: Option<&str> = None;
    while let Some(word) = it.next() {
        match word.as_str() {
            "-o" => {
                let opt = it.next().ok_or_else(|| bad("dangling -o"))?;
                let value = opt
                    .split_once('=')
                    .filter(|(k, _)| k.eq_ignore_ascii_case("ProxyCommand"))
                    .map(|(_, v)| v)
                    .ok_or_else(|| bad("an option other than ProxyCommand"))?;
                if proxy.replace(value).is_some() {
                    return Err(bad("more than one ProxyCommand"));
                }
            }
            w if w.starts_with('-') => return Err(bad("an unsupported ssh option")),
            w => {
                if target.replace(w).is_some() {
                    return Err(bad("more than one destination"));
                }
            }
        }
    }
    let proxy = proxy.ok_or_else(|| bad("no ProxyCommand (not a serial console)"))?;
    let target = target.ok_or_else(|| bad("no destination"))?;
    if !target.starts_with("ocid1.instance.") || !is_ocid_text(target) {
        return Err(bad("the destination is not an instance OCID"));
    }
    if target != expected_instance {
        return Err(bad("it is for another instance"));
    }

    let (proxy_user, proxy_host, proxy_port) = parse_proxy_command(proxy, expected_conn)?;
    Ok(Console {
        target: target.to_string(),
        proxy_user,
        proxy_host,
        proxy_port,
    })
}

/// The `ssh` arguments for CONSOLE: the identity is forced, and other keys of
/// the agent are ignored, for the connection and for its ProxyCommand alike.
fn ssh_args(console: &Console, ssh_bin: &str, key: &Path) -> Vec<OsString> {
    let key_q = shell_quote(&key.to_string_lossy());
    let port = console
        .proxy_port
        .map_or_else(String::new, |p| format!(" -p {p}"));
    let proxy = format!(
        "{} -i {key_q} -o IdentitiesOnly=yes -W %h:%p{port} {}@{}",
        shell_quote(ssh_bin),
        console.proxy_user,
        console.proxy_host
    );
    vec![
        "-i".into(),
        key.into(),
        "-o".into(),
        "IdentitiesOnly=yes".into(),
        "-o".into(),
        format!("ProxyCommand={proxy}").into(),
        console.target.clone().into(),
    ]
}

// ------------------------------------------------------------------ keys

fn home_dir(env: &impl Fn(&str) -> Option<OsString>) -> Result<PathBuf> {
    env("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("HOME is not set: give the identity with an absolute path"))
}

/// The SSH identity and the public key uploaded to OCI.
/// An agent-backed identity keeps a temporary public-key file alive, a
/// throwaway one the directory of its key pair.
struct ResolvedIdentity {
    key: PathBuf,
    pubkey: PathBuf,
    _public_file: Option<tempfile::NamedTempFile>,
    throwaway: Option<tempfile::TempDir>,
}

/// A directory of ours alone for a throwaway key: in `$XDG_RUNTIME_DIR`
/// (memory), else in the user's cache directory. Never the shared temporary
/// directory.
fn private_key_dir(env: &impl Fn(&str) -> Option<OsString>) -> Result<tempfile::TempDir> {
    let absolute = |var| env(var).map(PathBuf::from).filter(|p| p.is_absolute());
    let mut builder = tempfile::Builder::new();
    builder
        .prefix("console-oci-key-")
        .permissions(PermissionsExt::from_mode(0o700));
    if let Some(runtime) = absolute("XDG_RUNTIME_DIR")
        && let Ok(dir) = builder.tempdir_in(runtime)
    {
        return Ok(dir);
    }
    let cache = match absolute("XDG_CACHE_HOME") {
        Some(cache) => cache,
        None => home_dir(env)?.join(".cache"),
    };
    let base = cache.join("console");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&base)
        .and_then(|()| builder.tempdir_in(&base))
        .context("cannot create a private directory for a throwaway SSH key")
}

/// Make an RSA key pair that lives as long as the returned identity.
fn throwaway_identity(
    bits: u32,
    env: &impl Fn(&str) -> Option<OsString>,
) -> Result<ResolvedIdentity> {
    let dir = private_key_dir(env)?;
    let key = dir.path().join("id_rsa");
    let status = Command::new("ssh-keygen")
        .args(["-q", "-t", "rsa", "-N", "", "-b"])
        .arg(bits.to_string())
        .args(["-C", "console-throwaway", "-f"])
        .arg(&key)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("cannot run ssh-keygen to make a throwaway SSH key")?;
    if !status.success() {
        bail!("ssh-keygen could not make a throwaway SSH key ({status})");
    }
    Ok(ResolvedIdentity {
        pubkey: dir.path().join("id_rsa.pub"),
        key,
        _public_file: None,
        throwaway: Some(dir),
    })
}

fn resolve_identity(opts: &Options) -> Result<ResolvedIdentity> {
    resolve_identity_in(opts, |var| std::env::var_os(var))
}

fn resolve_identity_in(
    opts: &Options,
    env: impl Fn(&str) -> Option<OsString>,
) -> Result<ResolvedIdentity> {
    if let Some(command) = opts.identity_command.as_deref() {
        if opts.identity.is_some() {
            bail!("set either identity or identity_command");
        }
        let public = crate::endpoint::run_identity_command(command)?;
        // Write only the algorithm and base64 blob. A command accidentally
        // returning a password, a private key or diagnostic is rejected.
        let mut words = public.split_whitespace();
        let algorithm = words.next();
        let blob = words.next().filter(|blob| {
            blob.starts_with("AAAAB3NzaC1yc2E")
                && blob
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
        });
        let Some(blob) = blob.filter(|_| algorithm == Some("ssh-rsa")) else {
            bail!("identity_command must print an OpenSSH RSA public key");
        };
        let mut file = tempfile::Builder::new()
            .prefix("console-oci-identity-")
            .suffix(".pub")
            .tempfile()
            .context("cannot create a temporary file for the RSA public key")?;
        use std::io::Write;
        writeln!(file, "ssh-rsa {blob}")?;
        return Ok(ResolvedIdentity {
            key: file.path().to_path_buf(),
            pubkey: file.path().to_path_buf(),
            _public_file: Some(file),
            throwaway: None,
        });
    }
    let key = match opts.identity.as_deref() {
        Some(p) => match p.strip_prefix("~") {
            Ok(rest) => home_dir(&env)?.join(rest),
            Err(_) => p.to_path_buf(),
        },
        None => home_dir(&env)?.join(".ssh/id_rsa"),
    };
    let key = std::path::absolute(&key).unwrap_or(key);
    let mut pubkey = key.clone().into_os_string();
    pubkey.push(".pub");
    let pubkey = PathBuf::from(pubkey);
    // Only for the default key: a configured one that is missing is an error.
    // The user's `~/.ssh` is never written to.
    let missing = |p: &Path| matches!(p.try_exists(), Ok(false));
    if opts.identity.is_none() && (missing(&key) || missing(&pubkey)) {
        return throwaway_identity(opts.rsa_bits.unwrap_or(DEFAULT_RSA_BITS), &env);
    }
    let not_found = || {
        anyhow!(
            "SSH key {} (and its .pub) not found or unreadable; console connections \
             need an RSA key (use the identity option)",
            key.display()
        )
    };
    fs::File::open(&key).map_err(|_| not_found())?;
    let mut head = Vec::new();
    fs::File::open(&pubkey)
        .map_err(|_| not_found())?
        .take(16 * 1024)
        .read_to_end(&mut head)
        .map_err(|_| not_found())?;
    let head = String::from_utf8_lossy(&head);
    if head.split_whitespace().next() != Some("ssh-rsa") {
        bail!(
            "{} is not an RSA public key: console connections only accept RSA",
            pubkey.display()
        );
    }
    Ok(ResolvedIdentity {
        key,
        pubkey,
        _public_file: None,
        throwaway: None,
    })
}

// --------------------------------------------------------------- session

fn session(opts: &Options, ui: Option<SerialProgress<'_>>) -> Result<i32> {
    let report = ui.as_ref().map_or(&info as &dyn Fn(&str), |ui| ui.status);
    let poll = ui.as_ref().map(|ui| ui.poll);
    let setup_keys =
        std::cell::RefCell::new(ui.is_none().then(terminal::SetupKeys::start).flatten());
    let interrupt = || {
        check_signal()?;
        if let Some(keys) = &mut *setup_keys.borrow_mut() {
            keys.poll()?;
        }
        poll.map_or(Ok(()), |poll| poll())
    };

    if poll.is_some() {
        report("Resolving the OCI instance");
        interrupt()?;
    }
    let identity = resolve_identity(opts)?;
    if identity.throwaway.is_some() {
        report("No ~/.ssh/id_rsa key pair: using a throwaway RSA key");
    }
    let mut cli = OciCli::new(opts);
    cli.poll = &interrupt;
    let target = cli.resolve_instance(opts)?;
    interrupt()?;
    report(&format!("Connecting to {}", sanitize(opts.instance.trim())));
    report("Requesting a console connection · usually under a minute");
    // The helper owns cleanup even if setup is cancelled before creation.
    let mut owner = Supervisor::start(&cli, &target, &identity.pubkey, opts.keep)?;
    owner.quiet = poll.is_some();

    let mut handed_off = false;
    let result = (|| {
        let id = owner
            .wait_created_with(&interrupt, poll.map(|_| report))
            .context("no console connection")?;
        interrupt()?;
        let waiting = "Waiting for the connection to become active";
        if poll.is_some() {
            report(waiting);
        } else {
            crate::progress::waiting("oci: ", waiting);
        }
        let connstr = cli.wait_active_field(&id, "connection-string", &interrupt)?;
        interrupt()?;
        let console = parse_connection_string(&connstr, &id, &target.id)?;
        let ssh_bin = opts.ssh_bin.clone().unwrap_or_else(|| PathBuf::from("ssh"));
        let args = ssh_args(&console, &ssh_bin.to_string_lossy(), &identity.key);
        setup_keys.borrow_mut().take();
        handed_off = true;
        let mut command = Command::new(ssh_bin);
        command.args(args);
        match &ui {
            Some(ui) => (ui.run_terminal)(command),
            None => run_attached(command),
        }
    })();
    let interrupted = matches!(&result, Err(e) if e.downcast_ref::<Interrupted>().is_some());
    if ui.is_some_and(|ui| ui.detached_cleanup || !handed_off) {
        owner.finish_in_background(identity);
    } else {
        owner.finish(interrupted || !handed_off);
    }
    result
}

fn run_attached(command: Command) -> Result<i32> {
    crate::progress::ready();
    eprintln!("oci: serial console: Shift+Alt+Q quits, ~. disconnects");
    terminal::run(command)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    pub(super) const CONN: &str = "ocid1.instanceconsoleconnection.oc1.eu-frankfurt-1.own";
    pub(super) const FOREIGN: &str = "ocid1.instanceconsoleconnection.oc1.eu-frankfurt-1.foreign";
    pub(super) const INST: &str = "ocid1.instance.oc1.eu-frankfurt-1.inst";
    pub(super) const OTHER_INST: &str = "ocid1.instance.oc1.eu-frankfurt-1.other";
    pub(super) const COMP: &str = "ocid1.compartment.oc1..comp";
    pub(super) const HOST: &str = "instance-console.eu-frankfurt-1.oci.oraclecloud.com";

    fn good() -> String {
        format!("ssh -o ProxyCommand='ssh -W %h:%p -p 443 {CONN}@{HOST}' {INST}")
    }

    #[test]
    fn parses_the_documented_shape() {
        let c = parse_connection_string(&good(), CONN, INST).unwrap();
        assert_eq!(
            c,
            Console {
                target: INST.into(),
                proxy_user: CONN.into(),
                proxy_host: HOST.into(),
                proxy_port: Some(443),
            }
        );
        // Quoted as one word, and with a trailing newline
        let alt = format!("ssh -o \"ProxyCommand=ssh -W %h:%p -p 443 {CONN}@{HOST}\" {INST}\n");
        assert_eq!(parse_connection_string(&alt, CONN, INST).unwrap(), c);
    }

    #[test]
    fn rejects_anything_else() {
        let proxy = |inner: &str| format!("ssh -o ProxyCommand='{inner}' {INST}");
        let ok_inner = format!("ssh -W %h:%p -p 443 {CONN}@{HOST}");
        let cases = [
            // shell syntax
            format!("ssh -o ProxyCommand='ssh -W %h:%p -p 443 {CONN}@{HOST}'; id {INST}"),
            format!("ssh -o ProxyCommand='{ok_inner}; touch /tmp/x' {INST}"),
            format!("ssh -o ProxyCommand='{ok_inner}' $(id)"),
            format!("ssh -o ProxyCommand='{ok_inner}' `id`"),
            format!("ssh -o ProxyCommand=\"{ok_inner} $HOME\" {INST}"),
            format!("ssh -o ProxyCommand=\"{ok_inner} \\\" x\" {INST}"),
            format!("ssh -o ProxyCommand='{ok_inner}' {INST} | sh"),
            format!("ssh -o ProxyCommand='{ok_inner}' {INST} > /etc/x"),
            format!("ssh -o ProxyCommand='{ok_inner}'\n{INST}"),
            format!("ssh -o ProxyCommand='{ok_inner} {INST}"),
            // other options
            format!("ssh -o LocalCommand=id -o ProxyCommand='{ok_inner}' {INST}"),
            format!("ssh -o PermitLocalCommand=yes -o ProxyCommand='{ok_inner}' {INST}"),
            format!("ssh -F /tmp/evil -o ProxyCommand='{ok_inner}' {INST}"),
            format!("ssh -o ProxyCommand='{ok_inner}' -o ProxyCommand='{ok_inner}' {INST}"),
            // wrong destinations
            proxy(&format!("ssh -W %h:%p -p 443 {FOREIGN}@{HOST}")),
            proxy(&format!("ssh -W %h:%p -p 443 {CONN}@evil.example.com")),
            proxy(&format!("ssh -W %h:%p -p 443 {CONN}@instance-console.-x")),
            proxy(&format!("ssh -W %h:%p -p 0 {CONN}@{HOST}")),
            proxy(&format!("ssh -W %h:%p -p 99999 {CONN}@{HOST}")),
            proxy(&format!("ssh -W evil:22 -p 443 {CONN}@{HOST}")),
            proxy(&format!("ssh -p 443 {CONN}@{HOST}")),
            proxy(&format!("ssh -W %h:%p -o ProxyCommand=id {CONN}@{HOST}")),
            proxy(&format!("sh -W %h:%p -p 443 {CONN}@{HOST}")),
            format!("ssh -o ProxyCommand='{ok_inner}' {OTHER_INST}"),
            format!("ssh -o ProxyCommand='{ok_inner}' root@host"),
            format!("ssh -o ProxyCommand='{ok_inner}' -- {INST}"),
            format!("ssh -o ProxyCommand='{ok_inner}'"),
            format!("ssh {INST}"),
            // the graphical console is not supported
            format!("ssh -N -L localhost:5900:{INST}:5900 -o ProxyCommand='{ok_inner}' {INST}"),
            "sh -c id".to_string(),
            String::new(),
        ];
        for case in cases {
            let err = parse_connection_string(&case, CONN, INST)
                .unwrap_err()
                .to_string();
            assert!(
                !err.contains(CONN) && !err.contains(HOST),
                "error leaks the string: {err}"
            );
        }
    }

    #[test]
    fn rebuilt_command_is_quoted_and_forces_the_key() {
        let console = parse_connection_string(&good(), CONN, INST).unwrap();
        let args = ssh_args(&console, "/usr/bin/ssh", Path::new("/home/a b/id_rsa"));
        let args: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args[0], "-i");
        assert_eq!(args[1], "/home/a b/id_rsa");
        assert_eq!(args[2..4], ["-o", "IdentitiesOnly=yes"]);
        assert_eq!(
            args[5],
            format!(
                "ProxyCommand=/usr/bin/ssh -i '/home/a b/id_rsa' -o IdentitiesOnly=yes \
                 -W %h:%p -p 443 {CONN}@{HOST}"
            )
        );
        assert_eq!(args[6], INST);
        assert_eq!(args.len(), 7);
    }

    #[test]
    fn only_the_expected_instance_is_accepted() {
        let other = format!("ssh -o ProxyCommand='ssh -W %h:%p -p 443 {CONN}@{HOST}' {OTHER_INST}");
        let err = parse_connection_string(&other, CONN, INST)
            .unwrap_err()
            .to_string();
        assert!(err.contains("another instance"), "{err}");
        assert!(parse_connection_string(&other, CONN, OTHER_INST).is_ok());
    }

    #[test]
    fn sanitizing() {
        assert_eq!(sanitize("a\x1b[31mred\x07 b"), "a?[31mred? b");
        assert!(sanitize(&"word ".repeat(200)).chars().count() <= 303);

        // Only a code and a status make it out of the stderr of oci.
        let err = r#"ServiceError:
{"code": "NotAuthorizedOrNotFound", "message": "Authorization failed", "status": 404}"#;
        assert_eq!(describe_failure(err), "NotAuthorizedOrNotFound (HTTP 404)");
        let no_details = describe_failure("");
        assert!(no_details.starts_with("no details"));
        for raw in [
            "ERROR: Authorization: Bearer abc",
            "boom\n\n",
            "-----BEGIN RSA PRIVATE KEY-----",
            r#"{"message": "token=abc signature=x"}"#,
            r#"{"code": "bad code with spaces Bearer abc"}"#,
            r#"{"code": "x\u001b[31m"}"#,
        ] {
            assert_eq!(describe_failure(raw), no_details, "{raw}");
        }
        assert_eq!(
            describe_failure(r#"{"code": "Throttled", "message": "Bearer abc"}"#),
            "Throttled"
        );
    }

    #[test]
    fn helper_events() {
        assert_eq!(
            parse_event(&format!("id {CONN}")),
            Some(Event::Id(CONN.into()))
        );
        assert_eq!(parse_event("id ocid1.instance.x"), None);
        assert_eq!(parse_event("id ocid1.instanceconsoleconnection.x;id"), None);
        assert_eq!(parse_event("failed 3"), Some(Event::Failed(3)));
        assert_eq!(parse_event("delete-failed 1"), Some(Event::DeleteFailed(1)));
        assert_eq!(parse_event("deleted"), Some(Event::Deleted));
        assert_eq!(parse_event("kept"), Some(Event::Kept));
        assert_eq!(parse_event("waiting"), Some(Event::Waiting));
        assert_eq!(parse_event("closing"), Some(Event::Closing));
        assert_eq!(parse_event("whatever"), None);
    }

    // ------------------------------------------------ fake oci and ssh

    pub(super) struct Fixture {
        pub(super) dir: tempfile::TempDir,
        pub(super) opts: Options,
    }

    impl Fixture {
        pub(super) fn path(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        pub(super) fn write(&self, name: &str, content: &str) {
            fs::write(self.path(name), content).unwrap();
        }

        pub(super) fn log(&self) -> Vec<String> {
            fs::read_to_string(self.path("oci.log"))
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect()
        }

        pub(super) fn deletes(&self) -> Vec<String> {
            self.log()
                .into_iter()
                .filter(|l| l.contains("instance-console-connection delete"))
                .collect()
        }

        pub(super) fn lists(&self) -> Vec<String> {
            self.log()
                .into_iter()
                .filter(|l| l.contains("instance-console-connection list"))
                .collect()
        }

        pub(super) fn ssh_args(&self) -> Option<Vec<String>> {
            fs::read_to_string(self.path("ssh.args"))
                .ok()
                .map(|s| s.lines().map(str::to_string).collect())
        }
    }

    /// Wait up to 15 s for COND.
    pub(super) fn eventually(cond: impl Fn() -> bool) -> bool {
        let end = Instant::now() + Duration::from_secs(15);
        while Instant::now() < end {
            if cond() {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        cond()
    }

    fn write_exec(path: &Path, body: &str) {
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A sandbox with a fake `oci` and a fake `ssh` running SSH_BODY. The fake
    /// `oci` logs every call, and answers:
    /// * `compute instance list` from `instances.json`, `compute instance get`
    ///   with the compartment
    /// * `create` with the connection id, after `create_sleep` seconds, unless
    ///   `create_fail` (stderr, exit 1) or `create_out` (the stdout) exist
    /// * `get` from `conn.json`, `delete` with nothing
    /// * `list` only when it is filtered by the tag (else exit 97), with the
    ///   contents of `list_result`
    pub(super) fn fixture(connstr: &str, instances: Value, ssh_body: &str) -> Fixture {
        // Scripts are written while no other test spawns a process: a child
        // forked meanwhile would hold the file open ("text file busy").
        let _lock = RUN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().to_string_lossy().into_owned();
        let conn = serde_json::json!({"data": {
            "id": CONN, "lifecycle-state": "ACTIVE", "connection-string": connstr
        }});
        fs::write(dir.path().join("conn.json"), conn.to_string()).unwrap();
        fs::write(dir.path().join("instances.json"), instances.to_string()).unwrap();
        fs::write(dir.path().join("id_rsa"), "private").unwrap();
        fs::write(dir.path().join("id_rsa.pub"), "ssh-rsa AAAAB3 test@host\n").unwrap();
        write_exec(
            &dir.path().join("oci"),
            &format!(
                r#"#!/bin/sh
echo "$*" >> '{d}/oci.log'
echo "$OCI_SDK_APPEND_USER_AGENT" > '{d}/user_agent'
case "$*" in
  *"--compartment-id="*"instance-console-connection list"*) exit 96 ;;
  *"instance-console-connection list"*)
    case "$*" in *"join("*) cat '{d}/others' 2>/dev/null; exit 0 ;; esac
    case "$*" in *"--query"*"console"*) ;; *) exit 97 ;; esac
    if [ -f '{d}/list_result' ]; then cat '{d}/list_result'; fi
    exit 0 ;;
  *"instance-console-connection create"*)
    if [ -f '{d}/conflicts' ] && [ "$(cat '{d}/conflicts')" -gt 0 ]; then
      echo $(($(cat '{d}/conflicts') - 1)) > '{d}/conflicts'
      echo 'ServiceError: {{"code": "IncorrectState", "message": "Console connection for instance x already exists or has not been terminated.", "status": 409}}' >&2
      exit 1
    fi
    if [ -f '{d}/create_sleep' ]; then sleep "$(cat '{d}/create_sleep')"; fi
    if [ -f '{d}/hold_create' ]; then
      while [ ! -f '{d}/release_create' ]; do sleep 0.05; done
    fi
    touch '{d}/create_done'
    if [ -f '{d}/create_fail' ]; then cat '{d}/create_fail' >&2; exit 1; fi
    if [ -f '{d}/create_out' ]; then cat '{d}/create_out'; exit 0; fi
    echo '{CONN}' ;;
  *"instance-console-connection get"*) cat '{d}/conn.json' ;;
  *"instance-console-connection delete"*)
    case "$*" in
      *"--wait-for-state DELETED"*)
        if [ -f '{d}/delete_conflict_fail' ]; then
          cat '{d}/delete_conflict_fail' >&2
          exit 1
        fi ;;
    esac
    if [ -f '{d}/create_done' ]; then touch '{d}/after_create'; fi ;;
  *"compute instance list"*) cat '{d}/instances.json' ;;
  *"compute instance get"*) echo '{COMP}' ;;
  *) echo unexpected >&2; exit 98 ;;
esac
"#
            ),
        );
        write_exec(
            &dir.path().join("ssh"),
            &format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{d}/ssh.args'\n{ssh_body}\n"),
        );
        let opts = Options {
            instance: "web".into(),
            identity: Some(dir.path().join("id_rsa")),
            identity_command: None,
            rsa_bits: None,
            config_dir: Some(dir.path().join("no-oci-config")),
            oci_bin: Some(dir.path().join("oci")),
            ssh_bin: Some(dir.path().join("ssh")),
            ..Options::default()
        };
        Fixture { dir, opts }
    }

    pub(super) fn instances() -> Value {
        serde_json::json!({"data": [
            {"id": "ocid1.instance.oc1.eu-frankfurt-1.old", "display-name": "web",
             "lifecycle-state": "TERMINATED", "compartment-id": COMP},
            {"id": OTHER_INST, "display-name": "db",
             "lifecycle-state": "RUNNING", "compartment-id": COMP},
            {"id": INST, "display-name": "web", "lifecycle-state": "RUNNING",
             "compartment-id": COMP},
        ]})
    }

    /// The nonce of the tag, from the create call in LOG.
    fn nonce_of(log: &[String]) -> String {
        let create = log
            .iter()
            .find(|l| l.contains("instance-console-connection create"))
            .expect("no create call");
        let (_, rest) = create.split_once(r#"{"console":""#).unwrap();
        rest.split_once('"').unwrap().0.to_string()
    }

    #[test]
    fn console_requests_name_console_in_the_user_agent() {
        let fx = fixture(&good(), instances(), "exit 0");
        run_with_progress(&fx.opts, &|| Ok(()), &|_| (), &|| ()).unwrap();
        // The last call is the supervisor's: it deletes the connection.
        let agent = fs::read_to_string(fx.path("user_agent")).unwrap();
        assert!(agent.contains("console/"), "{agent}");
    }

    #[test]
    fn serial_setup_reports_progress_before_handing_off_to_ssh() {
        use std::cell::RefCell;

        let fx = fixture(&good(), instances(), "exit 7");
        fx.write("conflicts", "1");
        fx.write("others", "ocid1.instanceconsoleconnection.oc1..other\n");
        let status = RefCell::new(Vec::new());
        assert_eq!(
            run_with_progress(
                &fx.opts,
                &|| Ok(()),
                &|message| status.borrow_mut().push(message.to_owned()),
                &|| assert!(fx.ssh_args().is_none()),
            )
            .unwrap(),
            7,
        );
        let status = status.into_inner();
        assert_eq!(status.first().unwrap(), "Resolving the OCI instance");
        assert!(
            status
                .iter()
                .any(|step| step == "Closing the previous console connection")
        );
        assert_eq!(
            status.last().unwrap(),
            "Waiting for the connection to become active"
        );
        assert!(fx.ssh_args().is_some());
    }

    #[test]
    fn serial_setup_can_cancel_before_handing_off_to_ssh() {
        use std::cell::Cell;

        let fx = fixture(&good(), instances(), "exit 0");
        let waiting = Cell::new(false);
        let result = run_with_progress(
            &fx.opts,
            &|| {
                if waiting.get() {
                    bail!("cancelled by fixture");
                }
                Ok(())
            },
            &|message| waiting.set(message == "Waiting for the connection to become active"),
            &|| panic!("cancelled setup handed off to SSH"),
        );
        assert_eq!(result.unwrap_err().to_string(), "cancelled by fixture");
        assert!(fx.ssh_args().is_none());
        assert!(eventually(|| fx.deletes().len() == 1));
    }

    #[test]
    fn picker_cancel_returns_while_oci_is_still_creating_the_connection() {
        let fx = fixture(&good(), instances(), "exit 0");
        fx.write("hold_create", "");
        let started = Instant::now();
        let result = run_with_progress(
            &fx.opts,
            &|| {
                if fx
                    .log()
                    .iter()
                    .any(|line| line.contains("instance-console-connection create"))
                {
                    bail!("cancelled by fixture");
                }
                Ok(())
            },
            &|_| {},
            &|| panic!("cancelled setup handed off to SSH"),
        );
        let waited = started.elapsed();
        let still_creating = !fx.path("create_done").exists();
        fx.write("release_create", "");

        assert!(format!("{:#}", result.unwrap_err()).contains("cancelled by fixture"));
        assert!(still_creating);
        assert!(waited < CLEANUP_WAIT);
        assert!(eventually(|| fx.path("after_create").exists()));
    }

    #[test]
    fn serial_console_roundtrip() {
        let mut fx = fixture(&good(), instances(), "exit 7");
        fx.opts.profile = Some("work".into());
        fx.opts.config_file = Some("/cfg/config".into());
        fx.opts.cli_rc_file = Some("/cfg/rc".into());
        fx.opts.compartment_id = Some("ocid1.compartment.oc1..c".into());
        assert_eq!(run(&fx.opts).unwrap(), 7);

        let log = fx.log();
        assert_eq!(log.len(), 4, "{log:#?}");
        let global = "--config-file=/cfg/config --cli-rc-file=/cfg/rc --profile=work ";
        assert!(log.iter().all(|l| l.starts_with(global)), "{log:#?}");
        assert!(log[0].contains("compute instance list --display-name=web --all"));
        assert!(log[0].contains("--compartment-id=ocid1.compartment.oc1..c"));
        assert!(log[1].contains("instance-console-connection create"));
        assert!(log[1].contains(&format!("--instance-id={INST}")));
        assert!(log[1].contains(&format!(
            "--ssh-public-key-file={}",
            fx.path("id_rsa.pub").display()
        )));
        assert!(log[1].contains("--freeform-tags={\"console\":"));
        assert!(!log[1].contains("--wait-for-state"));
        assert!(log[2].contains(&format!(
            "instance-console-connection get --instance-console-connection-id={CONN}"
        )));
        // Only our own connection is deleted, and nothing is ever listed.
        assert_eq!(fx.deletes().len(), 1, "{log:#?}");
        assert!(
            fx.deletes()[0].contains(&format!("--instance-console-connection-id={CONN} --force"))
        );
        assert!(log.iter().all(|l| !l.contains(FOREIGN)));
        assert!(fx.lists().is_empty(), "{log:#?}");

        let key = fx.path("id_rsa");
        let ssh = fx.path("ssh");
        assert_eq!(
            fx.ssh_args().unwrap(),
            vec![
                "-i".to_string(),
                key.display().to_string(),
                "-o".into(),
                "IdentitiesOnly=yes".into(),
                "-o".into(),
                format!(
                    "ProxyCommand={} -i {} -o IdentitiesOnly=yes -W %h:%p -p 443 {CONN}@{HOST}",
                    shell_quote(&ssh.to_string_lossy()),
                    shell_quote(&key.to_string_lossy())
                ),
                INST.into(),
            ]
        );
    }

    #[test]
    fn default_config_files_come_from_the_config_dir() {
        let mut fx = fixture(&good(), instances(), "exit 0");
        let cfg = fx.path("cfg");
        fs::create_dir(&cfg).unwrap();
        fs::write(cfg.join("config"), "[DEFAULT]\n").unwrap();
        fs::write(cfg.join("cli_rc"), "[DEFAULT]\n").unwrap();
        fx.opts.config_dir = Some(cfg.clone());
        // Only the cli_rc is overridden explicitly.
        fx.opts.cli_rc_file = Some("/x/rc".into());
        assert_eq!(run(&fx.opts).unwrap(), 0);
        if std::env::var_os("OCI_CLI_CONFIG_FILE").is_none() {
            // The helper's calls get the same global options.
            for line in fx.log().iter() {
                assert!(
                    line.starts_with(&format!(
                        "--config-file={}/config --cli-rc-file=/x/rc ",
                        cfg.display()
                    )),
                    "{line}"
                );
            }
        }
    }

    #[test]
    fn keep_leaves_the_connection() {
        let mut fx = fixture(&good(), instances(), "exit 0");
        fx.opts.keep = true;
        assert_eq!(run(&fx.opts).unwrap(), 0);
        assert!(fx.deletes().is_empty());
    }

    #[test]
    fn an_ocid_looks_up_the_compartment_not_the_instance() {
        let mut fx = fixture(&good(), instances(), "exit 0");
        fx.opts.instance = INST.into();
        assert_eq!(run(&fx.opts).unwrap(), 0);
        let log = fx.log();
        assert!(log.iter().all(|l| !l.contains("compute instance list")));
        assert!(log.iter().any(|l| l.contains("compute instance get")));
        assert_eq!(fx.deletes().len(), 1);

        // Given on the command line, it is not looked up at all.
        fx.opts.compartment_id = Some(COMP.into());
        fs::remove_file(fx.path("oci.log")).unwrap();
        assert_eq!(run(&fx.opts).unwrap(), 0);
        assert!(
            fx.log().iter().all(
                |l| !l.contains("compute instance get") && !l.contains("compute instance list")
            )
        );
    }

    #[test]
    fn a_hostile_connection_string_is_refused_but_cleaned_up() {
        let evil = format!(
            "ssh -o ProxyCommand='ssh -W %h:%p -p 443 {CONN}@{HOST}; touch {{d}}/pwned' {INST}"
        );
        let fx = fixture(&evil, instances(), "exit 0");
        let evil = evil.replace("{d}", &fx.dir.path().to_string_lossy());
        fs::write(
            fx.path("conn.json"),
            serde_json::json!({"data": {"id": CONN, "lifecycle-state": "ACTIVE",
                "connection-string": evil}})
            .to_string(),
        )
        .unwrap();
        let err = run(&fx.opts).unwrap_err().to_string();
        assert!(
            err.contains("unexpected console connection string"),
            "{err}"
        );
        assert!(!err.contains("pwned"));
        assert!(fx.ssh_args().is_none(), "ssh must not run");
        assert!(!fx.path("pwned").exists());
        assert_eq!(fx.deletes().len(), 1, "our connection is still deleted");
    }

    #[test]
    fn another_connections_or_instances_string_is_refused() {
        for other in [
            format!("ssh -o ProxyCommand='ssh -W %h:%p -p 443 {FOREIGN}@{HOST}' {INST}"),
            format!("ssh -o ProxyCommand='ssh -W %h:%p -p 443 {CONN}@{HOST}' {OTHER_INST}"),
        ] {
            let fx = fixture(&other, instances(), "exit 0");
            let err = run(&fx.opts).unwrap_err().to_string();
            assert!(
                err.contains("unexpected console connection string"),
                "{err}"
            );
            assert!(fx.ssh_args().is_none());
            let deletes = fx.deletes();
            assert_eq!(deletes.len(), 1);
            assert!(deletes[0].contains(CONN) && !deletes[0].contains(FOREIGN));
        }
    }

    #[test]
    fn create_failure_shows_the_code_only_and_deletes_nothing() {
        let fx = fixture(&good(), instances(), "exit 0");
        let token = "T".repeat(80);
        fx.write(
            "create_fail",
            &format!(
                "ServiceError:\n{{\"code\": \"NotAuthenticated\", \"status\": 401, \
                 \"message\": \"Bearer {token}\"}}\n"
            ),
        );
        let err = format!("{:#}", run(&fx.opts).unwrap_err());
        assert!(err.contains("NotAuthenticated (HTTP 401)"), "{err}");
        assert!(!err.contains(&token) && !err.contains("Bearer"), "{err}");
        assert!(fx.deletes().is_empty());
        assert!(fx.ssh_args().is_none());
        // The helper looked for a connection that the request may have made:
        // only ours (by its tag), only in this instance.
        let nonce = nonce_of(&fx.log());
        let lists = fx.lists();
        assert_eq!(lists.len(), 1, "{lists:#?}");
        assert!(lists[0].contains(&format!("--instance-id={INST}")));
        assert!(lists[0].contains(&format!("--compartment-id={COMP}")));
        assert!(lists[0].contains(&format!("=='{nonce}'")), "{}", lists[0]);
    }

    #[test]
    fn a_lost_create_answer_does_not_leak_the_connection() {
        // The request may have gone through although oci failed, or printed
        // something unreadable: the connection is found again by its tag.
        for (fail, out) in [
            (Some("ServiceError:\n{\"code\": \"Timeout\"}\n"), None),
            (None, Some("{garbage")),
            (
                None,
                Some("ocid1.instanceconsoleconnection.x$(touch PWNED)"),
            ),
        ] {
            let fx = fixture(&good(), instances(), "exit 0");
            fx.write("list_result", &format!("{CONN}\n"));
            if let Some(f) = fail {
                fx.write("create_fail", f);
            }
            if let Some(o) = out {
                fx.write("create_out", o);
            }
            assert_eq!(run(&fx.opts).unwrap(), 0, "{:#?}", fx.log());
            let deletes = fx.deletes();
            assert_eq!(deletes.len(), 1, "{:#?}", fx.log());
            assert!(deletes[0].contains(CONN));
            assert_eq!(fx.lists().len(), 1);
            assert!(!fx.path("PWNED").exists());
        }
    }

    #[test]
    fn a_connection_that_is_still_closing_is_waited_for() {
        let fx = fixture(&good(), instances(), "exit 0");
        // The first request finds the previous connection still there.
        fx.write("conflicts", "1");
        assert_eq!(run(&fx.opts).unwrap(), 0, "{:#?}", fx.log());
        let creates = fx
            .log()
            .into_iter()
            .filter(|l| l.contains("instance-console-connection create"))
            .count();
        assert_eq!(creates, 2);
        assert!(
            fx.log()
                .iter()
                .all(|l| !l.contains("create") || l.contains("--no-retry"))
        );
        assert_eq!(fx.deletes().len(), 1);
    }

    #[test]
    fn other_connections_are_closed_to_make_room() {
        let fx = fixture(&good(), instances(), "exit 0");
        fx.write("conflicts", "1");
        let other = "ocid1.instanceconsoleconnection.oc1..other";
        fx.write("others", &format!("{other} not-an-ocid$(touch PWNED)\n"));
        let mut opts = fx.opts.clone();
        opts.keep_others = true;
        assert_eq!(run(&opts).unwrap(), 0, "{:#?}", fx.log());
        let deletes = fx.deletes();
        assert_eq!(deletes.len(), 2, "{deletes:#?}");
        assert!(deletes[0].contains(other), "the other one first");
        assert!(deletes[0].contains("--force --wait-for-state DELETED"));
        assert!(deletes[1].contains(CONN), "then ours, at the end");
        assert!(!fx.path("PWNED").exists());
    }

    #[test]
    fn conflict_delete_failure_is_reported_without_retrying_or_leaking_details() {
        let fx = fixture(&good(), instances(), "exit 0");
        fx.write("conflicts", "1");
        fx.write("others", "ocid1.instanceconsoleconnection.oc1..other\n");
        fx.write(
            "delete_conflict_fail",
            "ServiceError:\n{\"code\": \"NotAuthorizedOrNotFound\", \"status\": 404, \"message\": \"private-provider-detail\"}\n",
        );
        let err = format!("{:#}", run(&fx.opts).unwrap_err());
        assert!(err.contains("deleting the previous OCI console connection failed"));
        assert!(err.contains("NotAuthorizedOrNotFound (HTTP 404)"));
        assert!(!err.contains("private-provider-detail"));
        assert_eq!(
            fx.log()
                .iter()
                .filter(|line| line.contains("instance-console-connection create"))
                .count(),
            1
        );
        assert!(fx.ssh_args().is_none());
    }

    #[test]
    fn an_unusable_create_answer_is_not_acted_upon() {
        let fx = fixture(&good(), instances(), "exit 0");
        let bad = "ocid1.instanceconsoleconnection.x$(touch PWNED)";
        fx.write("create_out", bad);
        let err = format!("{:#}", run(&fx.opts).unwrap_err());
        assert!(err.contains("unexpected response"), "{err}");
        assert!(!err.contains("PWNED"));
        assert!(fx.deletes().is_empty(), "nothing to delete");
        assert!(!fx.path("PWNED").exists());
        assert!(fx.ssh_args().is_none());
    }

    #[test]
    fn instance_lookup_errors() {
        let fx = fixture(&good(), serde_json::json!({"data": []}), "exit 0");
        let err = run(&fx.opts).unwrap_err().to_string();
        assert!(err.contains("instance not found"), "{err}");

        let two = serde_json::json!({"data": [
            {"id": INST, "display-name": "web", "lifecycle-state": "RUNNING"},
            {"id": "ocid1.instance.oc1.eu-frankfurt-1.two", "display-name": "web",
             "lifecycle-state": "STOPPED"},
        ]});
        let fx = fixture(&good(), two, "exit 0");
        let err = run(&fx.opts).unwrap_err().to_string();
        assert!(err.contains("2 instances"), "{err}");
        assert!(fx.log().iter().all(|l| !l.contains("create")));

        let mut fx = fixture(&good(), instances(), "exit 0");
        fx.opts.instance = "ocid1.volume.oc1..x".into();
        assert!(run(&fx.opts).is_err());
        fx.opts.instance = "-oProxyCommand=x".into();
        assert!(run(&fx.opts).is_err());
        assert!(fx.log().is_empty());
    }

    #[test]
    fn identity_checks() {
        let mut fx = fixture(&good(), instances(), "exit 0");
        fs::write(fx.path("id_rsa.pub"), "ssh-ed25519 AAAA x\n").unwrap();
        let err = run(&fx.opts).unwrap_err().to_string();
        assert!(err.contains("RSA"), "{err}");
        fs::remove_file(fx.path("id_rsa.pub")).unwrap();
        let err = run(&fx.opts).unwrap_err().to_string();
        assert!(err.contains("not found"), "{err}");
        fx.opts.identity = Some(fx.path("nope"));
        assert!(run(&fx.opts).is_err());
        assert!(fx.log().is_empty(), "nothing is contacted without a key");
    }

    #[test]
    fn a_missing_default_key_is_replaced_by_a_throwaway_one() {
        let home = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let resolve = |runtime: Option<&Path>| {
            resolve_identity_in(&Options::default(), |var| match var {
                "HOME" => Some(home.path().into()),
                "XDG_RUNTIME_DIR" => runtime.map(Into::into),
                _ => None,
            })
            .unwrap()
        };
        let cache = home.path().join(".cache/console");
        // The runtime directory first; the cache one when it is not usable.
        let gone = runtime.path().join("gone");
        for (base, expected) in [
            (Some(runtime.path()), runtime.path()),
            (Some(gone.as_path()), cache.as_path()),
            (None, cache.as_path()),
        ] {
            let identity = resolve(base);
            let dir = identity.key.parent().unwrap().to_path_buf();
            assert_eq!(dir.parent().unwrap(), expected);
            for path in [&dir, &identity.key] {
                let mode = fs::metadata(path).unwrap().permissions().mode();
                assert_eq!(mode & 0o077, 0, "{}", path.display());
            }
            let public = fs::read_to_string(&identity.pubkey).unwrap();
            assert!(public.starts_with("ssh-rsa "), "{public}");
            drop(identity);
            assert!(!dir.exists());
        }
        assert!(!home.path().join(".ssh").exists());

        // An existing pair is used as it is.
        let ssh = home.path().join(".ssh");
        fs::create_dir(&ssh).unwrap();
        fs::write(ssh.join("id_rsa"), "key").unwrap();
        fs::write(ssh.join("id_rsa.pub"), "ssh-rsa AAAA x\n").unwrap();
        let identity = resolve(None);
        assert_eq!(identity.key, ssh.join("id_rsa"));
        assert!(identity.throwaway.is_none());
    }

    #[test]
    fn a_throwaway_key_has_the_configured_size() {
        let runtime = tempfile::tempdir().unwrap();
        for (rsa_bits, expected) in [(None, "4096 "), (Some(2048), "2048 ")] {
            let opts = Options {
                rsa_bits,
                ..Options::default()
            };
            let identity = resolve_identity_in(&opts, |var| {
                matches!(var, "HOME" | "XDG_RUNTIME_DIR").then(|| runtime.path().into())
            })
            .unwrap();
            let listed = Command::new("ssh-keygen")
                .arg("-lf")
                .arg(&identity.pubkey)
                .output()
                .unwrap();
            let listed = String::from_utf8_lossy(&listed.stdout);
            assert!(listed.starts_with(expected), "{listed}");
        }
    }

    #[test]
    fn command_identity_creates_only_a_temporary_public_key() {
        let mut opts = Options {
            identity_command: Some(
                "printf '%s\n' 'ssh-rsa AAAAB3NzaC1yc2EAAAADAQAB fixture'".into(),
            ),
            ..Options::default()
        };
        let identity = resolve_identity(&opts).unwrap();
        assert_eq!(identity.key, identity.pubkey);
        assert_eq!(
            fs::read_to_string(&identity.pubkey).unwrap(),
            "ssh-rsa AAAAB3NzaC1yc2EAAAADAQAB\n"
        );
        let path = identity.pubkey.clone();
        drop(identity);
        assert!(!path.exists());

        opts.identity_command = Some("printf '%s\n' fixture-marker".into());
        let error = resolve_identity(&opts).err().unwrap().to_string();
        assert!(error.contains("OpenSSH RSA public key"));
        assert!(!error.contains("fixture-marker"));
    }

    /// Raise SIGTERM for this process once READY exists and RUN is still
    /// going on (so that it is the handler of run() that gets it). Returns
    /// the flag to set when run() is over, and the thread.
    fn sigterm_when(
        ready: impl Fn() -> bool + Send + 'static,
    ) -> (Arc<AtomicBool>, thread::JoinHandle<Option<Instant>>) {
        let over = Arc::new(AtomicBool::new(false));
        let flag = over.clone();
        let waiter = thread::spawn(move || {
            // No deadline: run() first waits for the runs of other tests, which
            // can take long on a loaded builder.
            while !ready() && !flag.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(10));
            }
            if !flag.load(Ordering::SeqCst) && ready() {
                let sent = Instant::now();
                // SAFETY: signalling ourselves, while run() has its handler in.
                unsafe { libc::kill(libc::getpid(), libc::SIGTERM) };
                Some(sent)
            } else {
                None
            }
        });
        (over, waiter)
    }

    #[test]
    fn a_group_sigterm_stops_ssh_and_cleans_up() {
        let fx = fixture(
            &good(),
            instances(),
            "touch \"$(dirname \"$0\")/ready\"\nexec sleep 30",
        );
        let ready = fx.path("ready");
        let (over, waiter) = sigterm_when(move || ready.exists());
        let result = run(&fx.opts);
        let finished = Instant::now();
        over.store(true, Ordering::SeqCst);
        let interrupted = waiter
            .join()
            .unwrap()
            .expect("fixture did not send SIGTERM");
        assert_eq!(result.unwrap(), 128 + libc::SIGTERM);
        assert!(finished.duration_since(interrupted) < Duration::from_secs(15));
        let deletes = fx.deletes();
        assert_eq!(deletes.len(), 1, "{:#?}", fx.log());
        assert!(deletes[0].contains(CONN));
    }

    #[test]
    fn a_signal_during_the_create_request_still_deletes_the_connection() {
        let fx = fixture(&good(), instances(), "exit 0");
        fx.write("create_sleep", "2");
        let oci_log = fx.path("oci.log");
        let (over, waiter) = sigterm_when(move || {
            fs::read_to_string(&oci_log)
                .is_ok_and(|l| l.contains("instance-console-connection create"))
        });
        let result = run(&fx.opts);
        let finished = Instant::now();
        over.store(true, Ordering::SeqCst);
        let interrupted = waiter
            .join()
            .unwrap()
            .expect("fixture did not send SIGTERM");
        assert_eq!(result.unwrap(), 128 + libc::SIGTERM);
        assert!(fx.ssh_args().is_none());
        // The request ran to its end, and only then was the connection deleted.
        let log = fx.log();
        assert_eq!(fx.deletes().len(), 1, "{log:#?}");
        assert!(fx.deletes()[0].contains(CONN));
        assert!(fx.path("after_create").exists(), "{log:#?}");
        assert!(finished.duration_since(interrupted) < CLEANUP_WAIT + Duration::from_secs(5));
    }

    /// Spawn the helper without going through `run`.
    fn start_owner(fx: &Fixture, keep: bool) -> Supervisor {
        let _lock = RUN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let target = Target {
            id: INST.into(),
            compartment: Some(COMP.into()),
        };
        let mut opts = fx.opts.clone();
        opts.keep = keep;
        Supervisor::start(&OciCli::new(&opts), &target, &fx.path("id_rsa.pub"), keep).unwrap()
    }

    #[test]
    fn a_dead_owner_leaves_nothing_behind() {
        // What a SIGKILL of the whole process group does to us: the helper is
        // in a session of its own, our end of its pipe closes, and the create
        // request is still in flight.
        let fx = fixture(&good(), instances(), "exit 0");
        fx.write("create_sleep", "1");
        let owner = start_owner(&fx, false);
        assert_ne!(
            unsafe { libc::getsid(owner.child.id() as i32) },
            unsafe { libc::getsid(0) },
            "the helper must not share our session"
        );
        assert_ne!(unsafe { libc::getpgid(owner.child.id() as i32) }, unsafe {
            libc::getpgrp()
        });
        let log = fx.path("oci.log");
        assert!(eventually(|| {
            fs::read_to_string(&log).is_ok_and(|l| l.contains("instance-console-connection create"))
        }));
        drop(owner);
        assert!(eventually(|| fx.deletes().len() == 1), "{:#?}", fx.log());
        assert!(fx.deletes()[0].contains(CONN));
        // The call is logged before the fake CLI writes its completion marker.
        assert!(eventually(|| fx.path("after_create").exists()));
        assert!(fx.lists().is_empty(), "the id was known: no lookup");
    }

    #[test]
    fn a_dead_owner_with_a_lost_answer_is_found_by_its_tag() {
        let fx = fixture(&good(), instances(), "exit 0");
        fx.write("create_sleep", "1");
        fx.write("create_fail", "ServiceError:\n{\"code\": \"Timeout\"}\n");
        fx.write("list_result", &format!("{CONN}\n"));
        drop(start_owner(&fx, false));
        assert!(eventually(|| fx.deletes().len() == 1), "{:#?}", fx.log());
        assert!(fx.deletes()[0].contains(CONN));
        let nonce = nonce_of(&fx.log());
        assert!(fx.lists()[0].contains(&format!("=='{nonce}'")));
    }

    #[test]
    fn a_dead_owner_keeps_what_it_was_told_to_keep() {
        let fx = fixture(&good(), instances(), "exit 0");
        let mut owner = start_owner(&fx, true);
        assert_eq!(owner.wait_created().unwrap(), CONN);
        drop(owner);
        thread::sleep(Duration::from_millis(1500));
        assert!(fx.deletes().is_empty(), "{:#?}", fx.log());
    }

    #[test]
    fn a_finished_owner_deletes_once_and_reports() {
        let fx = fixture(&good(), instances(), "exit 0");
        let mut owner = start_owner(&fx, false);
        assert_eq!(owner.wait_created().unwrap(), CONN);
        assert!(fx.deletes().is_empty(), "nothing is deleted while in use");
        owner.finish(false);
        assert_eq!(fx.deletes().len(), 1);
        assert!(owner.reap(Duration::from_secs(5)));
    }

    #[test]
    fn timeouts_and_failures() {
        // The signal state is process-wide: hold the lock that keeps run()
        // out, and start from a clean state.
        let _lock = RUN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        SIGNAL.store(0, Ordering::SeqCst);
        let mut cmd = Command::new("sleep");
        cmd.arg("5");
        assert!(matches!(
            capture(cmd, Duration::from_millis(100), &|| Ok(())),
            Err(RunError::Timeout)
        ));
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo oops >&2; exit 3"]);
        match capture(cmd, Duration::from_secs(5), &|| Ok(())) {
            Err(RunError::Failed { code, stderr }) => {
                assert_eq!(code, Some(3));
                assert_eq!(stderr, "oops\n");
            }
            other => panic!("{other:?}"),
        }
    }
}
