//! `console`: open a remote console by name, from a URI, or from a picker.

mod adhoc;
mod run;
mod tui;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result};
use clap::{Args, CommandFactory, Parser, Subcommand};
use clap_complete::Shell;
use clap_complete::engine::{ArgValueCompleter, CompletionCandidate};
use clap_complete::env::{Bash, EnvCompleter, Zsh};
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
    #[arg(short, long, env = console_core::config::CONFIG_ENV, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Cmd>,
    #[command(flatten)]
    open: OpenArgs,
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
    /// oci://INSTANCE?profile=NAME
    #[arg(add = ArgValueCompleter::new(complete_names))]
    target: Option<String>,
    /// Never send keyboard or mouse input
    #[arg(short, long)]
    read_only: bool,
    /// The view to open (default: the console's first)
    #[arg(short, long, value_parser = parse_view)]
    view: Option<ViewKind>,
    /// Open TARGET without a configuration entry, as this type of console
    #[arg(short = 't', long = "type", value_parser = parse_kind)]
    kind: Option<Kind>,
    /// The VNC or RDP port
    #[arg(long)]
    port: Option<u16>,
    /// Accept an unencrypted VNC connection to a host that is not on
    /// loopback
    #[arg(long)]
    allow_remote: bool,
    /// User name, for consoles that take one
    #[arg(short, long)]
    username: Option<String>,
    /// The password itself. Other users can see it in the process list:
    /// prefer --password-file, --password-command or $CONSOLE_PASSWORD
    #[arg(short, long, env = "CONSOLE_PASSWORD", hide_env_values = true)]
    password: Option<String>,
    /// A file whose first line is the password (mode 0600)
    #[arg(long, conflicts_with_all = ["password", "password_command"])]
    password_file: Option<String>,
    /// A command that prints the password (`rbw get NAME`)
    #[arg(long, conflicts_with = "password")]
    password_command: Option<String>,
    /// Any other setting of a configuration entry, as KEY=VALUE (repeatable):
    /// -o cloud=prod -o quality=6
    #[arg(short = 'o', long = "option", value_name = "KEY=VALUE")]
    options: Vec<String>,
}

#[derive(Args, Debug)]
struct LsArgs {
    /// Names only, one per line
    #[arg(long, conflicts_with = "json")]
    names: bool,
    /// JSON, one object per console
    #[arg(long)]
    json: bool,
}

#[derive(Args, Debug)]
struct TuiArgs {
    /// Open every console read-only
    #[arg(short, long)]
    read_only: bool,
}

fn parse_view(s: &str) -> Result<ViewKind> {
    s.parse()
}

fn parse_kind(s: &str) -> Result<Kind> {
    s.parse()
}

fn main() -> ExitCode {
    clap_complete::CompleteEnv::with_factory(Cli::command)
        .var(COMPLETION_ENV)
        .bin("console")
        .completer("console")
        .complete();
    let cli = Cli::parse();
    let config = cli.config.as_deref();
    let result = match cli.command {
        Some(Cmd::Open(args)) => open(config, &args),
        Some(Cmd::Ls(args)) => ls(config, &args),
        Some(Cmd::Tui(args)) => Config::load(config).and_then(|c| tui::pick(c, args.read_only)),
        Some(Cmd::Completions { shell }) => completions(shell).map(|()| 0),
        None if cli.open.target.is_none() => {
            if cli.open.kind.is_some() {
                Err(anyhow::anyhow!("--type needs a target"))
            } else {
                Config::load(config).and_then(|c| tui::pick(c, cli.open.read_only))
            }
        }
        None => open(config, &cli.open),
    };
    match result {
        Ok(code) => ExitCode::from(u8::try_from(code.clamp(0, 255)).unwrap_or(1)),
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
    let config = if args.kind.is_some() || target.contains("://") {
        // Defaults still apply to an ad-hoc console.
        Config::load(config_path).unwrap_or_default()
    } else {
        Config::load(config_path)?
    };
    let console = adhoc::resolve(&config, target, args)?;
    Ok((console, config.tui))
}

const COMPLETION_ENV: &str = "CONSOLE_COMPLETE";

fn complete_names(prefix: &std::ffi::OsStr) -> Vec<CompletionCandidate> {
    let Some(prefix) = prefix.to_str() else {
        return Vec::new();
    };
    let args = std::env::args_os().collect::<Vec<_>>();
    let mut words = args.iter().skip_while(|arg| *arg != "--").skip(2);
    let mut config = None;
    while let Some(word) = words.next() {
        if word == "--" {
            break;
        }
        if word == "--config" || word == "-c" {
            config = words.next().map(PathBuf::from);
        } else if let Some(path) = word
            .to_str()
            .and_then(|word| word.strip_prefix("--config="))
        {
            config = Some(PathBuf::from(path));
        }
    }
    let Ok(config) = Config::load(config.as_deref()) else {
        return Vec::new();
    };
    config
        .names()
        .filter(|name| name.starts_with(prefix) && config.console(name).is_ok())
        .map(CompletionCandidate::new)
        .collect()
}

fn completions(shell: Shell) -> Result<()> {
    let mut out = std::io::stdout().lock();
    match shell {
        Shell::Bash => {
            Bash.write_registration(COMPLETION_ENV, "console", "console", "console", &mut out)?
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
            out.write_all(body.as_bytes())?;
            writeln!(
                out,
                "if [[ ${{funcstack[1]}} == _console ]]; then\n    _clap_dynamic_completer_console\nelse\n    {registration}\nfi"
            )?;
        }
        _ => clap_complete::generate(shell, &mut Cli::command(), "console", &mut out),
    }
    Ok(())
}

fn open(config: Option<&Path>, args: &OpenArgs) -> Result<i32> {
    let (console, settings) = resolve(config, args)?;
    let view = console.view(args.view)?.clone();
    run::session(&console, || tui::show(&console, &view, &settings))
}

fn ls(config: Option<&Path>, args: &LsArgs) -> Result<i32> {
    let config = Config::load(config)?;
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
    println!(
        "{:width$}  {:9}  {:16}  DESCRIPTION",
        "NAME", "TYPE", "VIEWS"
    );
    let mut bad = 0;
    for (name, console) in &rows {
        match console {
            Ok(c) => {
                let mut views = c
                    .views
                    .iter()
                    .map(|v| v.kind.as_str())
                    .collect::<Vec<_>>()
                    .join(",");
                if c.read_only {
                    views.push_str(" (ro)");
                }
                println!(
                    "{name:width$}  {:9}  {views:16}  {}",
                    c.kind.as_str(),
                    c.description.as_deref().unwrap_or("")
                );
            }
            Err(e) => {
                bad += 1;
                println!("{name:width$}  {:9}  {:16}  invalid: {e:#}", "?", "-");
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
    use super::*;

    #[test]
    fn the_command_line_is_consistent() {
        Cli::command().debug_assert();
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
