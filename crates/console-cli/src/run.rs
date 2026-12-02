//! Console lifecycle commands and sessions that run outside the terminal viewer.

use std::io::IsTerminal;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};

use anyhow::{Context, Result, bail};
use console_core::config::{Console, Target, View};
use console_core::endpoint::{Secret, VncSource};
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

/// Unlock a directly configured rbw credential source, with the caller
/// deciding how to give the terminal back to pinentry if it is needed.
pub fn unlock_view(view: &View, prompt: impl FnMut(&Path) -> Result<()>) -> Result<()> {
    let (password, identity) = match &view.target {
        Target::Vnc(endpoint) | Target::Rdp(endpoint) => {
            let password = match &endpoint.password {
                Some(Secret::Command(command)) => Some(command.as_str()),
                _ => None,
            };
            let identity = match &endpoint.source {
                VncSource::Oci(oci) => oci.identity_command.as_deref(),
                _ => None,
            };
            (password, identity)
        }
        Target::OciSerial(oci) => (None, oci.identity_command.as_deref()),
        _ => (None, None),
    };
    let mut prompt = prompt;
    for command in [password, identity].into_iter().flatten() {
        if let Some(rbw) = rbw_command(command) {
            let status = Command::new(&rbw)
                .arg("unlocked")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .context("cannot check whether rbw is unlocked")?;
            if !status.success() {
                prompt(&rbw)?;
            }
        }
    }
    Ok(())
}

fn rbw_command(command: &str) -> Option<PathBuf> {
    let args = shlex::split(command)?;
    let program = PathBuf::from(args.first()?);
    (program.file_name().is_some_and(|name| name == "rbw")
        && args.get(1).is_some_and(|arg| arg == "get"))
    .then_some(program)
}

pub fn unlock_rbw(rbw: &Path) -> Result<()> {
    if !std::io::stdin().is_terminal() {
        bail!("rbw is locked; run rbw unlock in an interactive terminal first");
    }
    let status = Command::new(rbw)
        .arg("unlock")
        .status()
        .context("cannot run rbw unlock")?;
    if !status.success() {
        bail!("rbw unlock exited with status {}", exit_code(status));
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
            console_core::terminal::run_command(command)
                .with_context(|| format!("{}: console command", console.name))
        }
        Target::Ssh(ssh) => {
            if console.read_only {
                bail!(
                    "{}: an SSH session cannot be opened read-only",
                    console.name
                );
            }
            let cancel = std::sync::atomic::AtomicBool::new(false);
            let command = ssh.command(&cancel)?;
            console_core::terminal::run_process(command)
                .with_context(|| format!("{}: ssh", console.name))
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
        (Err(err), Err(cleanup)) if err.is::<console_core::terminal::Quit>() => Err(cleanup),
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
    fn direct_rbw_commands_prompt_only_when_locked() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let tools = dir.path().join("fake tools");
        std::fs::create_dir(&tools).unwrap();
        let binary = tools.join("rbw");
        std::fs::write(
            &binary,
            "#!/bin/sh\ncase $1 in\n  unlocked) test -f \"$0.state\" ;;\n  unlock) touch \"$0.state\" ;;\n  *) exit 2 ;;\nesac\n",
        )
        .unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        let config = Config::parse(
            &format!(
                "[consoles.desktop]\ntype = \"rdp\"\nhost = \"example.test\"\nusername = \"fixture\"\npassword_command = '\"{}\" get test'",
                binary.display()
            ),
            Path::new("console.toml"),
        )
        .unwrap();
        let console = config.console("desktop").unwrap();
        let view = console.view(None).unwrap();
        unlock_view(view, |rbw| {
            assert_eq!(rbw, binary);
            assert!(Command::new(rbw).arg("unlock").status()?.success());
            Ok(())
        })
        .unwrap();
        unlock_view(view, |_| panic!("already unlocked")).unwrap();
        assert!(rbw_command("env rbw get example").is_none());
        assert!(rbw_command("rbw sync").is_none());
    }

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
