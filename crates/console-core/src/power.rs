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
    /// IPMI only: cut the power, without asking the operating system.
    ForceOff,
    /// IPMI only: off and on again.
    Cycle,
    /// IPMI only: a hardware reset.
    Reset,
}

impl Action {
    /// What every provider can do.
    const BASIC: &[Self] = &[Self::On, Self::Off];
    /// What a BMC can do.
    const IPMI: &[Self] = &[
        Self::On,
        Self::Off,
        Self::ForceOff,
        Self::Cycle,
        Self::Reset,
    ];

    /// The name of its extra command.
    pub fn name(self) -> &'static str {
        match self {
            Self::On => "Power on",
            Self::Off => "Power off",
            Self::ForceOff => "Force off",
            Self::Cycle => "Power cycle",
            Self::Reset => "Reset",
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
    /// Carry the command out.
    pub fn run(&self) -> Result<()> {
        match &self.machine {
            Machine::OpenStack(console) => crate::openstack::power(&console.options(), self.action)
                .map_err(|error| anyhow!("{error}")),
            Machine::Oci(options) => crate::oci::power(options, self.action),
            Machine::Ipmi(ipmi) => ipmi.power(self.action),
        }
    }
}

/// The power commands of MACHINE, as extra commands.
pub fn commands(machine: &Machine) -> Vec<ExtraCommand> {
    let (provider, actions) = match machine {
        Machine::OpenStack(_) => ("openstack", Action::BASIC),
        Machine::Oci(_) => ("oci", Action::BASIC),
        Machine::Ipmi(_) => ("ipmitool", Action::IPMI),
    };
    actions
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
