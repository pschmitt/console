//! Power control of the machines behind OpenStack, OCI and IPMI consoles:
//! the extra commands every such console has unless `power_commands` is
//! `false`.

use anyhow::{Result, anyhow};

use crate::config::ExtraCommand;

/// What a power command does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    On,
    /// Gracefully: OpenStack `server stop`, OCI `SOFTSTOP`, IPMI soft-off.
    Off,
    /// Ask whether the machine is on.
    Status,
}

impl Action {
    pub const ALL: [Self; 3] = [Self::On, Self::Off, Self::Status];

    /// The name of its extra command.
    pub fn name(self) -> &'static str {
        match self {
            Self::On => "Power on",
            Self::Off => "Power off",
            Self::Status => "Power status",
        }
    }
}

/// The machine a power command controls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Machine {
    OpenStack(crate::endpoint::OpenStackConsole),
    Oci(crate::oci::Options),
    Ipmi(crate::ipmi::Ipmi),
}

/// A power command: run it with [`Power::run`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Power {
    pub machine: Machine,
    pub action: Action,
}

impl Power {
    /// Carry the command out. A status comes back as one short line of
    /// text; anything else the provider prints is dropped.
    pub fn run(&self) -> Result<Option<String>> {
        let answer = match &self.machine {
            Machine::OpenStack(console) => crate::openstack::power(&console.options(), self.action)
                .map_err(|error| anyhow!("{error}"))?,
            Machine::Oci(options) => crate::oci::power(options, self.action)?,
            Machine::Ipmi(ipmi) => ipmi.power(self.action)?,
        };
        Ok(answer.map(|text| status_line(&text)))
    }
}

/// The power commands of MACHINE, as extra commands.
pub fn commands(machine: &Machine) -> Vec<ExtraCommand> {
    let provider = match machine {
        Machine::OpenStack(_) => "openstack",
        Machine::Oci(_) => "oci",
        Machine::Ipmi(_) => "ipmitool",
    };
    Action::ALL
        .iter()
        .map(|&action| ExtraCommand {
            name: action.name().to_string(),
            command: format!("({provider}, built in)"),
            key: None,
            power: Some(Power {
                machine: machine.clone(),
                action,
            }),
        })
        .collect()
}

/// The first line of TEXT, if it is short and printable; a placeholder
/// otherwise.
fn status_line(text: &str) -> String {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty());
    match line {
        Some(line) if line.len() <= 80 && !line.chars().any(char::is_control) => line.to_string(),
        _ => "no answer".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_status_is_one_short_line() {
        assert_eq!(status_line("\n  SHUTOFF \n"), "SHUTOFF");
        assert_eq!(status_line("Chassis Power is on\n"), "Chassis Power is on");
        assert_eq!(status_line(""), "no answer");
        assert_eq!(status_line(&"x".repeat(200)), "no answer");
    }
}
