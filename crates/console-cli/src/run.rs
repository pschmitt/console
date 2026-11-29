//! Text consoles, which take over the terminal until they end.

use anyhow::{Context, Result, bail};
use console_core::config::{Console, Target, View};

/// Run a text view on this terminal; its exit status.
pub fn text(console: &Console, view: &View) -> Result<i32> {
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
            use std::os::unix::process::ExitStatusExt;
            Ok(status
                .code()
                .or_else(|| status.signal().map(|s| 128 + s))
                .unwrap_or(1))
        }
        Target::Vnc(_) => bail!("{}: a graphical view is not a text console", console.name),
    }
}
