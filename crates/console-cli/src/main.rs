//! `console`: open a remote console by name, from a URI, or from a picker.

mod adhoc;
mod discover;
mod icons;
mod run;
mod tui;

use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result};
use clap::builder::{PossibleValue, PossibleValuesParser, TypedValueParser};
use clap::{Args, CommandFactory, Parser, Subcommand, ValueHint};
use clap_complete::Shell;
use clap_complete::engine::{ArgValueCompleter, CompletionCandidate};
use clap_complete::env::{Bash, EnvCompleter, Fish, Zsh};
use console_core::config::{Config, Console, Kind, ViewKind};

/// Open remote consoles: VNC and RDP endpoints, the serial, log and graphical
/// consoles of OpenStack servers and OCI instances, and any command that
/// runs on a terminal.
///
/// Without a target, a picker lists the consoles of the configuration
/// (`$XDG_CONFIG_HOME/console/config.toml`, after `/etc/console/config.toml`).
#[derive(Parser, Debug)]
#[command(name = "console", version)]
struct Cli {
    /// The configuration file to use instead of the system's and the user's
    #[arg(short, long, env = console_core::config::CONFIG_ENV, global = true, value_hint = ValueHint::FilePath)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Cmd>,
    #[command(flatten)]
    open: OpenArgs,
    #[command(flatten)]
    project: ProjectArgs,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Open a console (the same as `console TARGET`, for a console named
    /// like a subcommand)
    Open(OpenArgs),
    /// List the configured consoles
    #[command(alias = "list")]
    Ls(LsArgs),
    /// Pick a console from a list (the default without a target)
    Tui(TuiArgs),
    /// List the Android devices the adb server knows (open one with
    /// `console scrcpy:SERIAL`)
    Devices(DevicesArgs),
    /// Print shell completions
    Completions {
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
}

#[derive(Args, Debug, Clone, Default)]
struct OpenArgs {
    /// A console of the configuration; with --type, the host, server,
    /// instance or command; or a URI: vnc://[USER@]HOST[:PORT],
    /// rdp://[USER@]HOST[:PORT], openstack://SERVER?cloud=NAME,
    /// oci://INSTANCE?profile=NAME, scrcpy://SERIAL (an Android device
    /// through adb; also scrcpy:SERIAL)
    #[arg(add = ArgValueCompleter::new(complete_names))]
    target: Option<String>,
    /// Never send keyboard or mouse input
    #[arg(short, long)]
    read_only: bool,
    /// The mode to open the console in, one of its views (default: its
    /// first)
    #[arg(
        short = 'm',
        long = "mode",
        value_name = "MODE",
        value_parser = view_parser(),
        add = ArgValueCompleter::new(complete_views)
    )]
    view: Option<ViewKind>,
    /// Open the graphical view (shorthand for --mode vnc)
    #[arg(long, group = "view_flag", conflicts_with = "view")]
    vnc: bool,
    /// Open a PiKVM's video and keyboard (shorthand for --mode pikvm)
    #[arg(long, group = "view_flag", conflicts_with = "view")]
    pikvm: bool,
    /// Open the RDP view (shorthand for --mode rdp)
    #[arg(long, group = "view_flag", conflicts_with = "view")]
    rdp: bool,
    /// Open the serial console (shorthand for --mode serial)
    #[arg(long, group = "view_flag", conflicts_with = "view")]
    serial: bool,
    /// Open the console log (shorthand for --mode log)
    #[arg(
        long,
        visible_alias = "logs",
        group = "view_flag",
        conflicts_with = "view"
    )]
    log: bool,
    /// Open an SSH session (shorthand for --mode ssh)
    #[arg(long, group = "view_flag", conflicts_with = "view")]
    ssh: bool,
    /// Open TARGET without a configuration entry, as this type of console
    #[arg(short = 't', long = "type", value_parser = kind_parser())]
    kind: Option<Kind>,
    /// The VNC or RDP port
    #[arg(long)]
    port: Option<u16>,
    /// Accept an unencrypted VNC connection to a host that is not on
    /// loopback
    #[arg(long = "insecure", alias = "allow-remote")]
    allow_remote: bool,
    #[command(flatten)]
    display: DisplayArgs,
    /// User name, for consoles that take one
    #[arg(short, long)]
    username: Option<String>,
    /// The password itself. Other users can see it in the process list:
    /// prefer --password-file, --password-command or $CONSOLE_PASSWORD
    #[arg(short, long, env = "CONSOLE_PASSWORD", hide_env_values = true)]
    password: Option<String>,
    /// A file whose first line is the password (mode 0600)
    #[arg(long, conflicts_with_all = ["password", "password_command"], value_hint = ValueHint::FilePath)]
    password_file: Option<String>,
    /// A command that prints the password (`rbw get NAME`)
    #[arg(long, conflicts_with = "password")]
    password_command: Option<String>,
    /// Any other setting of a configuration entry, as KEY=VALUE (repeatable):
    /// -o cloud=prod -o quality=6
    #[arg(short = 'o', long = "option", value_name = "KEY=VALUE", add = ArgValueCompleter::new(complete_options))]
    options: Vec<String>,
}

impl OpenArgs {
    fn requested_view(&self) -> Option<ViewKind> {
        self.view_flag().or(self.view)
    }

    /// The view a shorthand flag (`--vnc`, `--ssh`, ...) asks for.
    fn view_flag(&self) -> Option<ViewKind> {
        [
            (self.vnc || self.pikvm, ViewKind::Vnc),
            (self.rdp, ViewKind::Rdp),
            (self.serial, ViewKind::Serial),
            (self.log, ViewKind::Log),
            (self.ssh, ViewKind::Ssh),
        ]
        .into_iter()
        .find_map(|(set, view)| set.then_some(view))
    }
}

#[derive(Args, Debug)]
struct DevicesArgs {
    /// The adb server, HOST:PORT (default: $ANDROID_ADB_SERVER_ADDRESS and
    /// $ANDROID_ADB_SERVER_PORT, else 127.0.0.1:5037)
    #[arg(long, value_name = "HOST:PORT")]
    adb_server: Option<String>,
    /// Serials only, one per line
    #[arg(long)]
    names: bool,
}

#[derive(Args, Debug)]
struct LsArgs {
    /// Names only, one per line
    #[arg(long, conflicts_with = "json")]
    names: bool,
    /// JSON, one object per console
    #[arg(long)]
    json: bool,
    /// Ask the `[discover]` sources again first, and wait for them
    #[arg(long)]
    refresh: bool,
}

#[derive(Args, Debug, Clone, Default)]
struct ProjectArgs {
    /// Picker only: list the servers of this OpenStack project (name or ID),
    /// and none of the configured consoles
    #[arg(
        long,
        value_name = "PROJECT",
        add = ArgValueCompleter::new(complete_projects)
    )]
    os_project: Option<String>,
    /// The cloud of clouds.yaml for --os-project (default: $OS_CLOUD, else the
    /// configured one)
    #[arg(
        long,
        value_name = "CLOUD",
        requires = "os_project",
        add = ArgValueCompleter::new(complete_clouds)
    )]
    os_cloud: Option<String>,
    /// Picker only: open it with this search typed into its filter
    #[arg(short, long, value_name = "TEXT", add = ArgValueCompleter::new(complete_names))]
    query: Option<String>,
    /// Picker only: list the consoles of this group only
    #[arg(short, long, value_name = "GROUP", add = ArgValueCompleter::new(complete_groups))]
    group: Option<String>,
}

#[derive(Args, Debug)]
struct TuiArgs {
    #[command(flatten)]
    project: ProjectArgs,
    #[command(flatten)]
    display: DisplayArgs,
    /// Open every console read-only
    #[arg(short, long)]
    read_only: bool,
}

#[derive(Args, Debug, Clone, Default)]
struct DisplayArgs {
    /// Hide the title and shortcuts in graphical views
    #[arg(long, visible_aliases = ["full", "fs"], overrides_with = "no_fullscreen")]
    fullscreen: bool,
    /// Show the title and shortcuts in graphical views
    #[arg(long, visible_aliases = ["no-full", "no-fs"], overrides_with = "fullscreen")]
    no_fullscreen: bool,
}

impl DisplayArgs {
    fn fullscreen(&self, configured: Option<bool>) -> bool {
        self.fullscreen || (!self.no_fullscreen && configured.unwrap_or(true))
    }
}

fn view_parser() -> impl TypedValueParser<Value = ViewKind> {
    PossibleValuesParser::new(ViewKind::ALL.map(|view| {
        let value = PossibleValue::new(view.as_str());
        if view == ViewKind::Vnc {
            // A PiKVM's graphical view is its KVM.
            value.aliases(["graphical", "pikvm"])
        } else {
            value
        }
    }))
    .try_map(|value| value.parse())
}

fn kind_parser() -> impl TypedValueParser<Value = Kind> {
    PossibleValuesParser::new(
        Kind::ALL.map(|kind| {
            PossibleValue::new(kind.as_str()).help(icons::label(kind, icons::enabled()))
        }),
    )
    .try_map(|value| value.parse())
}

fn main() -> ExitCode {
    clap_complete::CompleteEnv::with_factory(Cli::command)
        .var(COMPLETION_ENV)
        .bin("console")
        .completer("console")
        .complete();
    let cli = Cli::parse();
    console_core::viewer::clean_up_on_hangup();
    let config = cli.config.as_deref();
    let result = match cli.command {
        Some(Cmd::Open(args)) => open(config, &args),
        Some(Cmd::Ls(args)) => ls(config, &args),
        Some(Cmd::Tui(args)) => pick(config, &args.project, args.read_only, &args.display),
        Some(Cmd::Devices(args)) => devices(&args).map(|()| 0),
        Some(Cmd::Completions { shell }) => completions(shell).map(|()| 0),
        None if cli.open.target.is_some() && cli.project.os_project.is_some() => Err(
            anyhow::anyhow!("--os-project lists a project in the picker: give no target"),
        ),
        None if cli.open.target.is_some() && cli.project.query.is_some() => Err(anyhow::anyhow!(
            "--query searches the picker: give no target"
        )),
        None if cli.open.target.is_some() && cli.project.group.is_some() => Err(anyhow::anyhow!(
            "--group narrows the picker: give no target"
        )),
        None if cli.open.target.is_none() => {
            if let Some(view) = cli.open.view_flag() {
                Err(anyhow::anyhow!("--{} needs a target", view.as_str()))
            } else if cli.open.kind.is_some() {
                Err(anyhow::anyhow!("--type needs a target"))
            } else {
                pick(config, &cli.project, cli.open.read_only, &cli.open.display)
            }
        }
        None => open(config, &cli.open),
    };
    // The terminal went away under us: its pictures go with it, and nothing
    // is left to read an error.
    if console_core::viewer::hung_up() {
        return ExitCode::from(129);
    }
    match result {
        Ok(code) => ExitCode::from(u8::try_from(code.clamp(0, 255)).unwrap_or(1)),
        Err(e) if e.is::<console_core::terminal::Quit>() => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("console: {e:#}");
            ExitCode::from(1)
        }
    }
}

/// The console ARGS name, from the configuration or made up on the spot.
fn resolve(
    config_path: Option<&Path>,
    args: &OpenArgs,
) -> Result<(Console, console_core::config::TuiSettings)> {
    let target = args.target.as_deref().context("no console given")?;
    if args.password.is_some() && std::env::var_os("CONSOLE_PASSWORD").is_none() {
        eprintln!(
            "console: warning: --password is visible to other users; prefer --password-file, --password-command or CONSOLE_PASSWORD"
        );
    }
    let config = if args.kind.is_some() || adhoc::is_adhoc(target) {
        // Defaults still apply to an ad-hoc console.
        Config::load(config_path).unwrap_or_default()
    } else {
        let config = Config::load(config_path)?;
        let (found, _) = discover::cached(&config);
        if found.consoles.contains_key(target) || config.discover.is_empty() {
            found
        } else {
            // A host that appeared since the providers were last asked.
            let all: Vec<String> = config.discover.keys().cloned().collect();
            eprintln!("console: \"{target}\" is not known yet: discovering hosts…");
            discover::update(&config, &all)
        }
    };
    let console = adhoc::resolve(&config, target, args)?;
    Ok((console, config.tui))
}

/// A completion must not wait long for an adb server that is not there.
const ADB_COMPLETION_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(800);

const COMPLETION_ENV: &str = "CONSOLE_COMPLETE";

#[derive(Default)]
struct CompletionContext {
    config: Option<PathBuf>,
    kind: Option<Kind>,
    target: Option<String>,
    /// The view `--mode` or a shorthand (`--vnc`, `--ssh`, ...) asks for.
    view: Option<ViewKind>,
    /// `--pikvm` (only PiKVMs) or `--vnc` (no PiKVM): both are the graphical
    /// view, of different things.
    pikvm: Option<bool>,
    /// The cloud `--os-cloud` names.
    os_cloud: Option<String>,
}

impl CompletionContext {
    fn read() -> Self {
        let args = std::env::args_os().collect::<Vec<_>>();
        let Some(dash) = args.iter().position(|arg| arg == "--") else {
            return Self::default();
        };
        let cursor = std::env::var("_CLAP_COMPLETE_INDEX")
            .ok()
            .and_then(|n| n.parse::<usize>().ok());
        let words = &args[dash + 1..];
        let mut context = Self::default();
        let mut words = words.iter().enumerate().skip(1);
        while let Some((index, word)) = words.next() {
            if Some(index) == cursor {
                continue;
            }
            let Some(word) = word.to_str() else { continue };
            if word == "--" {
                context.target = words
                    .find(|(index, _)| Some(*index) != cursor)
                    .and_then(|(_, word)| word.to_str())
                    .map(str::to_string);
                break;
            }
            let (flag, inline) = word
                .split_once('=')
                .map_or((word, None), |(key, value)| (key, Some(value)));
            let value = match flag {
                "--config" | "-c" | "--type" | "-t" | "--mode" | "-m" | "--option" | "-o"
                | "--port" | "--username" | "-u" | "--password" | "-p" | "--password-file"
                | "--password-command" | "--os-project" | "--os-cloud" => inline.or_else(|| {
                    words
                        .next()
                        .and_then(|(i, v)| (Some(i) != cursor).then(|| v.to_str()).flatten())
                }),
                _ => None,
            };
            match flag {
                "--config" | "-c" => context.config = value.map(PathBuf::from),
                "--os-cloud" => context.os_cloud = value.map(str::to_string),
                "--os-project" => {}
                "--type" | "-t" => context.kind = value.and_then(|v| v.parse().ok()),
                "--mode" | "-m" => {
                    context.view = value.and_then(|v| v.parse().ok());
                    context.pikvm = match value {
                        Some("pikvm") => Some(true),
                        Some("vnc") => Some(false),
                        _ => None,
                    };
                }
                "--vnc" | "--pikvm" | "--rdp" | "--serial" | "--log" | "--logs" | "--ssh" => {
                    let name = &flag[2..];
                    context.pikvm = match name {
                        "pikvm" => Some(true),
                        "vnc" => Some(false),
                        _ => None,
                    };
                    context.view = if name == "pikvm" {
                        Some(ViewKind::Vnc)
                    } else {
                        name.trim_end_matches('s').parse().ok()
                    };
                }
                _ if !word.starts_with('-') && word != "open" => context.target = Some(word.into()),
                _ => {}
            }
        }
        context
    }

    fn load(&self) -> Option<Config> {
        let config = Config::load(self.config.as_deref()).ok()?;
        Some(discover::cached(&config).0)
    }

    fn kind(&self) -> Option<Kind> {
        self.kind.or_else(|| {
            let target = self.target.as_deref()?;
            if adhoc::device_target(target).is_some() {
                return Some(Kind::Scrcpy);
            }
            if let Some((scheme, _)) = target.split_once("://") {
                return scheme.parse().ok();
            }
            self.load()?.consoles.get(target)?.kind
        })
    }
}

/// The groups of the configured consoles.
fn complete_groups(prefix: &std::ffi::OsStr) -> Vec<CompletionCandidate> {
    let Some(prefix) = prefix.to_str() else {
        return Vec::new();
    };
    let Some(config) = CompletionContext::read().load() else {
        return Vec::new();
    };
    config
        .names()
        .filter_map(|name| config.console(name).ok()?.group)
        .filter(|group| group.starts_with(prefix))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .map(CompletionCandidate::new)
        .collect()
}

fn complete_names(prefix: &std::ffi::OsStr) -> Vec<CompletionCandidate> {
    let Some(prefix) = prefix.to_str() else {
        return Vec::new();
    };
    let context = CompletionContext::read();
    if context.kind == Some(Kind::Scrcpy) {
        // The attached devices, with their models.
        let server = console_core::scrcpy::adb::default_server();
        let found = console_core::scrcpy::devices_blocking(&server, ADB_COMPLETION_TIMEOUT);
        return found
            .unwrap_or_default()
            .into_iter()
            .filter(|device| device.serial.starts_with(prefix))
            .map(|device| {
                let help = device.model.unwrap_or(device.state);
                CompletionCandidate::new(device.serial).help(Some(help.into()))
            })
            .collect();
    }
    if context.kind.is_some() {
        return Vec::new();
    }
    let Some(config) = context.load() else {
        return Vec::new();
    };
    config
        .names()
        .filter(|name| name.starts_with(prefix))
        .filter_map(|name| {
            let console = config.console(name).ok()?;
            // With a view asked for, only the consoles that have it.
            if let Some(view) = context.view
                && console.view(Some(view)).is_err()
            {
                return None;
            }
            if context
                .pikvm
                .is_some_and(|pikvm| pikvm != (console.kind == Kind::Pikvm))
            {
                return None;
            }
            Some(
                CompletionCandidate::new(name)
                    .help(Some(icons::label(console.kind, icons::enabled()).into())),
            )
        })
        .collect()
}

fn complete_views(prefix: &std::ffi::OsStr) -> Vec<CompletionCandidate> {
    let Some(prefix) = prefix.to_str() else {
        return Vec::new();
    };
    let context = CompletionContext::read();
    let named = context
        .kind
        .is_none()
        .then(|| context.load()?.console(context.target.as_deref()?).ok())
        .flatten();
    let views = named.map_or_else(
        || {
            context
                .kind()
                .map_or_else(|| ViewKind::ALL.to_vec(), |kind| kind.views().to_vec())
        },
        |console| console.views.into_iter().map(|view| view.kind).collect(),
    );
    views
        .into_iter()
        .map(ViewKind::as_str)
        .filter(|view| view.starts_with(prefix))
        .map(CompletionCandidate::new)
        .collect()
}

fn complete_clouds(prefix: &std::ffi::OsStr) -> Vec<CompletionCandidate> {
    let Some(prefix) = prefix.to_str() else {
        return Vec::new();
    };
    let config = CompletionContext::read().load().unwrap_or_default();
    console_core::search::clouds(&config)
        .into_iter()
        .filter(|cloud| cloud.starts_with(prefix))
        .map(CompletionCandidate::new)
        .collect()
}

/// The projects the last global search found, of the `--os-cloud` (else
/// `$OS_CLOUD`) cloud when one is given.
fn complete_projects(prefix: &std::ffi::OsStr) -> Vec<CompletionCandidate> {
    let Some(prefix) = prefix.to_str() else {
        return Vec::new();
    };
    let cloud = CompletionContext::read()
        .os_cloud
        .or_else(|| std::env::var("OS_CLOUD").ok().filter(|c| !c.is_empty()));
    let Some(path) = console_core::search::Results::path() else {
        return Vec::new();
    };
    let mut seen = std::collections::BTreeSet::new();
    console_core::search::Results::load(&path)
        .projects
        .into_iter()
        .filter(|p| cloud.as_ref().is_none_or(|cloud| &p.cloud == cloud))
        .filter(|p| p.name.starts_with(prefix) && seen.insert(p.name.clone()))
        .map(|p| CompletionCandidate::new(p.name).help(Some(p.cloud.into())))
        .collect()
}

fn complete_options(prefix: &std::ffi::OsStr) -> Vec<CompletionCandidate> {
    let Some(prefix) = prefix.to_str() else {
        return Vec::new();
    };
    let kind = CompletionContext::read().kind();
    if let Some((key, value)) = prefix.split_once('=') {
        if key == "cloud" {
            return complete_clouds(value.as_ref())
                .into_iter()
                .map(|cloud| {
                    let cloud = cloud.get_value().to_string_lossy();
                    CompletionCandidate::new(format!("{key}={cloud}"))
                })
                .collect();
        }
        let values: &[&str] = match key {
            "keymap" => &["de", "us"],
            "read_only" | "view_only" | "resize_remote" | "allow_remote" | "allow_insecure"
            | "keep" | "close_others" => &["true", "false"],
            _ => &[],
        };
        return values
            .iter()
            .filter(|candidate| candidate.starts_with(value))
            .map(|candidate| CompletionCandidate::new(format!("{key}={candidate}")))
            .collect();
    }
    console_core::config::Entry::setting_names(kind)
        .into_iter()
        .filter(|setting| setting.starts_with(prefix))
        .map(|setting| CompletionCandidate::new(format!("{setting}=")))
        .collect()
}

fn completions(shell: Shell) -> Result<()> {
    let mut out = std::io::stdout().lock();
    match shell {
        Shell::Bash => {
            Bash.write_registration(COMPLETION_ENV, "console", "console", "console", &mut out)?
        }
        Shell::Fish => {
            Fish.write_registration(COMPLETION_ENV, "console", "console", "console", &mut out)?
        }
        Shell::Zsh => {
            use std::io::Write;
            let mut script = Vec::new();
            Zsh.write_registration(COMPLETION_ENV, "console", "console", "console", &mut script)?;
            let script = String::from_utf8(script)?;
            // A completion loaded from fpath must complete this very invocation.
            let registration = "compdef _clap_dynamic_completer_console console";
            let body = script
                .strip_suffix(registration)
                .or_else(|| script.strip_suffix(&format!("{registration}\n")))
                .context("unexpected Zsh completion registration")?;
            // As in rworker, distinguish the display label from the text inserted.
            let icon_chars = Kind::ALL.map(icons::glyph).join("");
            let describe = "_describe -V 'values' other";
            let (before, after) = body
                .split_once(describe)
                .context("unexpected Zsh completion renderer")?;
            out.write_all(before.as_bytes())?;
            writeln!(
                out,
                r#"{{
            local -a matches labels plain
            local value="" desc="" icon="" provider="" result=1
            for completion in "${{other[@]}}"; do
                value="${{completion%%:*}}"
                desc="${{completion#*:}}"
                icon="${{desc%% *}}"
                if [[ "$desc" != "$completion" && "$icon" == [{icon_chars}] ]]; then
                    provider="${{desc#* }}"
                    matches+=("$value")
                    if [[ "$provider" == "$value" ]]; then
                        labels+=("$icon $value")
                    else
                        labels+=("$icon $value -- $provider")
                    fi
                else
                    plain+=("$completion")
                fi
            done
            if (( ${{#matches}} )); then
                compadd -d labels -a matches && result=0
            fi
            if (( ${{#plain}} )); then
                _describe -V 'values' plain && result=0
            fi
            return $result
        }}"#
            )?;
            out.write_all(after.as_bytes())?;
            writeln!(
                out,
                "if [[ ${{funcstack[1]}} == _console ]]; then\n    _clap_dynamic_completer_console\nelse\n    {registration}\nfi"
            )?;
        }
        _ => clap_complete::generate(shell, &mut Cli::command(), "console", &mut out),
    }
    Ok(())
}

fn pick(
    config: Option<&Path>,
    project: &ProjectArgs,
    read_only: bool,
    display: &DisplayArgs,
) -> Result<i32> {
    let config = match &project.os_project {
        // Works without a configuration file; its defaults apply if there.
        Some(name) => console_core::discovery::project_config(
            &Config::load(config)?,
            project.os_cloud.as_deref(),
            name,
        )?,
        None => Config::load(config)?,
    };
    let fullscreen = display.fullscreen(config.tui.fullscreen);
    tui::pick(
        config,
        read_only,
        fullscreen,
        project.query.as_deref(),
        project.group.as_deref(),
    )
}

fn open(config: Option<&Path>, args: &OpenArgs) -> Result<i32> {
    let (mut console, settings) = resolve(config, args)?;
    let requested = args.requested_view();
    console.view(requested)?;
    run::prompt_for_password(&mut console)?;
    let view = console.view(requested)?;
    run::unlock_view(view, run::unlock_rbw)?;
    tui::show(
        &console,
        view,
        &settings,
        args.display.fullscreen(settings.fullscreen),
    )
}

/// How long the adb server gets to list its devices.
const ADB_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// The attached Android devices.
fn devices(args: &DevicesArgs) -> Result<()> {
    let server = args
        .adb_server
        .clone()
        .unwrap_or_else(console_core::scrcpy::adb::default_server);
    let devices = console_core::scrcpy::devices_blocking(&server, ADB_TIMEOUT)?;
    if args.names {
        for device in &devices {
            println!("{}", device.serial);
        }
        return Ok(());
    }
    let width = devices
        .iter()
        .map(|d| d.serial.len())
        .max()
        .unwrap_or(6)
        .max(6);
    println!("{:width$}  {:12}  MODEL", "SERIAL", "STATE");
    for device in &devices {
        println!(
            "{:width$}  {:12}  {}",
            device.serial,
            device.state,
            device.model.as_deref().unwrap_or("")
        );
    }
    Ok(())
}

fn ls(config: Option<&Path>, args: &LsArgs) -> Result<i32> {
    let config = Config::load(config)?;
    let config = if args.refresh {
        let all: Vec<String> = config.discover.keys().cloned().collect();
        discover::update(&config, &all)
    } else {
        // Listing never waits for a provider.
        let cache = discover::cache();
        for source in cache.missing(&config) {
            eprintln!("console: discovery {source}: nothing cached yet (use --refresh)");
        }
        discover::cached(&config).0
    };
    let mut rows = Vec::new();
    for name in config.names() {
        rows.push((name.to_string(), config.console(name)));
    }
    if args.names {
        for (name, _) in &rows {
            println!("{name}");
        }
        return Ok(0);
    }
    if args.json {
        for (name, console) in &rows {
            let line = match console {
                Ok(c) => format!(
                    "{{\"name\":{},\"type\":{},\"views\":[{}],\"read_only\":{},\"description\":{}}}",
                    json_str(name),
                    json_str(c.kind.as_str()),
                    c.views
                        .iter()
                        .map(|v| json_str(v.kind.as_str()))
                        .collect::<Vec<_>>()
                        .join(","),
                    c.read_only,
                    c.description.as_deref().map_or("null".into(), json_str),
                ),
                Err(e) => format!(
                    "{{\"name\":{},\"error\":{}}}",
                    json_str(name),
                    json_str(&format!("{e:#}"))
                ),
            };
            println!("{line}");
        }
        return Ok(0);
    }
    let width = rows.iter().map(|(n, _)| n.len()).max().unwrap_or(4).max(4);
    let icons = icons::enabled();
    let type_width = if icons { 11 } else { 9 };
    let color = std::env::var_os("NO_COLOR").is_none()
        && (std::env::var_os("FORCE_COLOR").is_some_and(|value| value == "1")
            || std::io::stdout().is_terminal()
                && std::env::var_os("TERM").is_none_or(|term| term != "dumb"));
    let paint = |text: &str, sgr: &str| {
        if color && !text.is_empty() {
            format!("\x1b[{sgr}m{text}\x1b[0m")
        } else {
            text.to_owned()
        }
    };
    let heading = format!(
        "{:width$}  {:type_width$}  {:16}  DESCRIPTION",
        "NAME", "TYPE", "VIEWS"
    );
    println!("{}", paint(&heading, "1"));
    let mut bad = 0;
    for (name, console) in &rows {
        let name = paint(&format!("{name:width$}"), "1");
        match console {
            Ok(c) => {
                let views = c
                    .views
                    .iter()
                    .map(|v| match (c.kind, v.kind) {
                        (Kind::Pikvm, ViewKind::Vnc) => "mjpeg",
                        (Kind::Scrcpy, ViewKind::Vnc) => "screen",
                        (_, kind) => kind.as_str(),
                    })
                    .collect::<Vec<_>>()
                    .join(",");
                let mode = if c.read_only { " (ro)" } else { "" };
                let padding = " ".repeat(16usize.saturating_sub(views.len() + mode.len()));
                let (icon, label_width) = if icons {
                    (
                        format!("{} ", paint(icons::glyph(c.kind), icons::palette(c.kind).1)),
                        type_width - 2,
                    )
                } else {
                    (String::new(), type_width)
                };
                let provider = c.kind.as_str();
                println!(
                    "{name}  {icon}{provider:label_width$}  {}{}{padding}  {}",
                    paint(&views, "2"),
                    paint(mode, "33"),
                    c.description.as_deref().unwrap_or("")
                );
            }
            Err(e) => {
                bad += 1;
                println!(
                    "{name}  {:type_width$}  {:16}  {}",
                    "?",
                    "-",
                    paint(&format!("invalid: {e:#}"), "31")
                );
            }
        }
    }
    Ok(i32::from(bad > 0))
}

/// A JSON string literal.
fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn fullscreen_preferences_and_cli_overrides() {
        let implicit = Cli::try_parse_from(["console"]).unwrap();
        assert!(implicit.open.display.fullscreen(None));
        assert!(!implicit.open.display.fullscreen(Some(false)));
        for flag in ["--fullscreen", "--full", "--fs"] {
            let cli = Cli::try_parse_from(["console", flag]).unwrap();
            assert!(cli.open.display.fullscreen(Some(false)));
        }
        for flag in ["--no-fullscreen", "--no-full", "--no-fs"] {
            let cli = Cli::try_parse_from(["console", "tui", flag]).unwrap();
            let Some(Cmd::Tui(tui)) = cli.command else {
                panic!("expected tui");
            };
            assert!(!tui.display.fullscreen(Some(true)));
        }
        let cli = Cli::try_parse_from(["console", "--fs", "--no-fs"]).unwrap();
        assert!(!cli.open.display.fullscreen(None));
    }

    use super::*;

    #[test]
    fn the_command_line_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn vnc_shorthand_selects_the_same_view_in_both_open_forms() {
        let cli = Cli::try_parse_from(["console", "--vnc", "web-1"]).unwrap();
        assert_eq!(cli.open.requested_view(), Some(ViewKind::Vnc));
        let cli = Cli::try_parse_from(["console", "open", "web-1", "--vnc"]).unwrap();
        assert!(
            matches!(cli.command, Some(Cmd::Open(args)) if args.requested_view() == Some(ViewKind::Vnc))
        );
        assert!(Cli::try_parse_from(["console", "--vnc", "--mode", "serial", "web-1"]).is_err());
        for flag in ["--mode", "-m"] {
            let cli = Cli::try_parse_from(["console", flag, "ssh", "web-1"]).unwrap();
            assert_eq!(cli.open.requested_view(), Some(ViewKind::Ssh), "{flag}");
        }
        assert!(Cli::try_parse_from(["console", "--vnc", "--ssh", "web-1"]).is_err());
        for (flag, view) in [
            ("--pikvm", ViewKind::Vnc),
            ("--rdp", ViewKind::Rdp),
            ("--serial", ViewKind::Serial),
            ("--log", ViewKind::Log),
            ("--logs", ViewKind::Log),
            ("--ssh", ViewKind::Ssh),
        ] {
            let cli = Cli::try_parse_from(["console", flag, "web-1"]).unwrap();
            assert_eq!(cli.open.requested_view(), Some(view), "{flag}");
        }
    }

    #[test]
    fn json_strings_are_escaped() {
        assert_eq!(json_str("a\"b\\c\n"), r#""a\"b\\c\u000a""#);
    }

    #[test]
    fn a_target_or_a_subcommand() {
        let cli = Cli::try_parse_from(["console", "-r", "web-1"]).unwrap();
        assert!(cli.command.is_none() && cli.open.read_only);
        assert_eq!(cli.open.target.as_deref(), Some("web-1"));
        for args in [
            ["console", "--os-project", "lab"].as_slice(),
            &["console", "tui", "--os-project=lab", "--os-cloud", "prod"],
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            let project = match cli.command {
                Some(Cmd::Tui(tui)) => tui.project,
                _ => cli.project,
            };
            assert_eq!(project.os_project.as_deref(), Some("lab"));
        }
        assert!(Cli::try_parse_from(["console", "--os-cloud", "prod"]).is_err());
        for args in [
            ["console", "-q", "edge", "-g", "fra"].as_slice(),
            &["console", "tui", "--query=edge", "--group", "fra"],
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            let project = match cli.command {
                Some(Cmd::Tui(tui)) => tui.project,
                _ => cli.project,
            };
            assert_eq!(project.query.as_deref(), Some("edge"));
            assert_eq!(project.group.as_deref(), Some("fra"));
        }
        let cli = Cli::try_parse_from(["console", "ls", "--json"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Cmd::Ls(LsArgs { json: true, .. }))
        ));
        // A flag before the subcommand does not turn it into a target.
        for argv in [
            ["console", "--config", "c.toml", "ls"],
            ["console", "ls", "--config", "c.toml"],
        ] {
            let cli = Cli::try_parse_from(argv).unwrap();
            assert!(matches!(cli.command, Some(Cmd::Ls(_))), "{argv:?}");
            assert_eq!(cli.config.as_deref(), Some(Path::new("c.toml")));
        }
        let cli = Cli::try_parse_from(["console", "-c", "c.toml", "-r", "web-1"]).unwrap();
        assert!(cli.command.is_none() && cli.open.read_only);
        let cli = Cli::try_parse_from(["console", "open", "ls"]).unwrap();
        assert!(matches!(cli.command, Some(Cmd::Open(ref a)) if a.target.as_deref() == Some("ls")));
        let cli =
            Cli::try_parse_from(["console", "--type", "vnc", "-u", "me", "10.0.0.2"]).unwrap();
        assert_eq!(cli.open.kind, Some(Kind::Vnc));
    }
}
