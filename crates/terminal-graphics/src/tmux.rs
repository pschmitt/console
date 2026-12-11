//! Client metadata for the window containing the application's tmux pane.

use std::env;
use std::process::{Command, Stdio};

/// The tmux server and clients currently displaying the pane's window.
#[derive(Debug, PartialEq, Eq)]
pub struct Viewers {
    pub sixel: bool,
    pub clients: Vec<Client>,
}

/// Terminal capabilities reported by one attached tmux client.
#[derive(Debug, PartialEq, Eq)]
pub struct Client {
    pub id: String,
    pub activity: u64,
    pub cell: Option<(u16, u16)>,
    pub term: String,
    pub version: String,
    pub features: String,
}

impl Client {
    /// Whether tmux reports this terminal feature.
    pub fn has_feature(&self, feature: &str) -> bool {
        self.features.split(',').any(|value| value == feature)
    }

    /// Whether the client is Kitty or advertises TermuxPP via XTVERSION.
    pub fn kitty_or_termuxpp(&self) -> bool {
        self.version.starts_with("kitty")
            || self.version.starts_with("TermuxPP")
            || self.term.contains("kitty")
    }
}

impl Viewers {
    /// The client that most recently used the window.
    pub fn active(&self) -> Option<&Client> {
        self.clients.iter().max_by_key(|client| client.activity)
    }
}

/// Read tmux metadata without sending a query to the terminal input stream.
pub fn query() -> Option<Viewers> {
    env::var_os("TMUX")?;
    let pane = env::var("TMUX_PANE").ok()?;
    let window = run(&[
        "display-message",
        "-p",
        "-t",
        &pane,
        "#{window_id} #{sixel_support}",
    ])?;
    let (window, sixel) = window.trim_end().split_once(' ')?;
    let clients = run(&[
        "list-clients",
        "-F",
        "#{window_id}\t#{client_pid}:#{client_tty}\t#{client_activity}\t#{client_cell_width}\t#{client_cell_height}\t#{client_termname}\t#{client_termtype}\t#{client_termfeatures}",
    ])?;
    Some(Viewers {
        sixel: sixel == "1",
        clients: parse_clients(&clients, window),
    })
}

fn run(args: &[&str]) -> Option<String> {
    let output = Command::new("tmux")
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

fn parse_clients(clients: &str, window: &str) -> Vec<Client> {
    let mut clients: Vec<_> = clients
        .lines()
        .filter_map(|line| {
            let fields: Vec<_> = line.split('\t').collect();
            let [id, tty, activity, width, height, term, version, features] = fields[..] else {
                return None;
            };
            if id != window {
                return None;
            }
            let cell = width
                .parse::<u16>()
                .ok()
                .zip(height.parse::<u16>().ok())
                .filter(|&(width, height)| width > 0 && height > 0);
            Some(Client {
                id: tty.to_owned(),
                activity: activity.parse().ok()?,
                cell,
                term: term.to_owned(),
                version: version.to_owned(),
                features: features.to_owned(),
            })
        })
        .collect();
    clients.sort_unstable_by(|a, b| a.id.cmp(&b.id));
    clients
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_clients_on_the_window_even_without_cell_metrics() {
        let clients = parse_clients(
            concat!(
                "@4\t2:/dev/pts/2\t19\t8\t16\txterm-kitty\tkitty(0.50)\tRGB\n",
                "@4\t3:/dev/pts/3\t20\t0\t\txterm-256color\tTermuxPP(1)\tRGB\n",
                "@9\t4:/dev/pts/4\t99\t8\t16\txterm\t\tsixel\n",
            ),
            "@4",
        );
        let viewers = Viewers {
            sixel: true,
            clients,
        };
        assert_eq!(viewers.clients.len(), 2);
        let active = viewers.active().unwrap();
        assert_eq!(active.cell, None);
        assert!(active.kitty_or_termuxpp());
        assert!(!active.has_feature("sixel"));
    }
}
