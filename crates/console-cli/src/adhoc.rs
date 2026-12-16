//! A console from the command line: a configuration entry with settings
//! changed, or one made up from a URI or `--type`.

use anyhow::{Context, Result, bail};
use console_core::config::{Config, Console, Entry, Kind, Target};
use console_core::endpoint::Secret;
use zeroize::Zeroizing;

use crate::OpenArgs;

/// The device in `scrcpy:SERIAL` or `adb:SERIAL`, the short form of an
/// ad-hoc Android console (the serial may itself hold a colon:
/// `scrcpy:10.0.0.5:5555`).
pub fn device_target(target: &str) -> Option<&str> {
    ["scrcpy:", "adb:"]
        .iter()
        .find_map(|prefix| target.strip_prefix(prefix))
        .filter(|serial| !serial.is_empty() && !serial.starts_with("//"))
}

/// Is TARGET written out, not the name of a configured console?
pub fn is_adhoc(target: &str) -> bool {
    target.contains("://") || device_target(target).is_some()
}

/// The console TARGET stands for, with the settings of ARGS applied.
pub fn resolve(config: &Config, target: &str, args: &OpenArgs) -> Result<Console> {
    let mut overrides = settings(&args.options)?;
    let (name, base) = if let Some(kind) = args.kind {
        (
            if kind == Kind::Pikvm {
                "PiKVM".into()
            } else {
                target.into()
            },
            entry_for(kind, target)?,
        )
    } else if let Some(serial) = device_target(target) {
        (serial.to_string(), entry_for(Kind::Scrcpy, serial)?)
    } else if target.contains("://") {
        from_uri(target, &mut overrides)?
    } else {
        let base = config.consoles.get(target).cloned().with_context(|| {
            format!(
                "no console called \"{target}\" in the configuration (for a host that is not configured: console --type vnc {target})"
            )
        })?;
        (target.to_string(), base)
    };
    if args.read_only {
        overrides.read_only = Some(true);
    }
    if let Some(port) = args.port {
        overrides.port = Some(u32::from(port));
    }
    if args.allow_remote {
        overrides.allow_remote = Some(true);
    }
    if args.username.is_some() {
        overrides.username.clone_from(&args.username);
    }
    if base.kind == Some(Kind::Pikvm) && args.password.is_some() {
        bail!("a PiKVM needs --password-file or --password-command");
    }
    let mut base = base;
    // A password given here replaces the configured one, of whatever kind.
    if args.password_file.is_some() || args.password_command.is_some() || args.password.is_some() {
        base.password_file = None;
        base.password_command = None;
    }
    overrides.password_file.clone_from(&args.password_file);
    overrides
        .password_command
        .clone_from(&args.password_command);
    let entry = overrides.over(&base);
    let mut console = entry
        .resolve(&name, &config.defaults)
        .with_context(|| format!("console \"{name}\""))
        .map_err(|e| {
            let message = format!("{e:#}");
            if message.contains("set allow_remote") {
                anyhow::anyhow!("{message} (--insecure on the command line)")
            } else {
                e
            }
        })?;
    if let Some(password) = &args.password {
        for view in &mut console.views {
            if let Target::Vnc(endpoint) | Target::Rdp(endpoint) = &mut view.target {
                endpoint.password = Some(Secret::Value(Zeroizing::new(password.clone())));
            }
        }
    }
    Ok(console)
}

/// The entry for `--type KIND TARGET`.
fn entry_for(kind: Kind, target: &str) -> Result<Entry> {
    let mut e = Entry {
        kind: Some(kind),
        ..Entry::default()
    };
    match kind {
        Kind::Pikvm => e.url = Some(target.to_string()),
        Kind::Vnc | Kind::Rdp | Kind::Ssh | Kind::Ipmi => e.host = Some(target.to_string()),
        Kind::Openstack => e.server = Some(target.to_string()),
        Kind::Oci => e.instance = Some(target.to_string()),
        Kind::Command => e.command = Some(target.to_string()),
        Kind::Scrcpy => e.serial = Some(target.to_string()),
    }
    Ok(e)
}

/// `vnc://[USER[:PASSWORD]@]HOST[:PORT]`, `openstack://SERVER?cloud=prod`,
/// `oci://INSTANCE?profile=prod`, `scrcpy://SERIAL?max_size=800`; query parameters are settings.
fn from_uri(uri: &str, overrides: &mut Entry) -> Result<(String, Entry)> {
    let url = url::Url::parse(uri).context("invalid console URI")?;
    let kind: Kind = url.scheme().parse()?;
    if kind == Kind::Pikvm {
        bail!("use --type pikvm with an HTTPS origin");
    }
    if kind == Kind::Command {
        bail!("a command cannot be given as a URI: use --type command");
    }
    let host = url
        .host_str()
        .filter(|h| !h.is_empty())
        .context("the URI names no host")?;
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    if !matches!(url.path(), "" | "/") {
        bail!("a console URI has no path");
    }
    if url.password().is_some() {
        bail!(
            "put the password in --password-file, --password-command or CONSOLE_PASSWORD, not in the URI"
        );
    }
    let mut entry = entry_for(kind, host)?;
    if kind == Kind::Scrcpy {
        // `scrcpy://10.0.0.5:5555`: the port belongs to the adb serial.
        if let Some(port) = url.port() {
            entry.serial = Some(format!("{host}:{port}"));
        }
        let pairs: Vec<String> = url.query_pairs().map(|(k, v)| format!("{k}={v}")).collect();
        *overrides = settings(&pairs)?.with_defaults(overrides);
        return Ok((entry.serial.clone().unwrap_or_default(), entry));
    }
    if !url.username().is_empty() {
        entry.username = Some(url.username().to_string());
    }
    if let Some(port) = url.port() {
        if !matches!(kind, Kind::Vnc | Kind::Rdp | Kind::Ssh | Kind::Ipmi) {
            bail!("only vnc://, rdp://, ssh:// and ipmi:// URIs take a port");
        }
        entry.port = Some(u32::from(port));
    }
    let pairs: Vec<String> = url.query_pairs().map(|(k, v)| format!("{k}={v}")).collect();
    let query = settings(&pairs)?;
    if query.start_command.is_some()
        || query.stop_command.is_some()
        || query.wait_for.is_some()
        || query.wait_timeout.is_some()
        || query.extra_commands.is_some()
    {
        bail!(
            "set start_command, stop_command, wait_for and extra_commands in trusted configuration or with --option"
        );
    }
    if query.identity_command.is_some() {
        bail!("set identity_command in trusted configuration or with --option");
    }
    *overrides = query.with_defaults(overrides);
    Ok((host.to_string(), entry))
}

/// `KEY=VALUE` settings as an entry. A value is read as TOML when it is
/// valid TOML (`true`, `6`, `["vnc"]`) and as a string otherwise.
fn settings(pairs: &[String]) -> Result<Entry> {
    let mut table = toml::Table::new();
    for pair in pairs {
        let (key, value) = pair
            .split_once('=')
            .with_context(|| format!("\"{pair}\" is not KEY=VALUE"))?;
        let key = key.trim().replace('-', "_");
        if key == "type" {
            bail!("use --type to set the type");
        }
        let value = toml::from_str::<toml::Table>(&format!("v = {value}"))
            .ok()
            .and_then(|mut t| t.remove("v"))
            .unwrap_or_else(|| toml::Value::String(value.to_string()));
        table.insert(key, value);
    }
    toml::Value::Table(table)
        .try_into()
        .context("invalid setting")
}

#[cfg(test)]
mod tests {
    use super::*;
    use console_core::config::ViewKind;
    use console_core::endpoint::VncSource;

    fn args(target: &str) -> OpenArgs {
        OpenArgs {
            target: Some(target.into()),
            ..OpenArgs::default()
        }
    }

    fn scrcpy_options(console: &Console) -> console_core::scrcpy::Options {
        let view = console.view(Some(ViewKind::Vnc)).unwrap();
        let Target::Vnc(endpoint) = &view.target else {
            panic!("{:?}", view.target);
        };
        let VncSource::Scrcpy(options) = &endpoint.source else {
            panic!("{:?}", endpoint.source);
        };
        options.clone()
    }

    #[test]
    fn android_devices_are_opened_by_serial_in_every_ad_hoc_form() {
        let config = Config::default();
        for target in [
            "scrcpy:R58M123",
            "adb:R58M123",
            "scrcpy://R58M123",
            "adb://R58M123",
        ] {
            assert!(is_adhoc(target), "{target}");
            let console = resolve(&config, target, &OpenArgs::default()).unwrap();
            assert_eq!(console.kind, Kind::Scrcpy, "{target}");
            assert_eq!(scrcpy_options(&console).serial.as_deref(), Some("R58M123"));
        }
        // A wireless device's serial holds a colon.
        let console = resolve(&config, "scrcpy:10.0.0.5:5555", &OpenArgs::default()).unwrap();
        assert_eq!(
            scrcpy_options(&console).serial.as_deref(),
            Some("10.0.0.5:5555")
        );
        let console = resolve(&config, "scrcpy://10.0.0.5:5555", &OpenArgs::default()).unwrap();
        assert_eq!(
            scrcpy_options(&console).serial.as_deref(),
            Some("10.0.0.5:5555")
        );
        // Settings in the query, and --type.
        let console = resolve(
            &config,
            "scrcpy://R58M123?max_size=640&adb_server=10.0.0.2:5037",
            &OpenArgs::default(),
        )
        .unwrap();
        let options = scrcpy_options(&console);
        assert_eq!(options.max_size, Some(640));
        assert_eq!(options.adb_server, "10.0.0.2:5037");
        let mut typed = args("R58M123");
        typed.kind = Some(Kind::Scrcpy);
        let console = resolve(&config, "R58M123", &typed).unwrap();
        assert_eq!(scrcpy_options(&console).serial.as_deref(), Some("R58M123"));
        // A configured console called like the prefix is not hijacked.
        assert!(!is_adhoc("scrcpy"));
        assert!(!is_adhoc("scrcpy:"));
    }

    #[test]
    fn rdp_uri_resolves_to_the_terminal_viewer() {
        let console = resolve(
            &Config::default(),
            "rdp://operator@[::1]:13389",
            &OpenArgs {
                read_only: true,
                ..OpenArgs::default()
            },
        )
        .unwrap();
        let view = console.view(Some(ViewKind::Rdp)).unwrap();
        let Target::Rdp(endpoint) = &view.target else {
            panic!("expected a terminal RDP view")
        };
        let VncSource::Rdp(rdp) = &endpoint.source else {
            panic!("expected an RDP source")
        };
        assert_eq!((rdp.host.as_str(), rdp.port), ("::1", 13389));
        assert_eq!(endpoint.username.as_deref(), Some("operator"));
        assert!(endpoint.read_only && endpoint.view_only);
    }

    fn vnc(c: &Console) -> &console_core::VncEndpoint {
        match &c.views[0].target {
            Target::Vnc(e) => e,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_vnc_uri_is_a_direct_console() {
        let c = resolve(&Config::default(), "vnc://me@127.0.0.1:5901", &args("")).unwrap();
        let VncSource::Direct(d) = &vnc(&c).source else {
            panic!()
        };
        assert_eq!((d.host.as_str(), d.port), ("127.0.0.1", 5901));
        assert_eq!(vnc(&c).username.as_deref(), Some("me"));
        assert!(resolve(&Config::default(), "vnc://u:pw@127.0.0.1", &args("")).is_err());
        let err = resolve(&Config::default(), "vnc://10.1.1.1", &args("")).unwrap_err();
        assert!(format!("{err:#}").contains("--insecure"), "{err:#}");
        let c = resolve(
            &Config::default(),
            "vnc://10.1.1.1?allow_remote=true",
            &args(""),
        )
        .unwrap();
        assert!(vnc(&c).unencrypted_remote());
    }

    #[test]
    fn a_uri_cannot_carry_commands() {
        for query in [
            "start_command=echo",
            "extra_commands=[{name=\"x\",command=\"true\"}]",
        ] {
            let uri = format!("vnc://127.0.0.1?{query}");
            let err = resolve(&Config::default(), &uri, &args("")).unwrap_err();
            assert!(format!("{err:#}").contains("trusted"), "{err:#}");
        }
    }

    #[test]
    fn provider_uris_take_settings_as_query_parameters() {
        let c = resolve(
            &Config::default(),
            "openstack://web-1?cloud=prod&views=[\"log\"]",
            &args(""),
        )
        .unwrap();
        assert_eq!(c.name, "web-1");
        assert_eq!(c.views[0].kind, ViewKind::Log);
        let Target::OpenstackSerial { console, .. } = &c.views[0].target else {
            panic!()
        };
        assert_eq!(console.cloud.as_deref(), Some("prod"));
        assert!(resolve(&Config::default(), "oci://db:22", &args("")).is_err());
        assert!(resolve(&Config::default(), "ftp://x", &args("")).is_err());
    }

    #[test]
    fn the_type_flag_and_the_password_flags() {
        let mut a = args("10.0.0.2");
        a.kind = Some(Kind::Vnc);
        a.allow_remote = true;
        a.username = Some("xx".into());
        a.password = Some("hunter2".into());
        let c = resolve(&Config::default(), "10.0.0.2", &a).unwrap();
        let e = vnc(&c);
        assert_eq!(
            e.password.as_ref().unwrap().read().unwrap().as_str(),
            "hunter2"
        );
        assert!(!format!("{c:?}").contains("hunter2"));
    }

    #[test]
    fn a_configured_ssh_section_survives_the_overrides() {
        let config = Config::parse(
            "[consoles.kvm]\ntype = \"pikvm\"\nurl = \"https://kvm.example\"\npassword_command = \"true\"\n\n[consoles.kvm.ssh]\nhost = \"{name}\"\n",
            std::path::Path::new("c.toml"),
        )
        .unwrap();
        let c = resolve(&config, "kvm", &args("kvm")).unwrap();
        assert!(c.view(Some(ViewKind::Ssh)).is_ok(), "{:?}", c.views);
    }

    #[test]
    fn configured_consoles_take_overrides() {
        let config = Config::parse(
            "[consoles.lab]\ntype = \"vnc\"\nport = 5901\npassword_file = \"/run/pw\"\n",
            std::path::Path::new("c.toml"),
        )
        .unwrap();
        let mut a = args("lab");
        a.read_only = true;
        a.password_command = Some("rbw get lab".into());
        a.options = vec!["quality=3".into()];
        let c = resolve(&config, "lab", &a).unwrap();
        let e = vnc(&c);
        assert!(e.read_only && e.view_only && e.quality == Some(3));
        assert_eq!(e.password, Some(Secret::Command("rbw get lab".into())));
        assert!(resolve(&config, "nope", &args("nope")).is_err());
        let mut a = args("lab");
        a.options = vec!["type=oci".into()];
        assert!(resolve(&config, "lab", &a).is_err());
    }
}
