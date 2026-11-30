//! The instances of OCI compartments, from the `oci` client.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use anyhow::{Result, anyhow, bail};
use serde_json::Value;

use super::{LIST_TIMEOUT, OciCli, Options, is_ocid_text};
use crate::config::Entry;
use crate::discovery::{Host, Slot, Source, background};

/// How many instances are asked about at the same time.
const PARALLEL: usize = 8;

fn options(entry: &Entry) -> Options {
    let path = |p: &Option<String>| p.as_deref().map(crate::config::expand).map(Into::into);
    Options {
        config_file: path(&entry.config_file),
        cli_rc_file: path(&entry.cli_rc_file),
        profile: entry.profile.clone(),
        oci_bin: None,
        ..Options::default()
    }
}

/// How to run `oci`, and when to stop.
#[derive(Clone, Copy)]
struct Client<'a> {
    opts: &'a Options,
    cancel: &'a AtomicBool,
}

/// `oci ARGS`: the entries of its `data`.
fn query(client: Client, what: &str, args: &[String]) -> Result<Vec<Value>> {
    let check = || {
        if client.cancel.load(Ordering::SeqCst) {
            bail!("cancelled");
        }
        Ok(())
    };
    let mut cli = OciCli::new(client.opts);
    cli.poll = &check;
    let mut cmd = cli.command(args);
    background(&mut cmd);
    let _slot = Slot::take(client.cancel)?;
    let mut answer = cli.json(what, cmd, LIST_TIMEOUT)?;
    let data = answer.get_mut("data").map(Value::take).unwrap_or_default();
    // The search answers with `data.items`, the lists with `data`.
    Ok(match data {
        Value::Array(items) => items,
        Value::Object(mut map) => match map.remove("items") {
            Some(Value::Array(items)) => items,
            _ => Vec::new(),
        },
        _ => Vec::new(),
    })
}

fn args(words: &[&str]) -> Vec<String> {
    words.iter().map(|w| (*w).to_string()).collect()
}

fn text<'a>(item: &'a Value, key: &str) -> &'a str {
    item.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn ocid<'a>(item: &'a Value, key: &str) -> Option<&'a str> {
    Some(text(item, key)).filter(|id| id.starts_with("ocid1.") && is_ocid_text(id))
}

fn live(item: &Value) -> bool {
    !matches!(
        text(item, "lifecycle-state").to_ascii_uppercase().as_str(),
        "TERMINATED" | "TERMINATING" | "DETACHED" | "DETACHING"
    )
}

pub(crate) fn list(entry: &Entry, source: &Source, cancel: &AtomicBool) -> Result<Vec<Host>> {
    let opts = options(entry);
    let client = Client {
        opts: &opts,
        cancel,
    };
    list_with(client, entry.compartment_id.as_deref(), source)
}

/// Every instance ENTRY's profile can find, with one request.
pub(crate) fn search(entry: &Entry, cancel: &AtomicBool) -> Result<Vec<Host>> {
    let opts = options(entry);
    let client = Client {
        opts: &opts,
        cancel,
    };
    Ok(find(client)?
        .iter()
        .filter(|i| live(i))
        .filter_map(|i| {
            let mut host = Host {
                name: text(i, "display-name").to_string(),
                id: ocid(i, "identifier")?.to_string(),
                compartment: ocid(i, "compartment-id").map(str::to_string),
                ..Host::default()
            };
            host.detail("Status", text(i, "lifecycle-state"));
            host.detail("Zone", text(i, "availability-domain"));
            Some(host)
        })
        .collect())
}

/// The instances a resource search reports.
fn find(client: Client) -> Result<Vec<Value>> {
    query(
        client,
        "searching instances",
        &args(&[
            "search",
            "resource",
            "structured-search",
            "--query-text",
            "query instance resources",
            "--limit",
            "1000",
        ]),
    )
}

fn list_with(client: Client, compartment: Option<&str>, source: &Source) -> Result<Vec<Host>> {
    let mut compartments: BTreeSet<String> = source.compartments.iter().cloned().collect();
    if compartments.is_empty() {
        compartments.extend(compartment.map(str::to_string));
    }
    if let Some(bad) = compartments
        .iter()
        .find(|c| !c.starts_with("ocid1.") || !is_ocid_text(c))
    {
        bail!("not a compartment OCID: {}", super::sanitize(bad));
    }
    if compartments.is_empty() {
        let found = find(client)?;
        compartments.extend(
            found
                .iter()
                .filter(|i| live(i) && source.wants(text(i, "display-name")))
                .filter_map(|i| ocid(i, "compartment-id").map(str::to_string)),
        );
    }
    thread::scope(|scope| {
        let threads = compartments
            .iter()
            .map(|c| scope.spawn(move || compartment_hosts(client, source, c)))
            .collect::<Vec<_>>();
        let mut hosts = Vec::new();
        for thread in threads {
            let found = thread
                .join()
                .map_err(|_| anyhow!("discovery stopped unexpectedly"))??;
            hosts.extend(found);
        }
        Ok(hosts)
    })
}

fn compartment_hosts(client: Client, source: &Source, compartment: &str) -> Result<Vec<Host>> {
    let in_compartment = format!("--compartment-id={compartment}");
    // Only the instances are needed; the rest adds what it can.
    let optional = |words: &[&str], extra: Option<String>| {
        if source.brief {
            return Vec::new();
        }
        let mut all = args(words);
        all.push(in_compartment.clone());
        all.extend(extra);
        all.push("--all".into());
        query(client, "listing details", &all).unwrap_or_default()
    };
    let instances = query(
        client,
        "listing instances",
        &[
            args(&["compute", "instance", "list"]),
            vec![in_compartment.clone(), "--all".into()],
        ]
        .concat(),
    )?;
    let instances: Vec<&Value> = instances
        .iter()
        .filter(|i| live(i) && source.wants(text(i, "display-name")) && ocid(i, "id").is_some())
        .collect();
    if instances.is_empty() {
        return Ok(Vec::new());
    }
    let mut boot_attachments = Vec::new();
    let mut sizes = BTreeMap::new();
    let domains: BTreeSet<&str> = instances
        .iter()
        .map(|i| text(i, "availability-domain"))
        .filter(|d| !d.is_empty())
        .collect();
    for domain in domains {
        let domain = format!("--availability-domain={domain}");
        boot_attachments.extend(optional(
            &["compute", "boot-volume-attachment", "list"],
            Some(domain.clone()),
        ));
        for volume in optional(&["bv", "boot-volume", "list"], Some(domain)) {
            if let Some(size) = volume.get("size-in-gbs").and_then(Value::as_u64) {
                sizes.insert(text(&volume, "id").to_string(), size);
            }
        }
    }
    let attachments = optional(&["compute", "volume-attachment", "list"], None);
    if !attachments.is_empty() {
        for volume in optional(&["bv", "volume", "list"], None) {
            if let Some(size) = volume.get("size-in-gbs").and_then(Value::as_u64) {
                sizes.insert(text(&volume, "id").to_string(), size);
            }
        }
    }
    let mut hosts = Vec::new();
    for batch in instances.chunks(PARALLEL) {
        let vnics = thread::scope(|scope| {
            let threads = batch
                .iter()
                .map(|instance| {
                    scope.spawn(move || {
                        if source.brief {
                            return Vec::new();
                        }
                        let mut all = args(&["compute", "instance", "list-vnics"]);
                        all.push(format!("--instance-id={}", text(instance, "id")));
                        query(client, "listing addresses", &all).unwrap_or_default()
                    })
                })
                .collect::<Vec<_>>();
            threads
                .into_iter()
                .map(|t| t.join().unwrap_or_default())
                .collect::<Vec<_>>()
        });
        for (instance, vnics) in batch.iter().zip(vnics) {
            let id = text(instance, "id");
            let volumes = |list: &[Value], key: &str| {
                list.iter()
                    .filter(|a| live(a) && text(a, "instance-id") == id)
                    .filter_map(|a| sizes.get(text(a, key)))
                    .map(|size| format!("{size} GB"))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let mut host = describe(instance, &vnics);
            host.detail("Disk", volumes(&boot_attachments, "boot-volume-id"));
            host.detail("Volumes", volumes(&attachments, "volume-id"));
            host.compartment = Some(compartment.to_string());
            hosts.push(host);
        }
    }
    Ok(hosts)
}

/// An entry of `compute instance list` and its VNICs.
fn describe(instance: &Value, vnics: &[Value]) -> Host {
    let mut host = Host {
        name: text(instance, "display-name").to_string(),
        id: text(instance, "id").to_string(),
        ..Host::default()
    };
    host.detail("Status", text(instance, "lifecycle-state"));
    let addresses = |key| {
        vnics
            .iter()
            .map(|v| text(v, key))
            .filter(|a| !a.is_empty())
            .collect::<Vec<_>>()
            .join(", ")
    };
    host.detail("FIP", addresses("public-ip"));
    host.detail("IP", addresses("private-ip"));
    let mut shape = vec![text(instance, "shape").to_string()];
    let config = instance.get("shape-config");
    let number = |key| config.and_then(|c| c.get(key)).and_then(Value::as_f64);
    if let Some(n) = number("ocpus") {
        shape.push(format!("{n} OCPU"));
    }
    if let Some(n) = number("memory-in-gbs") {
        shape.push(format!("{n} GB RAM"));
    }
    host.detail("Shape", shape.join(" · "));
    host.detail("Region", text(instance, "region"));
    host.detail("Zone", text(instance, "availability-domain"));
    host.detail(
        "Created",
        text(instance, "time-created")
            .split('T')
            .next()
            .unwrap_or(""),
    );
    host
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instances_are_found_and_described() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("oci");
        crate::discovery::fake_client(
            &script,
            r#"#!/bin/sh
case "$*" in
*structured-search*) echo '{"data":{"items":[{"display-name":"web-1","compartment-id":"ocid1.compartment.oc1..c","lifecycle-state":"Running"}]}}' ;;
*"instance list-vnics"*) echo '{"data":[{"public-ip":"192.0.2.7","private-ip":"10.0.0.5"}]}' ;;
*"instance list "*) echo '{"data":[{"id":"ocid1.instance.oc1..i","display-name":"web-1","lifecycle-state":"RUNNING","availability-domain":"AD-1","shape":"flex","shape-config":{"ocpus":2.0,"memory-in-gbs":12.0}},{"id":"ocid1.instance.oc1..gone","display-name":"old","lifecycle-state":"TERMINATED"}]}' ;;
*"boot-volume-attachment list"*) echo '{"data":[{"instance-id":"ocid1.instance.oc1..i","boot-volume-id":"b","lifecycle-state":"ATTACHED"}]}' ;;
*"boot-volume list"*) echo '{"data":[{"id":"b","size-in-gbs":50}]}' ;;
*) exit 1 ;;
esac
"#,
        );
        let config = crate::Config::parse(
            "[discover.o]\ntype = \"oci\"",
            std::path::Path::new("config.toml"),
        )
        .unwrap();
        let opts = Options {
            oci_bin: Some(script),
            config_dir: Some(dir.path().to_path_buf()),
            ..Options::default()
        };
        // Tests that raise signals would stop the calls made here.
        let _lock = crate::terminal::RUN_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let cancel = AtomicBool::new(false);
        let client = Client {
            opts: &opts,
            cancel: &cancel,
        };
        let hosts = list_with(client, None, &config.discover["o"]).unwrap();
        assert_eq!(hosts.len(), 1);
        assert_eq!(
            hosts[0].compartment.as_deref(),
            Some("ocid1.compartment.oc1..c")
        );
        let details = hosts[0]
            .details
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>();
        assert_eq!(
            details,
            [
                "Status=RUNNING",
                "FIP=192.0.2.7",
                "IP=10.0.0.5",
                "Shape=flex · 2 OCPU · 12 GB RAM",
                "Zone=AD-1",
                "Disk=50 GB",
            ]
        );
    }
}
