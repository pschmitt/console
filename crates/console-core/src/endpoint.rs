//! Checked endpoints of a graphical console, and the secrets they use.

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use zeroize::Zeroizing;

/// The default RFB port.
pub const VNC_PORT: u16 = 5900;
/// A password is a few bytes; refuse anything larger.
const PASSWORD_FILE_MAX: u64 = 4096;
/// How long a `password_command` may take.
const PASSWORD_COMMAND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Where a password comes from. It is read when a session starts, so that a
/// restart reads it again, and never appears in a message or an error.
#[derive(Clone, PartialEq, Eq)]
pub enum Secret {
    /// A file, of which the first line is used. It must belong to the user
    /// (or root) and be readable by nobody else.
    File(PathBuf),
    /// A command run with `sh -c`; the first line of its output is used
    /// (`rbw get vnc-host`, `cat /run/secrets/vnc`).
    Command(String),
    /// The password itself, from the command line or the environment; never
    /// from a configuration file.
    Value(Zeroizing<String>),
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::File(p) => f.debug_tuple("File").field(p).finish(),
            Self::Command(c) => f.debug_tuple("Command").field(c).finish(),
            Self::Value(_) => f.write_str("Value(<redacted>)"),
        }
    }
}

impl Secret {
    /// Read a secret without letting a command write to the terminal.
    pub fn read_silent(&self) -> Result<Zeroizing<String>> {
        match self {
            Self::Command(command) => run_output_command(command, "password command", false),
            _ => self.read(),
        }
    }

    /// The secret's value (its first line).
    pub fn read(&self) -> Result<Zeroizing<String>> {
        match self {
            Self::File(path) => read_password_file(path),
            Self::Command(command) => run_password_command(command),
            Self::Value(v) => {
                if v.is_empty() {
                    bail!("the password is empty");
                }
                Ok(v.clone())
            }
        }
    }
}

/// Where a graphical console comes from, and how the viewer's settings apply
/// to it. The settings are the same for every source; what differs is how the
/// RFB byte stream is obtained.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VncEndpoint {
    pub source: VncSource,
    /// The password, read when the session starts.
    pub password: Option<Secret>,
    /// A user name, for the sources that take one (not classic VNC).
    pub username: Option<String>,
    /// Start without forwarding the keyboard and mouse (`Ctrl+T` toggles).
    pub view_only: bool,
    /// Never forward the keyboard and mouse; `Ctrl+T` does nothing.
    pub read_only: bool,
    /// Tight JPEG quality, 0 to 9.
    pub quality: Option<u8>,
    /// Tight compression level, 0 to 9.
    pub compression: Option<u8>,
    /// Ask the remote desktop to take the size of the pane.
    pub resize_remote: bool,
    /// The guest's keyboard layout; the local console's when not set.
    pub keymap: Option<crate::vnc::keymap::Layout>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VncSource {
    /// A PiKVM accessed over HTTPS.
    PiKvm(crate::pikvm::Options),
    /// A server's BMC, through its web KVM.
    Bmc(crate::bmc::Options),
    /// An RDP desktop accessed over TLS.
    Rdp(crate::config::RdpEndpoint),
    /// A host and port that speak plain RFB.
    Direct(DirectVnc),
    /// The Nova noVNC console of a server, reached with a fresh single-use
    /// token each time the session starts.
    OpenStack(OpenStackConsole),
    /// The graphical console of an OCI instance, reached through a private
    /// Unix socket that an `ssh` tunnel listens on.
    Oci(OciConsole),
    /// An Android device's screen, through the adb server and scrcpy.
    Scrcpy(crate::scrcpy::Options),
}

/// A direct VNC endpoint, independent of any cloud provider: a host and port
/// that speak plain RFB.
///
/// RFB is not encrypted and its password authentication is weak, so the
/// endpoint must be a loopback address (an SSH tunnel or a local proxy)
/// unless `allow_remote` was set on purpose.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectVnc {
    pub host: String,
    pub port: u16,
    /// The endpoint is not a loopback address, and says so.
    pub allow_remote: bool,
}

/// An OpenStack server whose console the dashboard opens natively: the
/// `openstack` client yields a short-lived console URL, and the WebSocket to
/// the console proxy named by it carries the bytes. Nothing listens locally
/// and the URL (a bearer token) is never written anywhere.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenStackConsole {
    /// Server name or ID (not a secret).
    pub server: String,
    /// An entry of `clouds.yaml`; the `OS_*` variables apply without one.
    pub cloud: Option<String>,
    pub clouds_file: Option<PathBuf>,
    /// Extra CA certificates for a console proxy with a private CA.
    pub ca_file: Option<PathBuf>,
    /// Accept a plain `ws://` console proxy that is not on loopback.
    pub allow_insecure: bool,
    /// The `openstack` client to run (PATH by default).
    pub openstack_bin: Option<PathBuf>,
    /// Project ID to work in, when it is not the cloud's own.
    pub project_id: Option<String>,
}

impl OpenStackConsole {
    /// Checked settings from the configuration: absolute paths, a server and
    /// cloud that cannot be taken for command-line options.
    pub fn from_parameters(
        server: String,
        cloud: Option<String>,
        clouds_file: Option<String>,
        ca_file: Option<String>,
        allow_insecure: bool,
        openstack_bin: Option<String>,
    ) -> Result<Self> {
        let path = |what: &str, v: Option<String>| -> Result<Option<PathBuf>> {
            v.map(|v| {
                let p = PathBuf::from(&v);
                if v.is_empty() || v.contains('\0') || !p.is_absolute() {
                    bail!("{what} must be an absolute path");
                }
                Ok(p)
            })
            .transpose()
        };
        let console = Self {
            server,
            cloud,
            clouds_file: path("clouds_file", clouds_file)?,
            ca_file: path("ca_file", ca_file)?,
            allow_insecure,
            openstack_bin: path("openstack_bin", openstack_bin)?,
            project_id: None,
        };
        let mut check = crate::openstack::Options::new(console.server.clone());
        check.cloud.clone_from(&console.cloud);
        check.validate().map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok(console)
    }

    /// The same console in the project with this ID.
    pub fn with_project(mut self, project_id: Option<String>) -> Result<Self> {
        self.project_id = project_id;
        self.options()
            .validate()
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok(self)
    }

    /// Options for the OpenStack module. The `openstack` client runs as the
    /// user who started sudo when the dashboard runs as root through it.
    pub fn options(&self) -> crate::openstack::Options {
        let mut o = crate::openstack::Options::new(self.server.clone());
        o.cloud.clone_from(&self.cloud);
        o.clouds_file.clone_from(&self.clouds_file);
        o.ca_file.clone_from(&self.ca_file);
        o.allow_insecure = self.allow_insecure;
        o.openstack_bin.clone_from(&self.openstack_bin);
        o.project_id.clone_from(&self.project_id);
        o.run_as = crate::openstack::RunAs::from_sudo_env();
        o
    }
}

/// An OCI instance whose graphical console the dashboard opens natively.
/// The module creates a console connection, tunnels the VNC port into a
/// private socket (mode 0600, in a 0700 directory) and deletes the connection
/// again; no TCP port is opened on this machine and no key or token appears
/// in a command line. OCI serves one console client at a time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OciConsole {
    /// Instance display name or OCID (not a secret).
    pub instance: String,
    /// RSA private key (`<identity>.pub` must exist); `~/.ssh/id_rsa` when absent.
    pub identity: Option<PathBuf>,
    /// Command that prints an RSA public key whose private key is in the SSH agent.
    pub identity_command: Option<String>,
    /// Size of the throwaway RSA key made when there is no key to use.
    pub rsa_bits: Option<u32>,
    pub config_file: Option<PathBuf>,
    pub cli_rc_file: Option<PathBuf>,
    pub profile: Option<String>,
    pub compartment_id: Option<String>,
    /// Keep the console connection on exit instead of deleting it.
    pub keep: bool,
    /// Legacy setting, ignored. Conflicting OCI console connections are replaced.
    pub keep_others: bool,
}

impl OciConsole {
    /// Checked settings from the configuration: absolute paths, names that
    /// cannot be taken for command-line options.
    pub fn from_parameters(p: OciSettings) -> Result<Self> {
        let path = |what: &str, v: Option<String>, tilde: bool| -> Result<Option<PathBuf>> {
            v.map(|v| {
                let ok = !v.is_empty()
                    && !v.contains('\0')
                    && (Path::new(&v).is_absolute() || (tilde && v.starts_with("~/")));
                if !ok {
                    bail!("{what} must be an absolute path");
                }
                Ok(PathBuf::from(v))
            })
            .transpose()
        };
        let name = |what: &str, v: &str| -> Result<()> {
            if v.is_empty() || v.starts_with('-') || v.chars().any(char::is_control) {
                bail!("{what} must not be empty, start with \"-\" or contain control characters");
            }
            Ok(())
        };
        name("instance", &p.instance)?;
        for (what, v) in [
            ("profile", &p.profile),
            ("compartment_id", &p.compartment_id),
        ] {
            if let Some(v) = v {
                name(what, v)?;
            }
        }
        let identity = path("identity", p.identity, true)?;
        if let Some(command) = &p.identity_command {
            if identity.is_some() {
                bail!("set either identity or identity_command");
            }
            if command.trim().is_empty() {
                bail!("identity_command must not be empty");
            }
        }
        if identity
            .as_ref()
            .is_some_and(|i| i.starts_with("/nix/store"))
        {
            bail!("identity must not be in the Nix store (it is world-readable)");
        }
        if let Some(bits) = p.rsa_bits
            && !crate::oci::RSA_BITS_RANGE.contains(&bits)
        {
            bail!(
                "rsa_bits must be between {} and {}",
                crate::oci::RSA_BITS_RANGE.start(),
                crate::oci::RSA_BITS_RANGE.end()
            );
        }
        Ok(Self {
            identity,
            identity_command: p.identity_command,
            rsa_bits: p.rsa_bits,
            config_file: path("config_file", p.config_file, false)?,
            cli_rc_file: path("cli_rc_file", p.cli_rc_file, false)?,
            instance: p.instance,
            profile: p.profile,
            compartment_id: p.compartment_id,
            keep: p.keep,
            keep_others: p.keep_others,
        })
    }

    /// Options for the OCI module.
    pub fn options(&self) -> crate::oci::vnc::VncOptions {
        crate::oci::vnc::VncOptions {
            oci: crate::oci::Options {
                instance: self.instance.clone(),
                identity: self.identity.clone(),
                identity_command: self.identity_command.clone(),
                rsa_bits: self.rsa_bits,
                config_file: self.config_file.clone(),
                cli_rc_file: self.cli_rc_file.clone(),
                profile: self.profile.clone(),
                compartment_id: self.compartment_id.clone(),
                keep: self.keep,
                keep_others: self.keep_others,
                ..Default::default()
            },
            runtime_dir: None,
        }
    }
}

/// The unchecked OCI settings of a configuration entry.
#[derive(Debug, Default, Clone)]
pub struct OciSettings {
    pub instance: String,
    pub identity: Option<String>,
    pub identity_command: Option<String>,
    /// Size of the throwaway RSA key made when there is no key to use.
    pub rsa_bits: Option<u32>,
    pub config_file: Option<String>,
    pub cli_rc_file: Option<String>,
    pub profile: Option<String>,
    pub compartment_id: Option<String>,
    pub keep: bool,
    /// Legacy setting, ignored. Conflicting OCI console connections are replaced.
    pub keep_others: bool,
}

impl VncEndpoint {
    /// Is the connection one that leaves the machine unencrypted? For a
    /// direct endpoint that is a non-loopback host; for OpenStack, only a
    /// console proxy without TLS is accepted when `allow_insecure` is set,
    /// and without it the module refuses one.
    pub fn unencrypted_remote(&self) -> bool {
        match &self.source {
            VncSource::Direct(d) => !d.is_local(),
            VncSource::OpenStack(o) => o.allow_insecure,
            // A private Unix socket, then SSH through the provider's bastion.
            VncSource::Oci(_)
            | VncSource::PiKvm(_)
            | VncSource::Bmc(_)
            | VncSource::Rdp(_)
            | VncSource::Scrcpy(_) => false,
        }
    }

    /// What the pane says while it starts. Never a URL or a token.
    pub fn first_step(&self) -> String {
        match &self.source {
            VncSource::Direct(d) => format!("connecting to {}", d.address()),
            VncSource::OpenStack(_) => "asking OpenStack for a console URL".into(),
            VncSource::Rdp(rdp) => format!("connecting to the RDP desktop at {}", rdp.host),
            VncSource::PiKvm(p) => format!("connecting to the PiKVM at {}", p.host),
            VncSource::Bmc(b) => format!("connecting to the BMC at {}", b.host),
            VncSource::Scrcpy(o) => format!("connecting to {} through adb", o.label()),
            VncSource::Oci(_) => {
                "requesting an OCI console connection (this can take a minute)".into()
            }
        }
    }
}

impl DirectVnc {
    /// Is the endpoint reachable without leaving this machine?
    pub fn is_local(&self) -> bool {
        host_is_loopback(&self.host)
    }

    /// `host:port`, with an IPv6 literal in brackets.
    pub fn address(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    /// The address to connect to. Without `allow_remote` the host is
    /// resolved here and every answer has to be a loopback address, so that a
    /// name which stops pointing at this machine is refused instead of
    /// followed; the connection then goes to the resolved address, not to
    /// the name again.
    pub async fn resolve(&self) -> Result<String> {
        if self.allow_remote && !self.is_local() {
            return Ok(self.address());
        }
        let mut found = tokio::net::lookup_host((self.host.as_str(), self.port))
            .await
            .map_err(|e| anyhow::anyhow!("cannot resolve the VNC host: {e}"))?
            .collect::<Vec<SocketAddr>>();
        if found.is_empty() || found.iter().any(|a| !a.ip().is_loopback()) {
            bail!(
                "the VNC host does not resolve to a loopback address (set allow_remote only if an unencrypted connection is acceptable)"
            );
        }
        // IPv4 first: a tunnel is usually bound to 127.0.0.1.
        found.sort_by_key(|a| a.is_ipv6());
        Ok(found[0].to_string())
    }
}

pub(crate) fn host_is_loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// A host name or an IP literal, nothing else: no scheme, path, credentials,
/// port or query, which is how a provider URL would sneak in.
pub(crate) fn valid_host(host: &str) -> bool {
    if host.parse::<IpAddr>().is_ok() {
        return true;
    }
    !host.is_empty()
        && host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
}

pub(crate) fn check_vnc_numbers(quality: Option<u8>, compression: Option<u8>) -> Result<()> {
    for (what, v) in [("quality", quality), ("compression", compression)] {
        if v.is_some_and(|v| v > 9) {
            bail!("{what} must be between 0 and 9");
        }
    }
    Ok(())
}

pub(crate) fn check_keymap(name: Option<&str>) -> Result<Option<crate::vnc::keymap::Layout>> {
    let Some(name) = name else { return Ok(None) };
    crate::vnc::keymap::Layout::parse(name)
        .map(Some)
        .with_context(|| format!("unsupported keymap \"{name}\": use \"de\" or \"us\""))
}

pub(crate) fn check_password_file(file: &str) -> Result<PathBuf> {
    let path = expand_tilde(file);
    if file.is_empty() || file.contains('\0') || !path.is_absolute() {
        bail!("password_file must be an absolute path");
    }
    if path.starts_with("/nix/store") {
        bail!("password_file must not be in the Nix store (it is world-readable)");
    }
    Ok(path)
}

/// `~/x` as a path in the home directory; anything else as it is.
pub(crate) fn expand_tilde(path: &str) -> PathBuf {
    match (path.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) if !home.is_empty() => Path::new(&home).join(rest),
        _ => PathBuf::from(path),
    }
}

/// The password of an endpoint (`None` when the endpoint has none).
pub fn read_vnc_password(endpoint: &VncEndpoint) -> Result<Option<Zeroizing<String>>> {
    endpoint.password.as_ref().map(Secret::read).transpose()
}

/// Run a password command and take the first line of what it prints. Its
/// output never appears in an error; its own errors go to stderr as usual.
fn run_password_command(command: &str) -> Result<Zeroizing<String>> {
    run_output_command(command, "password command", true)
}

/// Read a public key from the vault without writing its private key to disk.
pub(crate) fn run_identity_command(command: &str) -> Result<Zeroizing<String>> {
    run_output_command(command, "identity_command", false)
}

fn run_output_command(command: &str, what: &str, show_stderr: bool) -> Result<Zeroizing<String>> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(if show_stderr {
            Stdio::inherit()
        } else {
            Stdio::null()
        })
        .spawn()
        .with_context(|| format!("cannot run the {what}"))?;
    let mut stdout = child
        .stdout
        .take()
        .with_context(|| format!("no output from the {what}"))?;
    let reader = std::thread::spawn(move || {
        let mut buf = Zeroizing::new(Vec::new());
        let _ = (&mut stdout)
            .take(PASSWORD_FILE_MAX + 1)
            .read_to_end(&mut buf);
        buf
    });
    let end = std::time::Instant::now() + PASSWORD_COMMAND_TIMEOUT;
    let status = loop {
        if let Some(status) = child
            .try_wait()
            .with_context(|| format!("waiting for the {what}"))?
        {
            break status;
        }
        if std::time::Instant::now() >= end {
            let _ = child.kill();
            let _ = child.wait();
            bail!("the {what} did not finish in time");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let buf = reader.join().unwrap_or_default();
    if !status.success() {
        bail!("the {what} failed ({status})");
    }
    if buf.len() as u64 > PASSWORD_FILE_MAX {
        bail!("the {what} printed too much");
    }
    let text =
        std::str::from_utf8(&buf).map_err(|_| anyhow::anyhow!("the {what} did not print text"))?;
    let first = text.lines().next().unwrap_or_default();
    if first.is_empty() {
        bail!("the {what} printed nothing");
    }
    Ok(Zeroizing::new(first.to_string()))
}

fn read_password_file(path: &Path) -> Result<zeroize::Zeroizing<String>> {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .with_context(|| format!("VNC password file {} is not readable", path.display()))?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        bail!("VNC password file {} is not a regular file", path.display());
    }
    if meta.mode() & 0o077 != 0 {
        bail!(
            "VNC password file {} is accessible to other users (use mode 0600)",
            path.display()
        );
    }
    let euid = unsafe { libc::geteuid() };
    let sudo_uid = (euid == 0)
        .then(|| std::env::var("SUDO_UID").ok()?.parse::<u32>().ok())
        .flatten();
    if meta.uid() != euid && meta.uid() != 0 && Some(meta.uid()) != sudo_uid {
        bail!(
            "VNC password file {} belongs to another user",
            path.display()
        );
    }
    if meta.len() > PASSWORD_FILE_MAX {
        bail!("VNC password file {} is too large", path.display());
    }
    let mut buf = zeroize::Zeroizing::new(Vec::with_capacity(meta.len() as usize));
    (&mut file)
        .take(PASSWORD_FILE_MAX + 1)
        .read_to_end(&mut buf)
        .with_context(|| format!("cannot read VNC password file {}", path.display()))?;
    let text = std::str::from_utf8(&buf)
        .map_err(|_| anyhow::anyhow!("VNC password file {} is not text", path.display()))?;
    let first = text.lines().next().unwrap_or_default();
    if first.is_empty() {
        bail!("VNC password file {} is empty", path.display());
    }
    Ok(zeroize::Zeroizing::new(first.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_file_checks_mode_type_and_content() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pw");
        std::fs::write(&file, "hunter2\r\nsecond line\n").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = format!("{:#}", read_password_file(&file).unwrap_err());
        assert!(err.contains("accessible to other users") && !err.contains("hunter2"));
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(read_password_file(&file).unwrap().as_str(), "hunter2");
        std::fs::write(&file, "\n").unwrap();
        assert!(read_password_file(&file).is_err());
        std::fs::write(&file, vec![b'a'; 5000]).unwrap();
        assert!(read_password_file(&file).is_err());
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(read_password_file(&link).is_err());
        assert!(read_password_file(dir.path()).is_err());
    }

    #[test]
    fn password_command_takes_the_first_line_and_hides_failures() {
        let s = Secret::Command("printf 'hunter2\\nmore\\n'".into());
        assert_eq!(s.read().unwrap().as_str(), "hunter2");
        let err = format!(
            "{:#}",
            Secret::Command("echo hunter2; exit 3".into())
                .read()
                .unwrap_err()
        );
        assert!(err.contains("failed") && !err.contains("hunter2"), "{err}");
        assert!(Secret::Command("true".into()).read().is_err());
    }

    #[test]
    fn secrets_never_show_in_debug_output() {
        let s = Secret::Value(Zeroizing::new("hunter2".into()));
        assert!(!format!("{s:?}").contains("hunter2"));
        assert_eq!(s.read().unwrap().as_str(), "hunter2");
    }

    #[test]
    fn silent_password_command_hides_failure_output() {
        let secret =
            Secret::Command("printf 'secret-marker'; printf 'secret-marker' >&2; exit 1".into());
        let error = format!("{:#}", secret.read_silent().unwrap_err());
        assert!(!error.contains("secret-marker"));
    }
}
