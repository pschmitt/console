//! IPMI consoles through `ipmitool`: Serial over LAN as the text view, and
//! chassis power control.
//!
//! The password reaches `ipmitool` in `IPMI_PASSWORD` (`-E`), never on its
//! command line.

use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};

use crate::endpoint::Secret;
use crate::power::Action;

/// The RMCP port.
pub const PORT: u16 = 623;

/// Where `ipmitool -E` reads the password.
pub const PASSWORD_ENV: &str = "IPMI_PASSWORD";

/// The IPMI interface `ipmitool` speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interface {
    /// IPMI 1.5.
    Lan,
    /// IPMI 2.0 (RMCP+), which Serial over LAN needs on most BMCs.
    Lanplus,
}

impl Interface {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lan => "lan",
            Self::Lanplus => "lanplus",
        }
    }
}

impl std::str::FromStr for Interface {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        Ok(match s {
            "lan" => Self::Lan,
            "lanplus" => Self::Lanplus,
            _ => bail!("interface must be lan or lanplus"),
        })
    }
}

/// A BMC and how to log in to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ipmi {
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: Secret,
    pub interface: Interface,
    /// `ipmitool -C`: the RMCP+ cipher suite (lanplus only).
    pub cipher_suite: Option<u8>,
}

impl Ipmi {
    /// The arguments of `ipmitool` that reach the BMC, followed by ARGS.
    pub fn args(&self, args: &[&str]) -> Vec<String> {
        let mut out = vec![
            "-I".to_string(),
            self.interface.as_str().into(),
            "-H".into(),
            self.host.clone(),
            "-p".into(),
            self.port.to_string(),
        ];
        if let Some(suite) = self.cipher_suite {
            out.push("-C".into());
            out.push(suite.to_string());
        }
        if let Some(user) = &self.username {
            out.push("-U".into());
            out.push(user.clone());
        }
        out.push("-E".into());
        out.extend(args.iter().map(|arg| (*arg).to_string()));
        out
    }

    /// `ipmitool ARGS`, with the password read and put in its environment.
    pub fn command(&self, args: &[&str]) -> Result<Command> {
        let password = self.password.read()?;
        let mut command = Command::new("ipmitool");
        command
            .args(self.args(args))
            .env(PASSWORD_ENV, password.as_str());
        Ok(command)
    }

    /// The Serial over LAN session. A session left open (by another client,
    /// or one that was cut off) is closed first: the BMC allows only one.
    pub fn sol(&self) -> Result<Command> {
        let mut deactivate = self.command(&["sol", "deactivate"])?;
        deactivate
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // It fails when there is no session to close; that is fine.
        let _ = deactivate.status();
        self.command(&["sol", "activate"])
    }

    /// Switch the machine on or off (gracefully: an ACPI soft-off).
    pub fn power(&self, action: Action) -> Result<()> {
        let argument = match action {
            Action::On => "on",
            Action::Off => "soft",
        };
        let status = self
            .command(&["chassis", "power", argument])?
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .context("cannot run ipmitool")?;
        if !status.success() {
            bail!(
                "ipmitool chassis power {argument} failed (exit {})",
                status
                    .code()
                    .map_or_else(|| "killed".into(), |c| c.to_string())
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_password_stays_off_the_command_line() {
        let bmc = Ipmi {
            host: "bmc.example.com".into(),
            port: PORT,
            username: Some("ADMIN".into()),
            password: Secret::Value(zeroize::Zeroizing::new("hunter2".into())),
            interface: Interface::Lanplus,
            cipher_suite: None,
        };
        assert_eq!(
            bmc.args(&["sol", "activate"]).join(" "),
            "-I lanplus -H bmc.example.com -p 623 -U ADMIN -E sol activate"
        );
        let command = bmc.command(&["sol", "activate"]).unwrap();
        assert!(command.get_args().all(|arg| arg != "hunter2"));
        assert!(
            command
                .get_envs()
                .any(|(k, v)| k == PASSWORD_ENV && v.is_some_and(|v| v == "hunter2"))
        );
    }

    #[test]
    fn a_cipher_suite_is_passed_on() {
        let bmc = Ipmi {
            host: "192.0.2.10".into(),
            port: PORT,
            username: None,
            password: Secret::Value(zeroize::Zeroizing::new("hunter2".into())),
            interface: Interface::Lanplus,
            cipher_suite: Some(3),
        };
        assert_eq!(
            bmc.args(&["chassis", "power", "on"]).join(" "),
            "-I lanplus -H 192.0.2.10 -p 623 -C 3 -E chassis power on"
        );
    }
}
