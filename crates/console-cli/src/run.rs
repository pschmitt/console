//! Console lifecycle commands and sessions that run outside the terminal viewer.

use std::io::ErrorKind;
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, ExitStatus, Stdio};

use anyhow::{Context, Result, bail};
use console_core::config::{Console, Target, View};

/// Run a view outside the built-in viewer and return its exit status.
pub fn external(console: &Console, view: &View) -> Result<i32> {
    match &view.target {
        Target::Rdp(endpoint) => rdp(endpoint),
        Target::OpenstackSerial { console: os, mode } => {
            console_core::serial::run_openstack(os, *mode, console.read_only)
        }
        Target::OciSerial(opts) => {
            if console.read_only {
                bail!(
                    "{}: the OCI serial console cannot be opened read-only (it is an SSH session)",
                    console.name
                );
            }
            console_core::oci::run(opts)
        }
        Target::Command(command) => {
            if console.read_only {
                bail!(
                    "{}: a command console cannot be opened read-only",
                    console.name
                );
            }
            let status = std::process::Command::new("sh")
                .arg("-c")
                .arg(command)
                .status()
                .with_context(|| format!("{}: cannot run the console command", console.name))?;
            Ok(exit_code(status))
        }
        Target::Vnc(_) => bail!("{}: VNC needs the built-in viewer", console.name),
    }
}

fn exit_code(status: ExitStatus) -> i32 {
    status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .unwrap_or(1)
}

fn rdp(endpoint: &console_core::config::RdpEndpoint) -> Result<i32> {
    let host = if endpoint.host.contains(':') {
        format!("[{}]", endpoint.host)
    } else {
        endpoint.host.clone()
    };
    for client in ["xfreerdp", "xfreerdp3"] {
        let mut command = Command::new(client);
        command
            .arg(format!("/v:{host}:{}", endpoint.port))
            .arg("/from-stdin")
            .env_remove("CONSOLE_PASSWORD");
        if let Some(username) = &endpoint.username {
            command.arg(format!("/u:{username}"));
        }
        match command.status() {
            Ok(status) => return Ok(exit_code(status)),
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => return Err(err).context("cannot run FreeRDP"),
        }
    }
    bail!("FreeRDP is required for RDP (install xfreerdp or xfreerdp3)")
}

pub fn session(console: &Console, view: &View, open: impl FnOnce() -> Result<i32>) -> Result<i32> {
    if console.read_only && matches!(view.target, Target::Rdp(_)) {
        bail!("RDP cannot be opened read-only");
    }
    let result = match &console.start_command {
        Some(command) => run_hook("start_command", command),
        None => Ok(()),
    }
    .and_then(|()| open());
    let cleanup = match &console.stop_command {
        Some(command) => run_hook("stop_command", command),
        None => Ok(()),
    };
    match (result, cleanup) {
        (result, Ok(())) => result,
        (Ok(0), Err(err)) => Err(err),
        (Ok(code), Err(err)) => Err(err.context(format!("console exited with status {code}"))),
        (Err(err), Err(cleanup)) => Err(err.context(format!("{cleanup:#}"))),
    }
}

fn run_hook(field: &str, command: &str) -> Result<()> {
    let status = Command::new("sh")
        .arg("-c")
        .arg(command)
        .env_remove("CONSOLE_PASSWORD")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .with_context(|| format!("cannot run {field}"))?;
    if !status.success() {
        bail!("{field} exited with status {}", exit_code(status));
    }
    Ok(())
}
