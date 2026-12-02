//! SSH sessions: consoles of type `ssh`, and the `ssh` view any other console
//! can have (the `[consoles.NAME.ssh]` section).
//!
//! The host may be a template: `{fip}` (the first floating or public
//! address), `{ip}` (the first fixed or private one), `{address}` (a floating
//! address, else a fixed one) and `{name}` (the console's name). Addresses
//! come from discovery; when it does not know them, the provider is asked
//! when the session opens.

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::AtomicBool;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::endpoint::{self, OpenStackConsole};

/// The placeholders a host template may use.
const PLACEHOLDERS: [&str; 4] = ["name", "fip", "ip", "address"];

/// What a provider host is reached at when its `ssh` section names no host.
pub const PROVIDER_HOST: &str = "{address}";

/// The `ssh` section of an entry, as written.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// Host name, address or template.
    pub host: Option<String>,
    pub port: Option<u32>,
    /// Login name (`ssh -l`); `ssh`'s own choice when unset.
    pub user: Option<String>,
    /// Private key (`ssh -i`).
    pub identity: Option<String>,
    /// Jump hosts (`ssh -J`).
    pub jump: Option<String>,
    /// More options, each `Key=Value` (`ssh -o`).
    pub options: Option<Vec<String>>,
}

impl Settings {
    /// Fill what this section leaves unset from DEFAULTS.
    pub(crate) fn with_defaults(mut self, defaults: &Self) -> Self {
        macro_rules! fill {
            ($($field:ident),*) => {
                $(
                    if self.$field.is_none() {
                        self.$field.clone_from(&defaults.$field);
                    }
                )*
            };
        }
        fill!(host, port, user, identity, jump, options);
        self
    }
}

/// The addresses a provider reported for a host.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Addresses {
    /// Floating or public addresses.
    pub public: Vec<String>,
    /// Fixed or private addresses.
    pub private: Vec<String>,
}

impl Addresses {
    /// From discovery's details (`FIP` and `IP`, comma-separated; an OpenStack
    /// fixed address is followed by its network in parentheses).
    pub(crate) fn from_details(details: &[(String, String)]) -> Self {
        let list = |label: &str| -> Vec<String> {
            details
                .iter()
                .filter(|(l, _)| l == label)
                .flat_map(|(_, value)| value.split(','))
                .filter_map(|a| a.split_whitespace().next())
                .filter(|a| endpoint::valid_host(a))
                .map(str::to_string)
                .collect()
        };
        Self {
            public: list("FIP"),
            private: list("IP"),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.public.is_empty() && self.private.is_empty()
    }

    fn get(&self, placeholder: &str) -> Option<&str> {
        match placeholder {
            "fip" => self.public.first(),
            "ip" => self.private.first(),
            _ => self.public.first().or_else(|| self.private.first()),
        }
        .map(String::as_str)
    }
}

/// Where to ask for the addresses discovery did not report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Provider {
    OpenStack(OpenStackConsole),
    Oci(crate::oci::Options),
}

/// A checked SSH destination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshTarget {
    /// The console's name, for `{name}`.
    pub name: String,
    /// A host name, an address or a template.
    pub host: String,
    pub port: Option<u16>,
    pub user: Option<String>,
    pub identity: Option<PathBuf>,
    pub jump: Option<String>,
    pub options: Vec<String>,
    /// What discovery knew about the host.
    pub known: Addresses,
    /// Asked for the addresses discovery did not know.
    pub provider: Option<Provider>,
    /// The `ssh` client (PATH by default).
    pub ssh_bin: Option<PathBuf>,
}

impl SshTarget {
    /// Check SETTINGS; HOST is used when they name none.
    pub(crate) fn new(
        name: &str,
        settings: &Settings,
        host: Option<String>,
        known: Addresses,
        provider: Option<Provider>,
    ) -> Result<Self> {
        let host = settings
            .host
            .clone()
            .or(host)
            .context("the ssh view needs a host (ssh.host)")?;
        let used = placeholders(&host)?;
        if used.is_empty() && !endpoint::valid_host(&host) {
            bail!("ssh host must be a host name, an IP address or a template such as \"{{fip}}\"");
        }
        if used.iter().any(|p| *p != "name") && provider.is_none() && known.is_empty() {
            bail!("ssh host uses addresses, which only OpenStack and OCI hosts have");
        }
        let port = settings
            .port
            .map(|n| {
                u16::try_from(n)
                    .ok()
                    .filter(|n| *n != 0)
                    .context("ssh port must be between 1 and 65535")
            })
            .transpose()?;
        if let Some(user) = &settings.user {
            let ok = !user.is_empty()
                && user.len() <= 64
                && !user.starts_with('-')
                && user
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "._-@\\".contains(c));
            if !ok {
                bail!("ssh user must be a plain login name");
            }
        }
        let identity = settings
            .identity
            .as_deref()
            .map(|v| {
                let p = endpoint::expand_tilde(v);
                if v.is_empty() || v.contains('\0') || !p.is_absolute() {
                    bail!("ssh identity must be an absolute path (or start with ~/)");
                }
                Ok(p)
            })
            .transpose()?;
        if let Some(jump) = &settings.jump {
            let ok = !jump.is_empty()
                && jump.len() <= 1024
                && jump.split(',').all(|hop| {
                    !hop.is_empty()
                        && !hop.starts_with('-')
                        && hop.chars().all(|c| c.is_ascii_graphic() && c != ',')
                });
            if !ok {
                bail!("ssh jump must be [user@]host[:port], separated by commas");
            }
        }
        let options = settings.options.clone().unwrap_or_default();
        for option in &options {
            let key = option.split('=').next().unwrap_or_default();
            if key.is_empty()
                || !key.chars().all(|c| c.is_ascii_alphanumeric())
                || !option.contains('=')
                || option.chars().any(char::is_control)
            {
                bail!("ssh options must each be Key=Value");
            }
        }
        Ok(Self {
            name: name.to_string(),
            host,
            port,
            user: settings.user.clone(),
            identity,
            jump: settings.jump.clone(),
            options,
            known,
            provider,
            ssh_bin: None,
        })
    }

    /// Does the host need addresses that only the provider can tell?
    pub fn needs_lookup(&self) -> bool {
        self.provider.is_some()
            && placeholders(&self.host)
                .unwrap_or_default()
                .iter()
                .any(|p| *p != "name" && self.known.get(p).is_none())
    }

    /// Ask the provider for the host's addresses (blocks; the provider's
    /// client may take a while). Ends early once CANCEL is set.
    pub fn lookup(&self, cancel: &AtomicBool) -> Result<Addresses> {
        match &self.provider {
            None => Ok(Addresses::default()),
            Some(Provider::OpenStack(console)) => {
                crate::openstack::discover::addresses(console, cancel)
            }
            Some(Provider::Oci(options)) => crate::oci::addresses(options, cancel),
        }
    }

    /// The host to connect to, with the placeholders filled from ADDRESSES.
    pub fn host(&self, addresses: &Addresses) -> Result<String> {
        let mut out = String::new();
        let mut rest = self.host.as_str();
        while let Some(start) = rest.find('{') {
            out.push_str(&rest[..start]);
            let end = start + rest[start..].find('}').context("unclosed {")?;
            let key = &rest[start + 1..end];
            let value = if key == "name" {
                self.name.as_str()
            } else {
                addresses.get(key).with_context(|| {
                    let what = match key {
                        "fip" => "floating ",
                        "ip" => "fixed ",
                        _ => "",
                    };
                    format!("{}: no {what}address known", self.name)
                })?
            };
            out.push_str(value);
            rest = &rest[end + 1..];
        }
        out.push_str(rest);
        if !endpoint::valid_host(&out) {
            bail!("{}: \"{out}\" is not a host name or an address", self.name);
        }
        Ok(out)
    }

    /// The `ssh` command for HOST.
    pub fn command_for(&self, host: &str) -> Command {
        let mut cmd = Command::new(self.ssh_bin.as_deref().unwrap_or("ssh".as_ref()));
        if let Some(port) = self.port {
            cmd.arg("-p").arg(port.to_string());
        }
        if let Some(user) = &self.user {
            cmd.arg("-l").arg(user);
        }
        if let Some(identity) = &self.identity {
            cmd.arg("-i").arg(identity);
        }
        if let Some(jump) = &self.jump {
            cmd.arg("-J").arg(jump);
        }
        for option in &self.options {
            cmd.arg("-o").arg(option);
        }
        cmd.arg("--").arg(host);
        cmd
    }

    /// The `ssh` command, asking the provider first when needed.
    pub fn command(&self, cancel: &AtomicBool) -> Result<Command> {
        let mut addresses = self.known.clone();
        if self.needs_lookup() {
            let found = self.lookup(cancel)?;
            if !found.is_empty() {
                addresses = found;
            }
        }
        Ok(self.command_for(&self.host(&addresses)?))
    }
}

/// The placeholders TEMPLATE uses; an error for an unknown or unclosed one.
fn placeholders(template: &str) -> Result<Vec<&str>> {
    let mut out = Vec::new();
    let mut rest = template;
    loop {
        let open = rest.find('{');
        let close = rest.find('}');
        match (open, close) {
            (None, None) => return Ok(out),
            (Some(start), Some(end)) if start < end => {
                let key = &rest[start + 1..end];
                if !PLACEHOLDERS.contains(&key) {
                    bail!(
                        "unknown placeholder {{{key}}} in the ssh host (use {{fip}}, {{ip}}, {{address}} or {{name}})"
                    );
                }
                out.push(key);
                rest = &rest[end + 1..];
            }
            _ => bail!("unbalanced braces in the ssh host"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(host: &str) -> Settings {
        Settings {
            host: Some(host.into()),
            ..Settings::default()
        }
    }

    fn args(cmd: &Command) -> Vec<String> {
        cmd.get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn addresses_come_from_discovery_details() {
        let a = Addresses::from_details(&[
            ("FIP".into(), "192.0.2.7, 192.0.2.8".into()),
            ("IP".into(), "10.0.0.5 (private), fd00::5 (private)".into()),
        ]);
        assert_eq!(a.public, ["192.0.2.7", "192.0.2.8"]);
        assert_eq!(a.private, ["10.0.0.5", "fd00::5"]);
        assert_eq!(a.get("address"), Some("192.0.2.7"));
        let private_only = Addresses {
            private: vec!["10.0.0.5".into()],
            ..Addresses::default()
        };
        assert_eq!(private_only.get("address"), Some("10.0.0.5"));
        assert_eq!(private_only.get("fip"), None);
    }

    #[test]
    fn templates_are_filled_and_checked() {
        let known = Addresses {
            public: vec!["192.0.2.7".into()],
            private: vec!["10.0.0.5".into()],
        };
        let t = SshTarget::new(
            "web-1",
            &settings("{name}.example.com"),
            None,
            known.clone(),
            None,
        )
        .unwrap();
        assert_eq!(t.host(&known).unwrap(), "web-1.example.com");
        let t = SshTarget::new("web-1", &settings("{ip}"), None, known.clone(), None).unwrap();
        assert_eq!(t.host(&known).unwrap(), "10.0.0.5");
        assert!(!t.needs_lookup());
        let err = t.host(&Addresses::default()).unwrap_err();
        assert!(format!("{err:#}").contains("no fixed address"), "{err:#}");
        for bad in ["{nope}", "{fip", "fip}", "-oProxyCommand=x", "a b", ""] {
            assert!(
                SshTarget::new("x", &settings(bad), None, known.clone(), None).is_err(),
                "{bad}"
            );
        }
        // Addresses are only known for provider hosts.
        assert!(SshTarget::new("x", &settings("{fip}"), None, Addresses::default(), None).is_err());
        // A name that is not a host name does not reach ssh.
        let t = SshTarget::new("a@b", &settings("{name}"), None, known.clone(), None).unwrap();
        assert!(t.host(&known).is_err());
    }

    #[test]
    fn the_command_line_keeps_the_host_after_the_options() {
        let s = Settings {
            host: Some("db.example.com".into()),
            port: Some(2222),
            user: Some("admin".into()),
            identity: Some("/keys/id_ed25519".into()),
            jump: Some("bastion.example.com".into()),
            options: Some(vec!["StrictHostKeyChecking=accept-new".into()]),
        };
        let t = SshTarget::new("db", &s, None, Addresses::default(), None).unwrap();
        let cmd = t.command(&AtomicBool::new(false)).unwrap();
        assert_eq!(cmd.get_program(), "ssh");
        assert_eq!(
            args(&cmd),
            [
                "-p",
                "2222",
                "-l",
                "admin",
                "-i",
                "/keys/id_ed25519",
                "-J",
                "bastion.example.com",
                "-o",
                "StrictHostKeyChecking=accept-new",
                "--",
                "db.example.com"
            ]
        );
        for bad in [
            Settings {
                user: Some("-oProxyCommand=x".into()),
                ..settings("h")
            },
            Settings {
                port: Some(0),
                ..settings("h")
            },
            Settings {
                identity: Some("relative".into()),
                ..settings("h")
            },
            Settings {
                jump: Some("-x".into()),
                ..settings("h")
            },
            Settings {
                options: Some(vec!["-oProxyCommand=x".into()]),
                ..settings("h")
            },
            Settings {
                options: Some(vec!["Novalue".into()]),
                ..settings("h")
            },
        ] {
            assert!(
                SshTarget::new("x", &bad, None, Addresses::default(), None).is_err(),
                "{bad:?}"
            );
        }
    }
}
