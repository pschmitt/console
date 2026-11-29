//! Console lifecycle commands and sessions that run outside the terminal viewer.

use std::os::unix::process::ExitStatusExt;
use std::process::{Command, ExitStatus, Stdio};

use anyhow::{Context, Result, bail};
use console_core::config::{Console, Target, View};
use console_core::endpoint::Secret;
use zeroize::Zeroizing;

/// Whether RDP needs an interactive password before the viewer takes the terminal.
pub fn needs_password(console: &Console) -> bool {
    console
        .views
        .iter()
        .any(|view| matches!(&view.target, Target::Rdp(endpoint) if endpoint.password.is_none()))
}

pub fn prompt_for_password(console: &mut Console) -> Result<()> {
    prepare_password(console, || rpassword::prompt_password("RDP password: "))
}

fn prepare_password(
    console: &mut Console,
    read_password: impl FnOnce() -> std::io::Result<String>,
) -> Result<()> {
    if !needs_password(console) {
        return Ok(());
    }
    let password =
        Zeroizing::new(read_password().context("cannot read the RDP password from the terminal")?);
    if password.is_empty() {
        bail!("the RDP password is empty");
    }
    let secret = Secret::Value(password);
    for view in &mut console.views {
        if let Target::Rdp(endpoint) = &mut view.target
            && endpoint.password.is_none()
        {
            endpoint.password = Some(secret.clone());
        }
    }
    Ok(())
}

/// Run a view outside the built-in viewer and return its exit status.
pub fn external(console: &Console, view: &View) -> Result<i32> {
    match &view.target {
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
        Target::Vnc(_) | Target::Rdp(_) => {
            bail!("{}: this console needs the built-in viewer", console.name)
        }
    }
}

fn exit_code(status: ExitStatus) -> i32 {
    status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .unwrap_or(1)
}

pub fn session(console: &Console, open: impl FnOnce() -> Result<i32>) -> Result<i32> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use console_core::config::Config;
    use std::path::Path;

    #[test]
    fn prompted_password_is_kept_out_of_debug_output_and_reused() {
        let config = Config::parse(
            "[consoles.desktop]\ntype = \"rdp\"\nhost = \"example.com\"\nusername = \"operator\"\n",
            Path::new("console.toml"),
        )
        .unwrap();
        let mut console = config.console("desktop").unwrap();
        assert!(needs_password(&console));
        prepare_password(&mut console, || Ok("fixture-marker".into())).unwrap();
        assert!(!needs_password(&console));
        assert!(!format!("{console:?}").contains("fixture-marker"));
        prepare_password(&mut console, || {
            panic!("prompted with an existing password")
        })
        .unwrap();
    }
}
