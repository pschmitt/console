//! The console configuration: named consoles and how to reach them.
//!
//! ```toml
//! [defaults]
//! keymap = "de"
//!
//! [consoles.web-1]
//! type = "openstack"
//! cloud = "prod"
//!
//! [consoles.db-1]
//! type = "oci"
//! profile = "prod"
//! views = ["vnc", "serial"]
//!
//! [consoles.lab]
//! type = "vnc"
//! host = "127.0.0.1"
//! port = 5901
//! password_command = "rbw get lab-vnc"
//! ```
//!
//! Every entry has a `type`; the other settings depend on it. `[defaults]`
//! takes the same settings (except `type`) and applies to every entry that
//! does not set them itself. Passwords come from a file or a command, never
//! from the configuration itself. A file ending in `.json` is read as JSON
//! with the same structure.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::endpoint::{
    self, DirectVnc, OciConsole, OciSettings, OpenStackConsole, Secret, VncEndpoint, VncSource,
};
use crate::serial::LogMode;

/// Names the configuration file explicitly.
pub const CONFIG_ENV: &str = "CONSOLE_CONFIG";

/// The system-wide configuration, read before the user's.
pub const SYSTEM_CONFIG: &str = "/etc/console/config.toml";

/// A configuration file is small; refuse anything larger.
const MAX_CONFIG: u64 = 4 << 20;

/// The kinds of console.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// A host and port that speak RFB.
    Vnc,
    /// A Remote Desktop Protocol server.
    Rdp,
    /// A PiKVM video and HID session.
    Pikvm,
    /// An OpenStack server: its serial console, console log or noVNC console.
    Openstack,
    /// An OCI instance: its serial console or its graphical console.
    Oci,
    /// Any command that runs on the terminal (`ipmitool sol activate`, `virsh
    /// console`, `picocom`).
    Command,
    /// An SSH session.
    Ssh,
    /// A BMC: Serial over LAN and power control through `ipmitool`.
    Ipmi,
    /// An Android device's screen, through the adb server and scrcpy.
    #[serde(alias = "adb")]
    Scrcpy,
}

impl Kind {
    pub const ALL: [Self; 9] = [
        Self::Vnc,
        Self::Rdp,
        Self::Pikvm,
        Self::Openstack,
        Self::Oci,
        Self::Command,
        Self::Ssh,
        Self::Ipmi,
        Self::Scrcpy,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Vnc => "vnc",
            Self::Rdp => "rdp",
            Self::Pikvm => "pikvm",
            Self::Openstack => "openstack",
            Self::Oci => "oci",
            Self::Command => "command",
            Self::Ssh => "ssh",
            Self::Ipmi => "ipmi",
            Self::Scrcpy => "scrcpy",
        }
    }

    fn default_views(self) -> &'static [ViewKind] {
        match self {
            Self::Vnc | Self::Pikvm | Self::Scrcpy => &[ViewKind::Vnc],
            Self::Rdp => &[ViewKind::Rdp],
            Self::Openstack => &[ViewKind::Auto, ViewKind::Vnc],
            Self::Oci => &[ViewKind::Serial, ViewKind::Vnc],
            Self::Command => &[ViewKind::Serial],
            Self::Ipmi => &[ViewKind::Serial, ViewKind::Vnc],
            Self::Ssh => &[ViewKind::Ssh],
        }
    }

    /// The views a console of this type can have. Every one can have an
    /// `ssh` view.
    pub fn views(self) -> &'static [ViewKind] {
        match self {
            Self::Vnc | Self::Pikvm | Self::Scrcpy => &[ViewKind::Vnc, ViewKind::Ssh],
            Self::Rdp => &[ViewKind::Rdp, ViewKind::Ssh],
            Self::Openstack => &[
                ViewKind::Auto,
                ViewKind::Serial,
                ViewKind::Log,
                ViewKind::Vnc,
                ViewKind::Ssh,
            ],
            Self::Oci => &[ViewKind::Serial, ViewKind::Vnc, ViewKind::Ssh],
            Self::Command => &[ViewKind::Serial, ViewKind::Ssh],
            Self::Ipmi => &[ViewKind::Serial, ViewKind::Vnc, ViewKind::Ssh],
            Self::Ssh => &[ViewKind::Ssh],
        }
    }
}

impl std::str::FromStr for Kind {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        Ok(match s {
            "vnc" => Self::Vnc,
            "rdp" => Self::Rdp,
            "pikvm" => Self::Pikvm,
            "openstack" => Self::Openstack,
            "oci" => Self::Oci,
            "command" => Self::Command,
            "ssh" => Self::Ssh,
            "ipmi" => Self::Ipmi,
            "scrcpy" | "adb" => Self::Scrcpy,
            _ => bail!(
                "unknown console type \"{s}\": use vnc, rdp, pikvm, openstack, oci, command, ssh, ipmi or scrcpy"
            ),
        })
    }
}

/// What a view of a console shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ViewKind {
    /// The graphical console.
    Vnc,
    /// A Remote Desktop Protocol server.
    Rdp,
    /// The serial console (for a command: its terminal).
    Serial,
    /// OpenStack's console log, polled.
    Log,
    /// OpenStack's serial console, else its console log.
    Auto,
    /// An SSH session to the host.
    Ssh,
}

impl ViewKind {
    pub const ALL: [Self; 6] = [
        Self::Vnc,
        Self::Rdp,
        Self::Serial,
        Self::Log,
        Self::Auto,
        Self::Ssh,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Vnc => "vnc",
            Self::Rdp => "rdp",
            Self::Serial => "serial",
            Self::Log => "log",
            Self::Auto => "auto",
            Self::Ssh => "ssh",
        }
    }

    /// Shows pictures, not text.
    pub fn graphical(self) -> bool {
        matches!(self, Self::Vnc | Self::Rdp)
    }
}

impl std::str::FromStr for ViewKind {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        Ok(match s {
            "vnc" | "graphical" => Self::Vnc,
            "rdp" => Self::Rdp,
            "serial" => Self::Serial,
            "log" => Self::Log,
            "auto" => Self::Auto,
            "ssh" => Self::Ssh,
            _ => bail!("unknown view \"{s}\": use vnc, rdp, serial, log, auto or ssh"),
        })
    }
}

/// One entry of the configuration, as written. Settings that do not apply
/// to the entry's type are refused when it is resolved.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    #[serde(rename = "type")]
    pub kind: Option<Kind>,
    /// Shown in listings.
    pub description: Option<String>,
    /// The picker shows the consoles of a group under one heading.
    pub group: Option<String>,
    /// Anything else about the console, label by label (a role, an
    /// inventory link), in the order written: the picker shows it.
    #[serde(default, deserialize_with = "ordered_metadata")]
    pub metadata: Option<Vec<(String, String)>>,
    /// The views offered, the first one by default.
    pub views: Option<Vec<ViewKind>>,
    /// Never send keyboard or mouse input.
    pub read_only: Option<bool>,

    pub start_command: Option<String>,
    pub stop_command: Option<String>,
    /// Where to wait, after `start_command`, until something answers.
    pub wait_for: Option<String>,
    /// How many seconds to wait for it.
    pub wait_timeout: Option<u32>,
    /// More commands the picker offers for the console (power it on or
    /// off, for example).
    pub extra_commands: Option<Vec<ExtraCommand>>,
    /// Offer the built-in power commands (OpenStack, OCI, IPMI).
    pub power_commands: Option<bool>,

    // Direct VNC and RDP.
    pub host: Option<String>,
    pub port: Option<u32>,
    /// Accept a host that is not on loopback (RFB is not encrypted).
    pub allow_remote: Option<bool>,

    // PiKVM.
    pub url: Option<String>,
    pub tls_fingerprint: Option<String>,
    /// Check the certificate (PiKVM, a BMC's web KVM). `false` accepts any:
    /// the connection is still encrypted, but no longer authenticated.
    pub tls_verify: Option<bool>,
    pub switch_output: Option<String>,
    pub switch_input: Option<String>,

    // Credentials.
    pub username: Option<String>,
    pub password_file: Option<String>,
    pub password_command: Option<String>,

    // The graphical viewer.
    pub view_only: Option<bool>,
    pub quality: Option<u8>,
    pub compression: Option<u8>,
    pub resize_remote: Option<bool>,
    pub clipboard: Option<bool>,
    pub keymap: Option<String>,

    // OpenStack.
    pub server: Option<String>,
    pub cloud: Option<String>,
    pub clouds_file: Option<String>,
    pub ca_file: Option<String>,
    pub allow_insecure: Option<bool>,
    pub openstack_bin: Option<String>,
    pub project_id: Option<String>,

    // OCI.
    pub instance: Option<String>,
    pub identity: Option<String>,
    pub identity_command: Option<String>,
    pub rsa_bits: Option<u32>,
    pub config_file: Option<String>,
    pub cli_rc_file: Option<String>,
    pub profile: Option<String>,
    pub compartment_id: Option<String>,
    pub keep: Option<bool>,
    pub close_others: Option<bool>,

    // Command.
    pub command: Option<String>,

    // Android (scrcpy).
    /// The adb serial; the only attached device when not set.
    pub serial: Option<String>,
    /// `HOST:PORT` of the adb server (127.0.0.1:5037 by default).
    pub adb_server: Option<String>,
    /// The scrcpy server jar, which has to match `server_version`.
    pub server_jar: Option<String>,
    pub server_version: Option<String>,
    /// The longer side of the picture, in pixels (1024 by default).
    pub max_size: Option<u32>,
    /// Video bit rate, bits per second.
    pub bit_rate: Option<u32>,
    pub max_fps: Option<u32>,

    // IPMI.
    /// `lanplus` (IPMI 2.0, the default) or `lan`.
    pub interface: Option<String>,
    /// The RMCP+ cipher suite (`ipmitool -C`), for BMCs that refuse
    /// `ipmitool`'s default.
    pub cipher_suite: Option<u32>,

    /// The SSH session to the host: its `ssh` view.
    pub ssh: Option<crate::ssh::Settings>,

    /// Addresses discovery found for the host (not part of the file).
    #[serde(skip)]
    pub addresses: Option<crate::ssh::Addresses>,
}

/// Every setting, with the types that take it (`None`: all of them).
macro_rules! entry_fields {
    ($m:ident) => {
        $m! {
            description: None,
            group: None,
            metadata: None,
            views: None,
            read_only: None,
            start_command: None,
            stop_command: None,
            wait_for: None,
            wait_timeout: None,
            extra_commands: None,
            power_commands: Some(&[Kind::Openstack, Kind::Oci, Kind::Ipmi]),
            host: Some(&[Kind::Vnc, Kind::Rdp, Kind::Ssh, Kind::Ipmi]),
            port: Some(&[Kind::Vnc, Kind::Rdp, Kind::Ssh, Kind::Ipmi]),
            allow_remote: Some(&[Kind::Vnc]),
            url: Some(&[Kind::Pikvm]),
            tls_fingerprint: Some(&[Kind::Pikvm, Kind::Rdp, Kind::Ipmi]),
            tls_verify: Some(&[Kind::Pikvm, Kind::Ipmi]),
            switch_output: Some(&[Kind::Pikvm]),
            switch_input: Some(&[Kind::Pikvm]),
            username: Some(&[Kind::Rdp, Kind::Vnc, Kind::Openstack, Kind::Oci, Kind::Pikvm, Kind::Ssh, Kind::Ipmi]),
            password_file: Some(&[Kind::Rdp, Kind::Vnc, Kind::Openstack, Kind::Oci, Kind::Pikvm, Kind::Ipmi]),
            password_command: Some(&[Kind::Rdp, Kind::Vnc, Kind::Openstack, Kind::Oci, Kind::Pikvm, Kind::Ipmi]),
            view_only: Some(&[Kind::Rdp, Kind::Vnc, Kind::Openstack, Kind::Oci, Kind::Pikvm, Kind::Scrcpy]),
            quality: Some(&[Kind::Vnc, Kind::Openstack, Kind::Oci]),
            compression: Some(&[Kind::Vnc, Kind::Openstack, Kind::Oci]),
            clipboard: Some(&[Kind::Rdp, Kind::Scrcpy]),
            resize_remote: Some(&[Kind::Rdp, Kind::Vnc, Kind::Openstack, Kind::Oci]),
            keymap: Some(&[Kind::Rdp, Kind::Vnc, Kind::Openstack, Kind::Oci, Kind::Pikvm]),
            server: Some(&[Kind::Openstack]),
            cloud: Some(&[Kind::Openstack]),
            clouds_file: Some(&[Kind::Openstack]),
            ca_file: Some(&[Kind::Openstack, Kind::Pikvm, Kind::Rdp]),
            allow_insecure: Some(&[Kind::Openstack]),
            openstack_bin: Some(&[Kind::Openstack]),
            project_id: Some(&[Kind::Openstack]),
            instance: Some(&[Kind::Oci]),
            identity: Some(&[Kind::Oci, Kind::Ssh]),
            identity_command: Some(&[Kind::Oci]),
            rsa_bits: Some(&[Kind::Oci]),
            config_file: Some(&[Kind::Oci]),
            cli_rc_file: Some(&[Kind::Oci]),
            profile: Some(&[Kind::Oci]),
            compartment_id: Some(&[Kind::Oci]),
            keep: Some(&[Kind::Oci]),
            close_others: Some(&[Kind::Oci]),
            command: Some(&[Kind::Command]),
            serial: Some(&[Kind::Scrcpy]),
            adb_server: Some(&[Kind::Scrcpy]),
            server_jar: Some(&[Kind::Scrcpy]),
            server_version: Some(&[Kind::Scrcpy]),
            max_size: Some(&[Kind::Scrcpy]),
            bit_rate: Some(&[Kind::Scrcpy]),
            max_fps: Some(&[Kind::Scrcpy]),
            interface: Some(&[Kind::Ipmi]),
            cipher_suite: Some(&[Kind::Ipmi]),
        }
    };
}

impl Entry {
    /// Setting names accepted for KIND, or all settings when unknown.
    pub fn setting_names(kind: Option<Kind>) -> Vec<&'static str> {
        let mut names = Vec::new();
        macro_rules! add {
            ($($field:ident: $kinds:expr,)*) => {
                $(
                    let kinds: Option<&[Kind]> = $kinds;
                    if kind.is_none_or(|kind| kinds.is_none_or(|allowed| allowed.contains(&kind))) {
                        names.push(stringify!($field));
                    }
                )*
            };
        }
        entry_fields!(add);
        names.push("ssh");
        names
    }

    /// Fill what this entry leaves unset from DEFAULTS.
    pub fn with_defaults(mut self, defaults: &Entry) -> Self {
        macro_rules! fill {
            ($($field:ident: $kinds:expr,)*) => {
                $(
                    if self.$field.is_none() {
                        self.$field.clone_from(&defaults.$field);
                    }
                )*
            };
        }
        if self.kind.is_none() {
            self.kind = defaults.kind;
        }
        entry_fields!(fill);
        // A section of the defaults fills in the console's own, but gives no
        // console an ssh view by itself.
        if let (Some(ssh), Some(defaults)) = (&mut self.ssh, &defaults.ssh) {
            *ssh = ssh.clone().with_defaults(defaults);
        }
        if self.addresses.is_none() {
            self.addresses.clone_from(&defaults.addresses);
        }
        self
    }

    /// This entry laid over BASE, the same console or the same defaults:
    /// unlike [`Entry::with_defaults`], BASE's `[ssh]` section carries over
    /// when this entry has none.
    pub fn over(self, base: &Entry) -> Self {
        let own_ssh = self.ssh.is_some();
        let mut out = self.with_defaults(base);
        if !own_ssh {
            out.ssh.clone_from(&base.ssh);
        }
        out
    }

    /// Settings that do not apply to KIND. Defaults are not checked this way:
    /// they apply to whatever takes them.
    pub(crate) fn foreign_fields(&self, kind: Kind) -> Vec<&'static str> {
        let mut out = Vec::new();
        macro_rules! check {
            ($($field:ident: $kinds:expr,)*) => {
                $(
                    let kinds: Option<&[Kind]> = $kinds;
                    if self.$field.is_some() && kinds.is_some_and(|k| !k.contains(&kind)) {
                        out.push(stringify!($field));
                    }
                )*
            };
        }
        entry_fields!(check);
        out
    }

    /// Drop the settings that do not apply to KIND (for defaults).
    pub(crate) fn only_for(mut self, kind: Kind) -> Self {
        macro_rules! clear {
            ($($field:ident: $kinds:expr,)*) => {
                $(
                    let kinds: Option<&[Kind]> = $kinds;
                    if kinds.is_some_and(|k| !k.contains(&kind)) {
                        self.$field = None;
                    }
                )*
            };
        }
        entry_fields!(clear);
        self
    }

    /// Check the entry and turn it into the console it describes. NAME
    /// stands in for the server or instance when the entry does not name it.
    pub fn resolve(&self, name: &str, defaults: &Entry) -> Result<Console> {
        let kind = self.kind.context(
            "\"type\" is missing (vnc, rdp, pikvm, openstack, oci, command, ssh, ipmi or scrcpy)",
        )?;
        let foreign = self.foreign_fields(kind);
        if !foreign.is_empty() {
            bail!(
                "{} not valid for a console of type {}",
                foreign.join(", "),
                kind.as_str()
            );
        }
        let mut own = self.clone();
        if kind == Kind::Ssh && own.ssh.is_none() {
            // `[defaults.ssh]` applies to an ssh console without a section.
            own.ssh = Some(crate::ssh::Settings::default());
        }
        let e = own.with_defaults(&defaults.clone().only_for(kind));
        for (field, command) in [
            ("start_command", &e.start_command),
            ("stop_command", &e.stop_command),
        ] {
            if command
                .as_ref()
                .is_some_and(|command| command.trim().is_empty())
            {
                bail!("{field} must not be empty");
            }
        }
        let wait_for = match &e.wait_for {
            Some(target) => Some(WaitFor::parse(
                target,
                e.wait_timeout.unwrap_or(WaitFor::DEFAULT_TIMEOUT_SECS),
            )?),
            None if e.wait_timeout.is_some() => bail!("wait_timeout needs wait_for"),
            None => None,
        };
        let mut extra_commands =
            check_extra_commands(e.extra_commands.clone().unwrap_or_default())?;
        if e.power_commands != Some(false)
            && let Some(machine) = e.machine(kind, name)?
        {
            // A command of the console's own of the same name wins.
            for builtin in crate::power::commands(&machine) {
                if !extra_commands.iter().any(|c| c.name == builtin.name) {
                    extra_commands.push(builtin);
                }
            }
        }
        let read_only = e.read_only.unwrap_or(false);
        let views = match &e.views {
            Some(v) if v.is_empty() => bail!("views must not be empty"),
            Some(v) => v.clone(),
            None => {
                let mut views = kind.default_views().to_vec();
                // The web KVM needs a user; ipmitool does not.
                if kind == Kind::Ipmi && e.username.is_none() {
                    views.retain(|v| *v != ViewKind::Vnc);
                }
                if self.ssh.is_some() && !views.contains(&ViewKind::Ssh) {
                    views.push(ViewKind::Ssh);
                }
                views
            }
        };
        if let Some(bad) = views.iter().find(|v| !kind.views().contains(v)) {
            bail!(
                "a console of type {} has no {} view",
                kind.as_str(),
                bad.as_str()
            );
        }
        let mut out = Vec::new();
        for view in views {
            let target = match (kind, view) {
                (_, ViewKind::Ssh) => Target::Ssh(Box::new(e.ssh_target(kind, name)?)),
                (Kind::Rdp, _) => Target::Rdp(e.vnc_endpoint(kind, name, read_only)?),
                (Kind::Vnc | Kind::Pikvm | Kind::Scrcpy, _) => {
                    Target::Vnc(e.vnc_endpoint(kind, name, read_only)?)
                }
                (_, ViewKind::Vnc) => Target::Vnc(e.vnc_endpoint(kind, name, read_only)?),
                (Kind::Openstack, mode) => Target::OpenstackSerial {
                    console: e.openstack(name)?,
                    mode: match mode {
                        ViewKind::Serial => LogMode::Serial,
                        ViewKind::Log => LogMode::Log,
                        _ => LogMode::Auto,
                    },
                },
                (Kind::Oci, _) => Target::OciSerial(e.oci(name)?.options().oci),
                (Kind::Command, _) => {
                    let command = e.command.clone().context("command is missing")?;
                    if command.trim().is_empty() {
                        bail!("command must not be empty");
                    }
                    Target::Command(command)
                }
                (Kind::Ipmi, _) => Target::Ipmi(e.ipmi()?),
                (Kind::Ssh, _) => unreachable!("an ssh console has only the ssh view"),
            };
            out.push(View { kind: view, target });
        }
        Ok(Console {
            name: name.to_string(),
            kind,
            description: e.description.clone(),
            group: check_group(e.group.as_deref())?,
            metadata: check_metadata(e.metadata.clone().unwrap_or_default())?,
            read_only,
            start_command: e.start_command,
            stop_command: e.stop_command,
            wait_for,
            extra_commands,
            views: out,
        })
    }

    /// The machine the power commands of a console of KIND control.
    fn machine(&self, kind: Kind, name: &str) -> Result<Option<crate::power::Machine>> {
        use crate::power::Machine;
        Ok(match kind {
            Kind::Openstack => Some(Machine::OpenStack(self.openstack(name)?)),
            Kind::Oci => Some(Machine::Oci(self.oci(name)?.options().oci)),
            Kind::Ipmi => Some(Machine::Ipmi(self.ipmi()?)),
            _ => None,
        })
    }

    /// The BMC's web KVM: the same host, over HTTPS.
    fn bmc(&self) -> Result<crate::bmc::Options> {
        let host = self.host.clone().context("host (the BMC) is missing")?;
        if !endpoint::valid_host(&host) {
            bail!("host must be a host name or an IP address, not a URL");
        }
        let user = self
            .username
            .clone()
            .context("the vnc view of an ipmi console needs a username")?;
        if user.is_empty() || user.chars().any(char::is_control) {
            bail!("username must be a plain name");
        }
        let fingerprint = self
            .tls_fingerprint
            .as_deref()
            .map(|f| {
                crate::pikvm::parse_fingerprint(f).context(
                    "tls_fingerprint must be a SHA-256 fingerprint (64 hex digits, colons allowed)",
                )
            })
            .transpose()?;
        let trust = match (fingerprint, self.tls_verify) {
            (Some(_), Some(false)) => {
                bail!("tls_verify = false checks nothing: drop tls_fingerprint")
            }
            (Some(fp), _) => crate::bmc::Trust::Pinned(fp),
            (None, Some(false)) => crate::bmc::Trust::Insecure,
            (None, _) => crate::bmc::Trust::FirstUse,
        };
        Ok(crate::bmc::Options {
            host,
            port: 443,
            user,
            trust,
            known_bmcs: None,
        })
    }

    /// The device of a scrcpy console.
    fn scrcpy(&self) -> Result<crate::scrcpy::Options> {
        let number = |what: &str, v: Option<u32>| -> Result<Option<u16>> {
            v.map(|n| {
                u16::try_from(n)
                    .ok()
                    .filter(|n| *n != 0)
                    .with_context(|| format!("{what} must be between 1 and 65535"))
            })
            .transpose()
        };
        let mut options = crate::scrcpy::Options::new(self.serial.clone());
        if let Some(server) = &self.adb_server {
            options.adb_server.clone_from(server);
        }
        options.server_jar = self.server_jar.as_deref().map(|p| expand(p).into());
        options.server_version.clone_from(&self.server_version);
        options.max_size = number("max_size", self.max_size)?;
        options.max_fps = number("max_fps", self.max_fps)?;
        options.bit_rate = self.bit_rate;
        options.clipboard = self.clipboard.unwrap_or(false);
        options.validate()?;
        Ok(options)
    }

    pub fn ipmi(&self) -> Result<crate::ipmi::Ipmi> {
        let host = self.host.clone().context("host (the BMC) is missing")?;
        if !endpoint::valid_host(&host) {
            bail!("host must be a host name or an IP address, not a URL");
        }
        let port = match self.port {
            None => crate::ipmi::PORT,
            Some(n) => u16::try_from(n)
                .ok()
                .filter(|n| *n != 0)
                .context("port must be between 1 and 65535")?,
        };
        if let Some(user) = &self.username
            && (user.is_empty() || user.starts_with('-') || user.chars().any(char::is_control))
        {
            bail!("username must be a plain name");
        }
        let password = self
            .secret()?
            .context("an ipmi console needs password_file or password_command")?;
        let interface = self
            .interface
            .as_deref()
            .map_or(Ok(crate::ipmi::Interface::Lanplus), str::parse)?;
        let cipher_suite = match self.cipher_suite {
            None => None,
            Some(n) => Some(
                u8::try_from(n)
                    .ok()
                    .filter(|n| *n <= 17)
                    .context("cipher_suite must be between 0 and 17")?,
            ),
        };
        if cipher_suite.is_some() && interface != crate::ipmi::Interface::Lanplus {
            bail!("cipher_suite needs interface lanplus");
        }
        Ok(crate::ipmi::Ipmi {
            host,
            port,
            username: self.username.clone(),
            password,
            interface,
            cipher_suite,
        })
    }

    fn secret(&self) -> Result<Option<Secret>> {
        match (&self.password_file, &self.password_command) {
            (Some(_), Some(_)) => bail!("set password_file or password_command, not both"),
            (Some(f), None) => Ok(Some(Secret::File(endpoint::check_password_file(f)?))),
            (None, Some(c)) if c.trim().is_empty() => bail!("password_command must not be empty"),
            (None, Some(c)) => Ok(Some(Secret::Command(c.clone()))),
            (None, None) => Ok(None),
        }
    }

    fn openstack(&self, name: &str) -> Result<OpenStackConsole> {
        OpenStackConsole::from_parameters(
            self.server.clone().unwrap_or_else(|| name.to_string()),
            self.cloud.clone(),
            self.clouds_file.as_deref().map(expand),
            self.ca_file.as_deref().map(expand),
            self.allow_insecure.unwrap_or(false),
            self.openstack_bin.clone(),
        )?
        .with_project(self.project_id.clone())
    }

    fn oci(&self, name: &str) -> Result<OciConsole> {
        OciConsole::from_parameters(OciSettings {
            instance: self.instance.clone().unwrap_or_else(|| name.to_string()),
            identity: self.identity.clone(),
            identity_command: self.identity_command.clone(),
            rsa_bits: self.rsa_bits,
            config_file: self.config_file.as_deref().map(expand),
            cli_rc_file: self.cli_rc_file.as_deref().map(expand),
            profile: self.profile.clone(),
            compartment_id: self.compartment_id.clone(),
            keep: self.keep.unwrap_or(false),
            keep_others: self.close_others == Some(false),
        })
    }

    /// The SSH destination of a console of KIND. A console of type `ssh` may
    /// set `host`, `port`, `username` and `identity` outside its `ssh`
    /// section; a provider host is reached at its address by default.
    fn ssh_target(&self, kind: Kind, name: &str) -> Result<crate::ssh::SshTarget> {
        use crate::ssh::{PROVIDER_HOST, Provider, SshTarget};
        let mut settings = self.ssh.clone().unwrap_or_default();
        let (host, provider) = match kind {
            Kind::Ssh => {
                settings.port = settings.port.or(self.port);
                settings.user = settings.user.or_else(|| self.username.clone());
                settings.identity = settings.identity.or_else(|| self.identity.clone());
                (self.host.clone(), None)
            }
            Kind::Openstack => (
                Some(PROVIDER_HOST.to_string()),
                Some(Provider::OpenStack(self.openstack(name)?)),
            ),
            Kind::Oci => (
                Some(PROVIDER_HOST.to_string()),
                Some(Provider::Oci(self.oci(name)?.options().oci)),
            ),
            Kind::Vnc | Kind::Rdp => (self.host.clone(), None),
            Kind::Pikvm => (
                self.url
                    .as_deref()
                    .and_then(|u| url::Url::parse(u).ok())
                    .and_then(|u| u.host_str().map(str::to_string)),
                None,
            ),
            // The host of an IPMI console is its BMC, not the machine.
            Kind::Command | Kind::Ipmi | Kind::Scrcpy => (None, None),
        };
        SshTarget::new(
            name,
            &settings,
            host,
            self.addresses.clone().unwrap_or_default(),
            provider,
        )
        .context("ssh")
    }

    fn rdp_endpoint(&self) -> Result<RdpEndpoint> {
        let host = self.host.clone().context("host is missing")?;
        if !endpoint::valid_host(&host) {
            bail!("host must be a host name or an IP address, not a URL");
        }
        let port = match self.port {
            None => 3389,
            Some(n) => u16::try_from(n)
                .ok()
                .filter(|n| *n != 0)
                .context("port must be between 1 and 65535")?,
        };
        let (fingerprint, ca_file) = tls_settings(
            self.tls_fingerprint.as_deref(),
            self.ca_file.as_deref().map(expand),
        )?;
        Ok(RdpEndpoint {
            host,
            port,
            fingerprint,
            ca_file,
            clipboard: self.clipboard.unwrap_or(false),
        })
    }

    fn vnc_endpoint(&self, kind: Kind, name: &str, read_only: bool) -> Result<VncEndpoint> {
        endpoint::check_vnc_numbers(self.quality, self.compression)?;
        let password = self.secret()?;
        let source = match kind {
            Kind::Vnc => {
                let host = self
                    .host
                    .clone()
                    .unwrap_or_else(|| std::net::Ipv4Addr::LOCALHOST.to_string());
                if !endpoint::valid_host(&host) {
                    bail!("host must be a host name or an IP address, not a URL");
                }
                let port = match self.port {
                    None => endpoint::VNC_PORT,
                    Some(n) => u16::try_from(n)
                        .ok()
                        .filter(|n| *n != 0)
                        .context("port must be between 1 and 65535")?,
                };
                let direct = DirectVnc {
                    host,
                    port,
                    allow_remote: self.allow_remote.unwrap_or(false),
                };
                if !direct.is_local() && !direct.allow_remote {
                    bail!(
                        "VNC is not encrypted: the host must be a loopback address (reach a remote desktop through an SSH tunnel), or set allow_remote to accept an unencrypted connection"
                    );
                }
                VncSource::Direct(direct)
            }
            Kind::Pikvm => {
                if password.is_none() {
                    bail!("a PiKVM needs password_file or password_command");
                }
                let mut options = pikvm_options(
                    self.url.as_deref().context("url is missing")?,
                    self.username.clone(),
                    self.tls_fingerprint.clone(),
                    self.ca_file.as_deref().map(expand),
                    self.switch_output.clone(),
                    self.switch_input.clone(),
                )?;
                if self.tls_verify == Some(false) {
                    if options.fingerprint.is_some() || options.ca_file.is_some() {
                        bail!(
                            "tls_verify = false checks nothing: drop tls_fingerprint and ca_file"
                        );
                    }
                    options.insecure = true;
                }
                VncSource::PiKvm(options)
            }
            Kind::Openstack => VncSource::OpenStack(self.openstack(name)?),
            Kind::Oci => VncSource::Oci(self.oci(name)?),
            Kind::Rdp => {
                if self
                    .username
                    .as_deref()
                    .is_none_or(|name| name.trim().is_empty())
                {
                    bail!("an RDP console needs a username");
                }
                VncSource::Rdp(self.rdp_endpoint()?)
            }
            Kind::Scrcpy => VncSource::Scrcpy(self.scrcpy()?),
            Kind::Command => bail!("a command console has no graphical view"),
            Kind::Ssh => bail!("an ssh console has no graphical view"),
            Kind::Ipmi => {
                if password.is_none() {
                    bail!("an ipmi console needs password_file or password_command");
                }
                VncSource::Bmc(self.bmc()?)
            }
        };
        Ok(VncEndpoint {
            source,
            password,
            username: self.username.clone(),
            view_only: self.view_only.unwrap_or(false) || read_only,
            read_only,
            quality: self.quality,
            compression: self.compression,
            resize_remote: self.resize_remote.unwrap_or(false),
            keymap: endpoint::check_keymap(self.keymap.as_deref())?,
        })
    }
}

/// Check the `extra_commands` of a console: each has a name and a command,
/// and no two share a name or a key.
fn check_extra_commands(commands: Vec<ExtraCommand>) -> Result<Vec<ExtraCommand>> {
    let mut names = std::collections::BTreeSet::new();
    let mut keys = std::collections::BTreeSet::new();
    for command in &commands {
        let name = command.name.trim();
        if name.is_empty() {
            bail!("extra_commands: name must not be empty");
        }
        if name.chars().any(char::is_control) {
            bail!("extra_commands: name must not contain control characters");
        }
        if !names.insert(name) {
            bail!("extra_commands: two commands are called \"{name}\"");
        }
        if command.command.trim().is_empty() {
            bail!("extra_commands: the command of \"{name}\" must not be empty");
        }
        if let Some(key) = &command.key {
            if key.trim().is_empty() {
                bail!("extra_commands: the key of \"{name}\" must not be empty");
            }
            if !keys.insert(key.as_str()) {
                bail!("extra_commands: two commands use the key {key}");
            }
        }
    }
    Ok(commands)
}

/// A table, in the order written, its values as text: strings, numbers,
/// booleans, dates, and lists of those (joined with ", ").
fn ordered_metadata<'de, D>(deserializer: D) -> Result<Option<Vec<(String, String)>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    fn text(value: toml::Value) -> Option<String> {
        match value {
            toml::Value::String(s) => Some(s),
            toml::Value::Integer(n) => Some(n.to_string()),
            toml::Value::Float(n) => Some(n.to_string()),
            toml::Value::Boolean(b) => Some(b.to_string()),
            toml::Value::Datetime(d) => Some(d.to_string()),
            toml::Value::Array(items) => items
                .into_iter()
                .map(|item| match item {
                    toml::Value::Array(_) | toml::Value::Table(_) => None,
                    item => text(item),
                })
                .collect::<Option<Vec<_>>>()
                .map(|items| items.join(", ")),
            toml::Value::Table(_) => None,
        }
    }
    struct Visitor;
    impl<'de> serde::de::Visitor<'de> for Visitor {
        type Value = Vec<(String, String)>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a table of strings, numbers, booleans or lists of them")
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            let mut out = Vec::new();
            while let Some((label, value)) = map.next_entry::<String, toml::Value>()? {
                let value = text(value).ok_or_else(|| {
                    serde::de::Error::custom(format!(
                        "metadata: \"{label}\" must be a string, a number, a boolean or a list of them"
                    ))
                })?;
                out.push((label, value));
            }
            Ok(out)
        }
    }
    deserializer.deserialize_map(Visitor).map(Some)
}

/// A group name: not empty, no control characters (it is drawn as is).
fn check_group(group: Option<&str>) -> Result<Option<String>> {
    let Some(group) = group else { return Ok(None) };
    let group = group.trim();
    if group.is_empty() {
        bail!("group must not be empty");
    }
    if group.chars().any(char::is_control) {
        bail!("group must not contain control characters");
    }
    Ok(Some(group.to_string()))
}

/// The `metadata` of a console: labels not empty and unique, and nothing
/// that would move the cursor when drawn.
fn check_metadata(metadata: Vec<(String, String)>) -> Result<Vec<(String, String)>> {
    let mut labels = std::collections::BTreeSet::new();
    for (label, value) in &metadata {
        if label.trim().is_empty() {
            bail!("metadata: a label is empty");
        }
        if label.chars().chain(value.chars()).any(char::is_control) {
            bail!("metadata: \"{label}\" must not contain control characters");
        }
        if !labels.insert(label.as_str()) {
            bail!("metadata: \"{label}\" is there twice");
        }
    }
    Ok(metadata)
}

fn plain_name(what: &str, value: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 64
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        bail!("{what} must be a plain name (letters, digits, '_', '-', '.')");
    }
    Ok(())
}

fn pikvm_options(
    url: &str,
    user: Option<String>,
    fingerprint: Option<String>,
    ca_file: Option<String>,
    switch_output: Option<String>,
    switch_input: Option<String>,
) -> Result<crate::pikvm::Options> {
    let parsed = url::Url::parse(url).context("url must be https://host[:port]")?;
    if parsed.scheme() != "https" {
        bail!("url must start with https:// (the PiKVM is only reached over TLS)");
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        bail!(
            "url must not carry credentials (use username and password_file or password_command)"
        );
    }
    if !matches!(parsed.path(), "" | "/") || parsed.query().is_some() || parsed.fragment().is_some()
    {
        bail!("url must be https://host[:port], without a path");
    }
    let host = match parsed.host() {
        Some(url::Host::Domain(d)) => d.to_string(),
        Some(url::Host::Ipv4(ip)) => ip.to_string(),
        Some(url::Host::Ipv6(ip)) => ip.to_string(),
        None => bail!("url has no host"),
    };
    if !endpoint::valid_host(host.strip_suffix('.').unwrap_or(&host)) {
        bail!("url must name a valid PiKVM host");
    }
    let user = user.unwrap_or_else(|| "admin".into());
    plain_name("username", &user)?;
    let (fingerprint, ca_file) = tls_settings(fingerprint.as_deref(), ca_file)?;
    let switch = match (switch_output, switch_input) {
        (None, None) => None,
        (Some(output), Some(input)) => {
            plain_name("switch_output", &output)?;
            plain_name("switch_input", &input)?;
            Some(crate::pikvm::Switch { output, input })
        }
        _ => bail!("switch_output and switch_input go together"),
    };
    Ok(crate::pikvm::Options {
        host,
        port: parsed.port().unwrap_or(443),
        user,
        fingerprint,
        ca_file,
        insecure: false,
        switch,
    })
}

type TlsSettings = (Option<[u8; 32]>, Option<PathBuf>);

fn tls_settings(fingerprint: Option<&str>, ca_file: Option<String>) -> Result<TlsSettings> {
    let fingerprint = fingerprint
        .map(|f| {
            crate::pikvm::parse_fingerprint(f).context(
                "tls_fingerprint must be a SHA-256 fingerprint (64 hex digits, colons allowed)",
            )
        })
        .transpose()?;
    let ca_file = ca_file
        .map(|v| {
            let p = PathBuf::from(&v);
            if v.is_empty() || v.contains('\0') || !p.is_absolute() {
                bail!("ca_file must be an absolute path");
            }
            Ok(p)
        })
        .transpose()?;
    if fingerprint.is_some() && ca_file.is_some() {
        bail!("set tls_fingerprint or ca_file, not both");
    }
    Ok((fingerprint, ca_file))
}

/// A path setting with `~/` expanded (the checks want absolute paths).
pub(crate) fn expand(path: &str) -> String {
    endpoint::expand_tilde(path).to_string_lossy().into_owned()
}

/// The address and optional login name of an RDP server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RdpEndpoint {
    pub clipboard: bool,
    pub host: String,
    pub port: u16,
    pub fingerprint: Option<[u8; 32]>,
    pub ca_file: Option<PathBuf>,
}

/// What a view connects to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A graphical console, shown by the built-in viewer.
    Vnc(VncEndpoint),
    /// A desktop opened by an external RDP client.
    Rdp(VncEndpoint),
    /// The serial console or console log of an OpenStack server.
    OpenstackSerial {
        console: OpenStackConsole,
        mode: LogMode,
    },
    /// The serial console of an OCI instance (over SSH).
    OciSerial(crate::oci::Options),
    /// A command that runs on the terminal (`sh -c`).
    Command(String),
    /// Serial over LAN of a BMC (`ipmitool sol activate`).
    Ipmi(crate::ipmi::Ipmi),
    /// An SSH session.
    Ssh(Box<crate::ssh::SshTarget>),
}

impl Target {
    pub fn graphical(&self) -> bool {
        matches!(self, Self::Vnc(_) | Self::Rdp(_))
    }
}

/// One way of looking at a console.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
    pub kind: ViewKind,
    pub target: Target,
}

/// A TCP endpoint to wait for after the start command, for example a machine
/// that was just powered on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitFor {
    pub host: String,
    pub port: u16,
    pub timeout: std::time::Duration,
}

impl WaitFor {
    pub const DEFAULT_TIMEOUT_SECS: u32 = 120;

    /// `host:port`, `[v6]:port`, or a URL (`https://host/`) whose scheme
    /// gives the port unless it names one.
    pub fn parse(text: &str, timeout_secs: u32) -> Result<Self> {
        if timeout_secs == 0 {
            bail!("wait_timeout must be at least 1 second");
        }
        let text = text.trim();
        let with_scheme = if text.contains("://") {
            text.to_string()
        } else {
            format!("tcp://{text}")
        };
        let url = url::Url::parse(&with_scheme)
            .map_err(|_| anyhow::anyhow!("wait_for must be host:port or a URL"))?;
        let host = match url.host() {
            Some(url::Host::Ipv6(address)) => address.to_string(),
            Some(host) => host.to_string(),
            None => bail!("wait_for must name a host"),
        };
        let port = url
            .port()
            .or(match url.scheme() {
                "https" => Some(443),
                "http" => Some(80),
                "ssh" => Some(22),
                "rdp" => Some(3389),
                "vnc" => Some(5900),
                _ => None,
            })
            .context("wait_for needs a port (host:port) or a URL scheme that implies one")?;
        Ok(Self {
            host,
            port,
            timeout: std::time::Duration::from_secs(u64::from(timeout_secs)),
        })
    }

    /// Whether a TCP connection can be made right now.
    pub fn reachable(&self) -> bool {
        use std::net::ToSocketAddrs as _;
        let Ok(addresses) = (self.host.as_str(), self.port).to_socket_addrs() else {
            return false;
        };
        addresses.into_iter().any(|address| {
            std::net::TcpStream::connect_timeout(&address, std::time::Duration::from_secs(1))
                .is_ok()
        })
    }
}

/// A command offered for a console in the picker, beside its views: run in
/// the background (`sh -c`, without the terminal), for example to power the
/// machine on or off.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtraCommand {
    /// Shown in the picker's command palette.
    pub name: String,
    pub command: String,
    /// Runs the command from the picker without the palette (`alt-o`,
    /// `alt-p`, `P`).
    pub key: Option<String>,
    /// A built-in power command, run in place of `command`.
    #[serde(skip)]
    pub power: Option<crate::power::Power>,
}

/// A resolved, checked console.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Console {
    pub name: String,
    pub kind: Kind,
    pub description: Option<String>,
    /// The heading the picker shows it under.
    pub group: Option<String>,
    /// Label and value pairs, for the picker.
    pub metadata: Vec<(String, String)>,
    pub read_only: bool,
    pub start_command: Option<String>,
    pub stop_command: Option<String>,
    /// Waited for after `start_command` and before the session opens.
    pub wait_for: Option<WaitFor>,
    /// Run on request from the picker.
    pub extra_commands: Vec<ExtraCommand>,
    /// At least one; the first is the default.
    pub views: Vec<View>,
}

impl Console {
    /// The view of KIND, or the default one.
    pub fn view(&self, kind: Option<ViewKind>) -> Result<&View> {
        match kind {
            None => Ok(&self.views[0]),
            Some(k) => self.views.iter().find(|v| v.kind == k).with_context(|| {
                let have: Vec<_> = self.views.iter().map(|v| v.kind.as_str()).collect();
                format!(
                    "{} has no {} view (it has: {})",
                    self.name,
                    k.as_str(),
                    have.join(", ")
                )
            }),
        }
    }
}

/// The configuration file, as written.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub defaults: Entry,
    #[serde(default)]
    pub consoles: BTreeMap<String, Entry>,
    /// Where to look for more consoles (see [`crate::discovery`]).
    #[serde(default)]
    pub discover: BTreeMap<String, crate::discovery::Source>,
    #[serde(default)]
    pub tui: TuiSettings,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiSettings {
    pub fullscreen: Option<bool>,
    #[serde(default)]
    pub keys: BTreeMap<String, Vec<String>>,
}

impl Config {
    /// Parse a configuration; JSON when PATH ends in `.json`, TOML otherwise.
    pub fn parse(text: &str, path: &Path) -> Result<Self> {
        let config: Self = if path.extension().is_some_and(|e| e == "json") {
            serde_json::from_str(text).with_context(|| format!("invalid {}", path.display()))?
        } else {
            toml::from_str(text).with_context(|| format!("invalid {}", path.display()))?
        };
        if config.defaults.kind.is_some() {
            bail!("{}: [defaults] cannot set a type", path.display());
        }
        for name in config.consoles.keys() {
            check_name(name).with_context(|| format!("in {}", path.display()))?;
        }
        for name in config.discover.keys() {
            check_name(name).with_context(|| format!("in {}", path.display()))?;
        }
        Ok(config)
    }

    /// Read PATH. A file that is not there is an empty configuration only
    /// when MISSING_OK.
    pub fn read(path: &Path, missing_ok: bool) -> Result<Self> {
        use std::io::Read;
        let file = match std::fs::File::open(path) {
            Ok(f) => f,
            Err(e) if missing_ok && e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
        };
        let mut text = String::new();
        file.take(MAX_CONFIG + 1)
            .read_to_string(&mut text)
            .with_context(|| format!("cannot read {}", path.display()))?;
        if text.len() as u64 > MAX_CONFIG {
            bail!("{} is too large", path.display());
        }
        Self::parse(&text, path)
    }

    /// Entries and defaults of OTHER win over this one's.
    pub fn merge(mut self, other: Self) -> Self {
        self.defaults = other.defaults.over(&self.defaults);
        self.consoles.extend(other.consoles);
        self.discover.extend(other.discover);
        self.tui.keys.extend(other.tui.keys);
        self.tui.fullscreen = other.tui.fullscreen.or(self.tui.fullscreen);
        self
    }

    /// The user's configuration file: `$XDG_CONFIG_HOME/console/config.toml`.
    pub fn user_path() -> Option<PathBuf> {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|v| !v.is_empty())
                    .map(|h| PathBuf::from(h).join(".config"))
            })?;
        Some(base.join("console").join("config.toml"))
    }

    /// The configuration in effect: EXPLICIT (or `$CONSOLE_CONFIG`) alone
    /// when given, else the system's and then the user's, merged.
    pub fn load(explicit: Option<&Path>) -> Result<Self> {
        if let Some(path) = explicit {
            return Self::read(path, false);
        }
        if let Some(path) = std::env::var_os(CONFIG_ENV).filter(|v| !v.is_empty()) {
            return Self::read(Path::new(&path), false);
        }
        let mut config = Self::read(Path::new(SYSTEM_CONFIG), true)?;
        if let Some(user) = Self::user_path() {
            config = config.merge(Self::read(&user, true)?);
        }
        Ok(config)
    }

    /// The console called NAME.
    pub fn console(&self, name: &str) -> Result<Console> {
        let entry = self
            .consoles
            .get(name)
            .with_context(|| format!("no console called \"{name}\" in the configuration"))?;
        entry
            .resolve(name, &self.defaults)
            .with_context(|| format!("console \"{name}\""))
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.consoles.keys().map(String::as_str)
    }
}

/// A console name is used on command lines and in listings: a word.
fn check_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-@+".contains(c));
    if !ok {
        bail!("invalid console name \"{name}\": use letters, digits and . _ - @ +");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn wait_for_takes_host_port_or_a_url() {
        let wait = |text: &str| WaitFor::parse(text, 5).map(|w| (w.host, w.port));
        assert_eq!(
            wait("kvm.example.com:8443").unwrap(),
            ("kvm.example.com".into(), 8443)
        );
        assert_eq!(
            wait("https://kvm.example.com/").unwrap(),
            ("kvm.example.com".into(), 443)
        );
        assert_eq!(wait("rdp://10.0.0.2").unwrap(), ("10.0.0.2".into(), 3389));
        assert_eq!(wait("[::1]:22").unwrap(), ("::1".into(), 22));
        assert!(wait("kvm.example.com").is_err());
        assert!(WaitFor::parse("a:1", 0).is_err());
    }

    #[test]
    fn wait_for_is_a_generic_setting() {
        let c = Config::parse(
            "[consoles.a]\ntype = \"command\"\ncommand = \"true\"\nwait_for = \"https://a.example.com\"\nwait_timeout = 9\n",
            Path::new("c.toml"),
        )
        .unwrap();
        let wait = c.console("a").unwrap().wait_for.unwrap();
        assert_eq!((wait.port, wait.timeout.as_secs()), (443, 9));
        let c = Config::parse(
            "[consoles.a]\ntype = \"command\"\ncommand = \"true\"\nwait_timeout = 9\n",
            Path::new("c.toml"),
        )
        .unwrap();
        assert!(c.console("a").is_err());
    }

    #[test]
    fn an_ipmi_console_has_a_web_kvm_with_tls_trust_settings() {
        let parse = |text: &str| Config::parse(text, Path::new("c.toml")).unwrap();
        let base = "type = \"ipmi\"\nhost = \"bmc.example.com\"\npassword_command = \"x\"\n";
        let bmc_of = |extra: &str| {
            let c = parse(&format!(
                "[consoles.bmc]\n{base}username = \"ADMIN\"\n{extra}"
            ));
            let console = c.console("bmc").unwrap();
            let kinds: Vec<_> = console.views.iter().map(|v| v.kind).collect();
            assert_eq!(kinds, [ViewKind::Serial, ViewKind::Vnc]);
            let Target::Vnc(endpoint) = &console.views[1].target else {
                panic!("{:?}", console.views[1]);
            };
            let VncSource::Bmc(options) = &endpoint.source else {
                panic!("{:?}", endpoint.source);
            };
            options.clone()
        };
        let options = bmc_of("");
        assert_eq!(
            (options.host.as_str(), options.port, options.user.as_str()),
            ("bmc.example.com", 443, "ADMIN")
        );
        assert_eq!(options.trust, crate::bmc::Trust::FirstUse);
        assert_eq!(
            bmc_of("tls_verify = false\n").trust,
            crate::bmc::Trust::Insecure
        );
        assert_eq!(
            bmc_of(&format!("tls_fingerprint = \"{}\"\n", "ab".repeat(32))).trust,
            crate::bmc::Trust::Pinned([0xab; 32])
        );

        // Without a username there is only Serial over LAN, unless the vnc
        // view is asked for, which then says what is missing.
        let c = parse(&format!("[consoles.bmc]\n{base}"));
        assert_eq!(c.console("bmc").unwrap().views.len(), 1);
        let c = parse(&format!("[consoles.bmc]\n{base}views = [\"vnc\"]\n"));
        let e = format!("{:#}", c.console("bmc").unwrap_err());
        assert!(e.contains("username"), "{e}");
        let c = parse(&format!(
            "[consoles.bmc]\n{base}username = \"ADMIN\"\ntls_verify = false\ntls_fingerprint = \"{}\"\n",
            "ab".repeat(32)
        ));
        assert!(c.console("bmc").is_err());

        // tls_verify = false also reaches a PiKVM.
        let c = parse(
            "[consoles.kvm]\ntype = \"pikvm\"\nurl = \"https://kvm.example.com\"\n\
             password_command = \"x\"\ntls_verify = false\n",
        );
        let Target::Vnc(endpoint) = &c.console("kvm").unwrap().views[0].target else {
            panic!()
        };
        let VncSource::PiKvm(options) = &endpoint.source else {
            panic!()
        };
        assert!(options.insecure);
    }

    #[test]
    fn an_ipmi_console_has_serial_over_lan_and_power_commands() {
        let parse = |text: &str| Config::parse(text, Path::new("c.toml")).unwrap();
        let c = parse(
            "[consoles.bmc]\ntype = \"ipmi\"\nhost = \"bmc.example.com\"\nusername = \"ADMIN\"\n\
             password_command = \"rbw get bmc\"\n\
             extra_commands = [{ name = \"Power off\", command = \"my-off\", key = \"alt-x\" }]\n",
        );
        let bmc = c.console("bmc").unwrap();
        let Target::Ipmi(ipmi) = &bmc.views[0].target else {
            panic!("{:?}", bmc.views[0]);
        };
        assert_eq!(
            (ipmi.port, ipmi.interface),
            (crate::ipmi::PORT, crate::ipmi::Interface::Lanplus)
        );
        let names: Vec<_> = bmc
            .extra_commands
            .iter()
            .map(|x| (x.name.as_str(), x.power.as_ref().map(|p| p.action)))
            .collect();
        use crate::power::Action;
        // The console's own "Power off" replaces the built-in one.
        assert_eq!(
            names,
            [
                ("Power off", None),
                ("Power on", Some(Action::On)),
                ("Force off", Some(Action::ForceOff)),
                ("Power cycle", Some(Action::Cycle)),
                ("Reset", Some(Action::Reset)),
            ]
        );

        let quiet = parse(
            "[consoles.web]\ntype = \"openstack\"\npower_commands = false\n\
             [consoles.db]\ntype = \"oci\"\n",
        );
        assert!(quiet.console("web").unwrap().extra_commands.is_empty());
        assert_eq!(quiet.console("db").unwrap().extra_commands.len(), 2);

        for bad in [
            "type = \"ipmi\"\npassword_command = \"x\"",
            "type = \"ipmi\"\nhost = \"bmc\"",
            "type = \"ipmi\"\nhost = \"bmc\"\npassword_command = \"x\"\ninterface = \"serial\"",
            "type = \"ipmi\"\nhost = \"bmc\"\npassword_command = \"x\"\ncipher_suite = 18",
            "type = \"ipmi\"\nhost = \"bmc\"\npassword_command = \"x\"\ninterface = \"lan\"\ncipher_suite = 3",
            "type = \"vnc\"\npower_commands = true",
        ] {
            assert!(
                parse(&format!("[consoles.x]\n{bad}\n"))
                    .console("x")
                    .is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn groups_and_metadata_keep_their_order_and_are_checked() {
        let parse = |text: &str| Config::parse(text, Path::new("c.toml")).unwrap();
        let c = parse(
            "[consoles.bmc-1]\ntype = \"ipmi\"\nhost = \"192.0.2.1\"\n\
             password_command = \"true\"\ngroup = \" edge-1 \"\n\
             metadata = { Role = \"compute\", NetBox = \"https://netbox.example.com/dcim/devices/1/\", Rack = 12, Spare = false, Tags = [\"a\", 2] }\n",
        );
        let bmc = c.console("bmc-1").unwrap();
        assert_eq!(bmc.group.as_deref(), Some("edge-1"));
        assert_eq!(
            bmc.metadata
                .iter()
                .map(|(label, value)| format!("{label}={value}"))
                .collect::<Vec<_>>(),
            [
                "Role=compute",
                "NetBox=https://netbox.example.com/dcim/devices/1/",
                "Rack=12",
                "Spare=false",
                "Tags=a, 2"
            ]
        );
        for bad in [
            "group = \"\"",
            "group = \"a\\u001b[2J\"",
            "metadata = { \"\" = \"x\" }",
            "metadata = { Role = \"a\\nb\" }",
            "metadata = { Role = { nested = 1 } }",
        ] {
            let text = format!("[consoles.x]\ntype = \"command\"\ncommand = \"true\"\n{bad}\n");
            assert!(
                Config::parse(&text, Path::new("c.toml")).map_or(true, |c| c.console("x").is_err()),
                "{bad}"
            );
        }
    }

    #[test]
    fn extra_commands_are_checked_and_come_from_the_defaults() {
        let parse = |text: &str| Config::parse(text, Path::new("c.toml")).unwrap();
        let c = parse(
            "[defaults]\nextra_commands = [{ name = \"Ping\", command = \"ping -c1 example.com\" }]\n\
             [consoles.a]\ntype = \"command\"\ncommand = \"true\"\n\
             [[consoles.a.extra_commands]]\nname = \"Power on\"\ncommand = \"kvm-power on\"\nkey = \"P\"\n\
             [[consoles.a.extra_commands]]\nname = \"Power off\"\ncommand = \"kvm-power off\"\n\
             [consoles.b]\ntype = \"command\"\ncommand = \"true\"\n",
        );
        let a = c.console("a").unwrap().extra_commands;
        assert_eq!(
            a.iter()
                .map(|x| (x.name.as_str(), x.key.as_deref()))
                .collect::<Vec<_>>(),
            [("Power on", Some("P")), ("Power off", None)]
        );
        assert_eq!(c.console("b").unwrap().extra_commands[0].name, "Ping");

        let base = "[consoles.a]\ntype = \"command\"\ncommand = \"true\"\n";
        for bad in [
            "extra_commands = [{ name = \"x\", command = \"\" }]",
            "extra_commands = [{ name = \" \", command = \"true\" }]",
            "extra_commands = [{ name = \"x\", command = \"a\" }, { name = \"x\", command = \"b\" }]",
            "extra_commands = [{ name = \"x\", command = \"a\", key = \"P\" }, { name = \"y\", command = \"b\", key = \"P\" }]",
        ] {
            assert!(
                parse(&format!("{base}{bad}\n")).console("a").is_err(),
                "{bad}"
            );
        }
        assert!(
            Config::parse(
                &format!("{base}extra_commands = [{{ name = \"x\", cmd = \"a\" }}]\n"),
                Path::new("c.toml")
            )
            .is_err()
        );
    }

    use super::*;

    fn config(toml: &str) -> Config {
        Config::parse(toml, Path::new("config.toml")).unwrap()
    }

    fn resolve(toml: &str, name: &str) -> Result<Console> {
        config(toml).console(name)
    }

    fn vnc(c: &Console) -> &VncEndpoint {
        match &c.views[0].target {
            Target::Vnc(e) => e,
            other => panic!("not a graphical view: {other:?}"),
        }
    }

    #[test]
    fn a_scrcpy_console_is_a_graphical_view_without_a_password() {
        let c = resolve(
            "[consoles.phone]\ntype = \"adb\"\nserial = \"R58M123\"\nadb_server = \"10.0.0.2:5037\"\nmax_size = 800\nbit_rate = 4000000\nclipboard = true\n",
            "phone",
        )
        .unwrap();
        assert_eq!(c.kind, Kind::Scrcpy);
        let VncSource::Scrcpy(o) = &vnc(&c).source else {
            panic!("{:?}", vnc(&c).source);
        };
        assert_eq!(o.serial.as_deref(), Some("R58M123"));
        assert_eq!(o.adb_server, "10.0.0.2:5037");
        assert_eq!((o.max_size, o.bit_rate), (Some(800), Some(4_000_000)));
        assert!(o.clipboard);
        // The device is optional, the settings are checked.
        assert!(resolve("[consoles.p]\ntype = \"scrcpy\"\n", "p").is_ok());
        assert!(resolve("[consoles.p]\ntype = \"scrcpy\"\nmax_size = 0\n", "p").is_err());
        assert!(
            resolve(
                "[consoles.p]\ntype = \"scrcpy\"\nserver_version = \"3; reboot\"\n",
                "p"
            )
            .is_err()
        );
        assert!(resolve("[consoles.p]\ntype = \"scrcpy\"\nadb_server = \"x\"\n", "p").is_err());
        assert!(resolve("[consoles.p]\ntype = \"scrcpy\"\nhost = \"x\"\n", "p").is_err());
        assert!(resolve("[consoles.p]\ntype = \"vnc\"\nserial = \"x\"\n", "p").is_err());
    }

    #[test]
    fn a_direct_vnc_console_defaults_to_loopback_and_the_standard_port() {
        let c = resolve("[consoles.lab]\ntype = \"vnc\"\n", "lab").unwrap();
        let e = vnc(&c);
        let VncSource::Direct(d) = &e.source else {
            panic!()
        };
        assert_eq!((d.host.as_str(), d.port), ("127.0.0.1", 5900));
        assert!(!e.view_only && !e.read_only && e.password.is_none());
        assert_eq!(c.views.len(), 1);
    }

    #[test]
    fn remote_vnc_hosts_must_be_asked_for() {
        let err = resolve(
            "[consoles.lab]\ntype = \"vnc\"\nhost = \"10.0.0.5\"\n",
            "lab",
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("not encrypted"));
        let c = resolve(
            "[consoles.lab]\ntype = \"vnc\"\nhost = \"10.0.0.5\"\nallow_remote = true\n",
            "lab",
        )
        .unwrap();
        assert!(vnc(&c).unencrypted_remote());
        for host in ["vnc://127.0.0.1", "user@127.0.0.1", "127.0.0.1:5900", ""] {
            let toml =
                format!("[consoles.lab]\ntype = \"vnc\"\nhost = \"{host}\"\nallow_remote = true\n");
            assert!(resolve(&toml, "lab").is_err(), "{host}");
        }
    }

    #[test]
    fn settings_of_another_type_are_refused() {
        let err = resolve("[consoles.lab]\ntype = \"vnc\"\ncloud = \"prod\"\n", "lab").unwrap_err();
        assert!(format!("{err:#}").contains("cloud"), "{err:#}");
        let err = Config::parse(
            "[consoles.lab]\ntype = \"vnc\"\ntypo = 1\n",
            Path::new("c.toml"),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("typo"), "{err:#}");
        assert!(Config::parse("[consoles.lab]\npassword = \"x\"\n", Path::new("c.toml")).is_err());
    }

    #[test]
    fn openstack_and_oci_name_the_server_after_the_entry() {
        let c = resolve(
            "[consoles.web-1]\ntype = \"openstack\"\ncloud = \"prod\"\n",
            "web-1",
        )
        .unwrap();
        assert_eq!(
            c.views.iter().map(|v| v.kind).collect::<Vec<_>>(),
            [ViewKind::Auto, ViewKind::Vnc]
        );
        let Target::OpenstackSerial { console, mode } = &c.views[0].target else {
            panic!()
        };
        assert_eq!(console.server, "web-1");
        assert_eq!(console.cloud.as_deref(), Some("prod"));
        assert_eq!(*mode, LogMode::Auto);
        let c = resolve(
            "[consoles.db]\ntype = \"oci\"\ninstance = \"db-1\"\nviews = [\"vnc\"]\n",
            "db",
        )
        .unwrap();
        let VncSource::Oci(o) = &vnc(&c).source else {
            panic!()
        };
        assert_eq!(o.instance, "db-1");
        assert!(c.view(Some(ViewKind::Serial)).is_err());
        assert!(resolve("[consoles.db]\ntype = \"oci\"\nviews = [\"log\"]\n", "db").is_err());
    }

    #[test]
    fn defaults_apply_where_they_fit() {
        let c = config(
            r#"
[defaults]
keymap = "de"
cloud = "prod"
read_only = true

[consoles.lab]
type = "vnc"

[consoles.web]
type = "openstack"
cloud = "test"
"#,
        );
        let lab = c.console("lab").unwrap();
        // `cloud` does not apply to VNC, so the default is ignored there.
        assert!(vnc(&lab).keymap.is_some() && vnc(&lab).read_only && vnc(&lab).view_only);
        let web = c.console("web").unwrap();
        let Target::OpenstackSerial { console, .. } = &web.views[0].target else {
            panic!()
        };
        assert_eq!(console.cloud.as_deref(), Some("test"));
        assert!(web.read_only);
        assert!(Config::parse("[defaults]\ntype = \"vnc\"\n", Path::new("c.toml")).is_err());
    }

    #[test]
    fn passwords_come_from_files_or_commands() {
        let c = resolve(
            "[consoles.lab]\ntype = \"vnc\"\npassword_command = \"rbw get lab\"\n",
            "lab",
        )
        .unwrap();
        assert_eq!(
            vnc(&c).password,
            Some(Secret::Command("rbw get lab".into()))
        );
        for bad in [
            "password_file = \"relative\"",
            "password_file = \"/nix/store/x-pw\"",
            "password_file = \"/run/pw\"\npassword_command = \"true\"",
            "password_command = \" \"",
        ] {
            let toml = format!("[consoles.lab]\ntype = \"vnc\"\n{bad}\n");
            assert!(resolve(&toml, "lab").is_err(), "{bad}");
        }
    }

    #[test]
    fn commands_and_names_are_checked() {
        let c = resolve(
            "[consoles.sol]\ntype = \"command\"\ncommand = \"ipmitool sol activate\"\n",
            "sol",
        )
        .unwrap();
        assert_eq!(
            c.views[0].target,
            Target::Command("ipmitool sol activate".into())
        );
        assert!(resolve("[consoles.sol]\ntype = \"command\"\n", "sol").is_err());
        assert!(resolve("[consoles.x]\n", "x").is_err());
        for name in ["-x", "a b", "a/b", ""] {
            let toml = format!("[consoles.\"{name}\"]\ntype = \"vnc\"\n");
            assert!(Config::parse(&toml, Path::new("c.toml")).is_err(), "{name}");
        }
    }

    #[test]
    fn json_has_the_same_structure_and_later_files_win() {
        let json = Config::parse(
            r#"{"defaults":{"keymap":"us"},"consoles":{"lab":{"type":"vnc","port":5901}}}"#,
            Path::new("c.json"),
        )
        .unwrap();
        let toml = config(
            "[consoles.lab]\ntype = \"vnc\"\nport = 5902\n[consoles.other]\ntype = \"vnc\"\n",
        );
        let merged = toml.merge(json);
        let lab = merged.console("lab").unwrap();
        let VncSource::Direct(d) = &vnc(&lab).source else {
            panic!()
        };
        assert_eq!(d.port, 5901);
        assert!(merged.console("other").is_ok());
        assert_eq!(merged.names().count(), 2);
    }

    #[test]
    fn user_defaults_keep_the_system_ssh_section() {
        let system = config("[defaults.ssh]\nuser = \"ops\"\n");
        let user = config("[defaults]\nkeymap = \"us\"\n");
        let merged = system.merge(user);
        assert_eq!(
            merged.defaults.ssh.and_then(|s| s.user).as_deref(),
            Some("ops")
        );
        assert_eq!(merged.defaults.keymap.as_deref(), Some("us"));
    }

    #[test]
    fn the_example_configuration_is_valid() {
        let text = include_str!("../../../examples/config.toml");
        let c = Config::parse(text, Path::new("examples/config.toml")).unwrap();
        for name in c.names() {
            c.console(name).unwrap_or_else(|e| panic!("{name}: {e:#}"));
        }
        assert_eq!(c.names().count(), 7);
    }

    #[test]
    fn pikvm_checks_authentication_and_provider_specific_settings() {
        let base = "[consoles.kvm]\ntype = \"pikvm\"\n";
        let valid = r#"
url = "https://kvm.example.com:8443"
username = "operator"
password_command = "false"
switch_output = "server0_switch"
switch_input = "server0_led"
"#;
        let c = resolve(&format!("{base}{valid}"), "kvm").unwrap();
        let VncSource::PiKvm(options) = &vnc(&c).source else {
            panic!("expected a PiKVM source");
        };
        assert_eq!(options.port, 8443);
        assert_eq!(options.user, "operator");
        assert_eq!(options.switch.as_ref().unwrap().input, "server0_led");
        assert!(matches!(vnc(&c).password, Some(Secret::Command(_))));
        for entry in [
            valid.replace("https://", "http://"),
            valid.replace("kvm.example.com", "${unexpanded.host}"),
            valid.replace("https://", "https://operator:fixture@"),
            valid.replace("password_command", "description"),
            valid.replace("switch_input", "description"),
            format!("{valid}quality = 5\n"),
        ] {
            let err = resolve(&format!("{base}{entry}"), "kvm").unwrap_err();
            assert!(!format!("{err:#}").contains("fixture"));
        }
        assert!(
            resolve(
                "[consoles.kvm]\ntype = \"vnc\"\nurl = \"https://kvm.example.com\"",
                "kvm"
            )
            .is_err()
        );
    }

    fn ssh(c: &Console) -> &crate::ssh::SshTarget {
        match &c.view(Some(ViewKind::Ssh)).unwrap().target {
            Target::Ssh(t) => t,
            other => panic!("not an ssh view: {other:?}"),
        }
    }

    #[test]
    fn ssh_consoles_and_ssh_views() {
        let c = config(
            r#"
[defaults.ssh]
user = "ops"

[consoles.shell]
type = "ssh"
host = "shell.example.com"
port = 2222

[consoles.web-1]
type = "openstack"
cloud = "prod"

[consoles.web-1.ssh]
jump = "bastion.example.com"

[consoles.kvm]
type = "pikvm"
url = "https://kvm.example.com"
password_command = "false"
ssh = { host = "{name}.lan", user = "root" }

[consoles.db]
type = "oci"
"#,
        );
        let shell = c.console("shell").unwrap();
        assert_eq!(shell.views.len(), 1);
        let t = ssh(&shell);
        assert_eq!((t.host.as_str(), t.port), ("shell.example.com", Some(2222)));
        // A default section fills in the console's own.
        assert_eq!(t.user.as_deref(), Some("ops"));

        let web = c.console("web-1").unwrap();
        assert_eq!(
            web.views.iter().map(|v| v.kind).collect::<Vec<_>>(),
            [ViewKind::Auto, ViewKind::Vnc, ViewKind::Ssh]
        );
        let t = ssh(&web);
        assert_eq!(t.host, crate::ssh::PROVIDER_HOST);
        assert!(t.needs_lookup());
        assert_eq!(t.user.as_deref(), Some("ops"));
        assert_eq!(t.jump.as_deref(), Some("bastion.example.com"));

        let kvm = c.console("kvm").unwrap();
        let t = ssh(&kvm);
        assert_eq!(
            t.host(&crate::ssh::Addresses::default()).unwrap(),
            "kvm.lan"
        );
        assert_eq!(t.user.as_deref(), Some("root"));

        // Defaults alone add no ssh view.
        assert!(c.console("db").unwrap().view(Some(ViewKind::Ssh)).is_err());
        // Asking for one gives the instance's address.
        let db = resolve(
            "[consoles.db]\ntype = \"oci\"\nviews = [\"serial\", \"ssh\"]\n",
            "db",
        )
        .unwrap();
        assert!(ssh(&db).needs_lookup());

        for bad in [
            "[consoles.s]\ntype = \"ssh\"\n",
            "[consoles.s]\ntype = \"ssh\"\nhost = \"{fip}\"\n",
            "[consoles.s]\ntype = \"ssh\"\nhost = \"h\"\ncloud = \"x\"\n",
            "[consoles.s]\ntype = \"ssh\"\nhost = \"h\"\nviews = [\"vnc\"]\n",
            "[consoles.s]\ntype = \"command\"\ncommand = \"x\"\nviews = [\"ssh\"]\n",
            "[consoles.s]\ntype = \"vnc\"\nssh = { hots = \"x\" }\n",
        ] {
            assert!(
                Config::parse(bad, Path::new("c.toml"))
                    .and_then(|c| c.console("s"))
                    .is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_missing_file_is_empty_only_when_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        assert!(Config::read(&path, true).unwrap().consoles.is_empty());
        assert!(Config::read(&path, false).is_err());
    }
}
