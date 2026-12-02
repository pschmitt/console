//! The servers of OpenStack projects, from the `openstack` client.

use std::collections::BTreeMap;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::thread;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use serde_json::Value;

use super::{RunAs, check_word, drop_privileges, run_cli};
use crate::config::Entry;
use crate::discovery::{Host, Slot, Source, background};
use crate::endpoint::{OpenStackConsole, valid_host};
use crate::ssh::Addresses;

const TIMEOUT: Duration = Duration::from_secs(120);
const MAX_LIST: u64 = 16 * 1024 * 1024;
/// How many projects are asked about at the same time.
const PARALLEL: usize = 4;

struct Cli<'a> {
    entry: &'a Entry,
    run_as: Option<RunAs>,
    cancel: &'a AtomicBool,
}

impl Cli<'_> {
    /// `openstack ... ARGS -f json`, for PROJECT or the cloud's own one.
    fn list(&self, project: Option<&str>, args: &[&str]) -> Result<Vec<Value>> {
        let what = format!("openstack {}", args.join(" "));
        match self.json(project, args)? {
            Value::Array(items) => Ok(items),
            _ => Err(anyhow!("{what}: the output is not a JSON list")),
        }
    }

    /// `openstack ... ARGS -f json`, parsed.
    fn json(&self, project: Option<&str>, args: &[&str]) -> Result<Value> {
        let bin = self.entry.openstack_bin.as_deref().unwrap_or("openstack");
        let mut cmd = Command::new(bin);
        if let Some(cloud) = &self.entry.cloud {
            check_word(cloud, "cloud", 128)?;
            cmd.arg("--os-cloud").arg(cloud);
        }
        if let Some(project) = project {
            cmd.arg("--os-project-id").arg(project);
        }
        cmd.args(args).args(["-f", "json"]);
        if let Some(file) = &self.entry.clouds_file {
            cmd.env("OS_CLIENT_CONFIG_FILE", crate::config::expand(file));
        }
        if let Some(run_as) = &self.run_as {
            drop_privileges(&mut cmd, run_as);
        }
        background(&mut cmd);
        let what = format!("openstack {}", args.join(" "));
        let _slot = Slot::take(self.cancel)?;
        let out =
            run_cli(cmd, TIMEOUT, self.cancel, MAX_LIST).map_err(|e| anyhow!("{what}: {e}"))?;
        serde_json::from_slice::<Value>(&out).map_err(|_| anyhow!("{what}: the output is not JSON"))
    }
}

/// The floating and fixed addresses of CONSOLE's server, for an SSH session.
/// Read-only; ends early once CANCEL is set.
pub(crate) fn addresses(console: &OpenStackConsole, cancel: &AtomicBool) -> Result<Addresses> {
    let path =
        |p: &Option<std::path::PathBuf>| p.as_ref().map(|p| p.to_string_lossy().into_owned());
    let entry = Entry {
        cloud: console.cloud.clone(),
        clouds_file: path(&console.clouds_file),
        openstack_bin: path(&console.openstack_bin),
        ..Entry::default()
    };
    check_word(&console.server, "server", 255)?;
    let cli = Cli {
        entry: &entry,
        run_as: RunAs::from_sudo_env(),
        cancel,
    };
    let project = console.project_id.as_deref();
    let (server, floating) = thread::scope(|scope| {
        let floating = scope.spawn(|| {
            cli.list(project, &["floating", "ip", "list"])
                .unwrap_or_default()
        });
        let server = cli.json(project, &["server", "show", &console.server]);
        (server, floating.join().unwrap_or_default())
    });
    let server = server?;
    let floating: Vec<&str> = floating
        .iter()
        .map(|f| text(f, "Floating IP Address"))
        .collect();
    let mut all = Vec::new();
    match server.get("addresses") {
        // Newer clients: {"network": ["address", ...]}.
        Some(Value::Object(networks)) => {
            for addresses in networks.values() {
                all.extend(
                    addresses
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .map(str::to_string),
                );
            }
        }
        // Older ones: "network=address, address; network=address".
        Some(Value::String(text)) => {
            for network in text.split(';') {
                let list = network.split_once('=').map_or(network, |(_, list)| list);
                all.extend(list.split(',').map(|a| a.trim().to_string()));
            }
        }
        _ => {}
    }
    let mut out = Addresses::default();
    for address in all.into_iter().filter(|a| valid_host(a)) {
        if floating.contains(&address.as_str()) {
            out.public.push(address);
        } else {
            out.private.push(address);
        }
    }
    // IPv4 first: it is what most hosts are reached at.
    out.private.sort_by_key(|a| a.contains(':'));
    out.public.sort_by_key(|a| a.contains(':'));
    Ok(out)
}

fn text<'a>(item: &'a Value, key: &str) -> &'a str {
    item.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn is_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && !id.starts_with('-')
        && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// The projects (ID and name) of the user ENTRY logs in as.
pub(crate) fn projects(entry: &Entry, cancel: &AtomicBool) -> Result<Vec<(String, String)>> {
    let cli = Cli {
        entry,
        run_as: RunAs::from_sudo_env(),
        cancel,
    };
    Ok(cli
        .list(None, &["project", "list"])?
        .iter()
        .filter(|p| is_id(text(p, "ID")))
        .map(|p| (text(p, "ID").to_string(), text(p, "Name").to_string()))
        .collect())
}

/// The servers of one project, the cloud's own without an ID.
pub(crate) fn servers(
    entry: &Entry,
    source: &Source,
    id: Option<&str>,
    name: Option<&str>,
    cancel: &AtomicBool,
) -> Result<Vec<Host>> {
    let cli = Cli {
        entry,
        run_as: RunAs::from_sudo_env(),
        cancel,
    };
    project(&cli, source, id, name)
}

pub(crate) fn list(entry: &Entry, source: &Source, cancel: &AtomicBool) -> Result<Vec<Host>> {
    let cli = Cli {
        entry,
        run_as: RunAs::from_sudo_env(),
        cancel,
    };
    let projects: Vec<(Option<String>, Option<String>)> = if source.projects.is_empty() {
        vec![(entry.project_id.clone(), None)]
    } else {
        let known = cli.list(None, &["project", "list"])?;
        let mut chosen = BTreeMap::new();
        for wanted in &source.projects {
            let mut found = false;
            for project in &known {
                let (id, name) = (text(project, "ID"), text(project, "Name"));
                if is_id(id) && (wanted == "*" || wanted == id || wanted == name) {
                    chosen.insert(id.to_string(), name.to_string());
                    found = true;
                }
            }
            if !found {
                bail!("no OpenStack project \"{wanted}\"");
            }
        }
        chosen
            .into_iter()
            .map(|(id, name)| (Some(id), Some(name)))
            .collect()
    };
    // `*` also lists projects without servers to see (no compute access): they
    // are passed over, as long as some project answers.
    let any = source.projects.iter().any(|p| p == "*");
    let (mut hosts, mut failure, mut answered) = (Vec::new(), None, false);
    // Each project runs several clients, which are heavy to start.
    for batch in projects.chunks(PARALLEL) {
        thread::scope(|scope| {
            let threads = batch
                .iter()
                .map(|(id, name)| {
                    let cli = &cli;
                    scope.spawn(move || project(cli, source, id.as_deref(), name.as_deref()))
                })
                .collect::<Vec<_>>();
            for thread in threads {
                match thread
                    .join()
                    .unwrap_or_else(|_| Err(anyhow!("discovery stopped unexpectedly")))
                {
                    Ok(found) => {
                        answered = true;
                        hosts.extend(found);
                    }
                    Err(error) => failure = Some(error),
                }
            }
        });
    }
    match failure {
        Some(error) if !any || !answered => Err(error),
        _ => Ok(hosts),
    }
}

fn project(
    cli: &Cli<'_>,
    source: &Source,
    id: Option<&str>,
    name: Option<&str>,
) -> Result<Vec<Host>> {
    let (servers, floating, flavors, volumes) = thread::scope(|scope| {
        // Only the servers are needed; the rest adds what it can.
        let optional = |args: &'static [&'static str]| {
            scope.spawn(move || {
                if source.brief {
                    return Vec::new();
                }
                cli.list(id, args).unwrap_or_default()
            })
        };
        let floating = optional(&["floating", "ip", "list"]);
        let flavors = optional(&["flavor", "list"]);
        let volumes = optional(&["volume", "list"]);
        let servers = cli.list(id, &["server", "list"]);
        (
            servers,
            floating.join().unwrap_or_default(),
            flavors.join().unwrap_or_default(),
            volumes.join().unwrap_or_default(),
        )
    });
    Ok(servers?
        .iter()
        .filter_map(|server| {
            let (server_id, server_name) = (text(server, "ID"), text(server, "Name"));
            if !is_id(server_id) || !source.wants(server_name) {
                return None;
            }
            let mut host = describe(server, &floating, &flavors, &volumes);
            host.name = server_name.to_string();
            host.id = server_id.to_string();
            host.project = id.map(str::to_string);
            host.detail("Project", name.unwrap_or_default());
            Some(host)
        })
        .collect())
}

/// The details of SERVER, an entry of `server list`.
fn describe(server: &Value, floating: &[Value], flavors: &[Value], volumes: &[Value]) -> Host {
    let mut host = Host::default();
    host.detail("Status", text(server, "Status"));
    let (mut public, mut private) = (Vec::new(), Vec::new());
    if let Some(networks) = server.get("Networks").and_then(Value::as_object) {
        for (network, addresses) in networks {
            for address in addresses
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                if floating
                    .iter()
                    .any(|f| text(f, "Floating IP Address") == address)
                {
                    public.push(address.to_string());
                } else {
                    private.push(format!("{address} ({network})"));
                }
            }
        }
    }
    // IPv4 first: it is what fits and what is looked for.
    private.sort_by_key(|address| address.split(' ').next().is_some_and(|a| a.contains(':')));
    host.detail("FIP", public.join(", "));
    host.detail("IP", private.join(", "));
    let flavor_name = text(server, "Flavor");
    let mut flavor = vec![flavor_name.to_string()];
    let mut disk = String::new();
    if let Some(f) = flavors
        .iter()
        .find(|f| text(f, "Name") == flavor_name || text(f, "ID") == flavor_name)
    {
        let number = |key| f.get(key).and_then(Value::as_u64);
        if let Some(n) = number("VCPUs") {
            flavor.push(format!("{n} vCPU"));
        }
        if let Some(mib) = number("RAM") {
            flavor.push(format!("{} GiB RAM", f64::from(mib as u32) / 1024.0));
        }
        if let Some(gb) = number("Disk").filter(|gb| *gb > 0) {
            disk = format!("{gb} GB");
        }
    }
    // Servers booted from a volume say so instead of naming an image, and do
    // not use the flavor's disk.
    let image = text(server, "Image");
    let from_volume = image.starts_with("N/A");
    host.detail("Flavor", flavor.join(" · "));
    if !from_volume {
        host.detail("Disk", disk);
    }
    let id = text(server, "ID");
    let attached = volumes
        .iter()
        .filter(|v| {
            v.get("Attached to")
                .and_then(Value::as_array)
                .is_some_and(|a| a.iter().any(|a| text(a, "server_id") == id))
        })
        .map(|v| {
            let size = v.get("Size").and_then(Value::as_u64).unwrap_or_default();
            match text(v, "Name") {
                "" => format!("{size} GB"),
                name => format!("{size} GB ({name})"),
            }
        })
        .collect::<Vec<_>>();
    host.detail("Volumes", attached.join(", "));
    if !from_volume {
        host.detail("Image", image);
    }
    host
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn servers_of_the_chosen_projects_are_described() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("openstack");
        crate::discovery::fake_client(
            &script,
            r#"#!/bin/sh
case "$*" in
*"project list"*) echo '[{"ID":"p1","Name":"infra"},{"ID":"p2","Name":"other"}]' ;;
*"--os-project-id p1 server list"*) echo '[{"ID":"s1","Name":"web-1","Status":"ACTIVE","Networks":{"lan":["10.0.0.5","192.0.2.7"]},"Image":"N/A (booted from volume)","Flavor":"small"},{"ID":"s2","Name":"tmp","Status":"ACTIVE"}]' ;;
*"floating ip list"*) echo '[{"Floating IP Address":"192.0.2.7"}]' ;;
*"flavor list"*) echo '[{"Name":"small","VCPUs":2,"RAM":4096,"Disk":0}]' ;;
*"volume list"*) echo '[{"Name":"root","Size":40,"Attached to":[{"server_id":"s1"}]}]' ;;
*) exit 1 ;;
esac
"#,
        );
        let config = crate::Config::parse(
            &format!(
                "[discover.a]\ntype = \"openstack\"\nprojects = [\"infra\"]\nexclude = [\"tmp\"]\nopenstack_bin = \"{}\"",
                script.display()
            ),
            std::path::Path::new("config.toml"),
        )
        .unwrap();
        let source = &config.discover["a"];
        let hosts = list(&source.entry, source, &AtomicBool::new(false)).unwrap();
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].project.as_deref(), Some("p1"));
        let details = hosts[0]
            .details
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>();
        assert_eq!(
            details,
            [
                "Status=ACTIVE",
                "FIP=192.0.2.7",
                "IP=10.0.0.5 (lan)",
                "Flavor=small · 2 vCPU · 4 GiB RAM",
                "Volumes=40 GB (root)",
                "Project=infra",
            ]
        );
    }
}
