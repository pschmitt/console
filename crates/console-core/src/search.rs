//! A search of everything the user's cloud logins can see: every cloud of
//! `clouds.yaml` with each of its projects, and every OCI profile. It finds
//! hosts that the configuration, including its `[discover]` sections, does
//! not list.
//!
//! Only names and IDs are asked for ([`run`]); [`details`] asks for more
//! about one host. Answers come in project by project, and are kept in a
//! cache of their own ([`Found`]).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};

use crate::config::{Config, Console, Entry, Kind, expand};
use crate::discovery::{self, Host, Source};

const MAX_FILE: u64 = 4 * 1024 * 1024;
/// Projects listed at the same time (the clients are limited further).
const BATCH: usize = 2;

/// A host the search found, and the login that reaches it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Found {
    /// `openstack` or `oci`.
    pub provider: String,
    /// The cloud of `clouds.yaml`, or the OCI profile.
    pub account: String,
    /// The file that account is in.
    pub file: PathBuf,
    pub host: Host,
}

impl Found {
    pub fn kind(&self) -> Option<Kind> {
        self.provider
            .parse()
            .ok()
            .filter(|kind| matches!(kind, Kind::Openstack | Kind::Oci))
    }

    /// The settings of a console for this host. Those of a `[discover]`
    /// section of the same type apply (views, keys, ...), preferably one for
    /// the same account.
    fn entry(&self, config: &Config) -> Option<Entry> {
        let kind = self.kind()?;
        let same_account = |source: &&Source| match kind {
            Kind::Openstack => source.entry.cloud.as_ref() == Some(&self.account),
            _ => source.entry.profile.as_ref() == Some(&self.account),
        };
        let of_kind = || config.discover.values().filter(|s| s.kind == kind);
        let mut entry = of_kind()
            .find(same_account)
            .or_else(|| of_kind().next())
            .map_or_else(Entry::default, |s| s.entry.clone());
        entry.kind = Some(kind);
        let file = self.file.to_str().map(str::to_string);
        if kind == Kind::Openstack {
            entry.cloud = Some(self.account.clone());
            entry.clouds_file = file;
            entry.server = Some(self.host.id.clone());
            entry.project_id.clone_from(&self.host.project);
        } else {
            entry.profile = Some(self.account.clone());
            entry.config_file = file;
            entry.instance = Some(self.host.id.clone());
            entry.compartment_id.clone_from(&self.host.compartment);
        }
        Some(entry)
    }

    /// The console that opens this host.
    pub fn console(&self, config: &Config) -> Result<Console> {
        let entry = self
            .entry(config)
            .ok_or_else(|| anyhow!("this host cannot be opened"))?;
        let name = discovery::console_name(&self.host.name);
        let name = if name.is_empty() { "host" } else { &name };
        entry.resolve(name, &config.defaults)
    }

    /// Is this host one of LISTED's consoles (whose discovered hosts have the
    /// IDs KNOWN)?
    pub fn is_listed(&self, listed: &Config, known: &BTreeSet<String>) -> bool {
        if known.contains(&self.host.id) {
            return true;
        }
        let Some(entry) = self.entry(listed) else {
            return false;
        };
        let source = Source::of(entry);
        listed.consoles.iter().any(|(name, console)| {
            discovery::same_host(name, console, &source, &self.host, &listed.defaults)
        })
    }
}

/// An OpenStack project a cloud's login can see.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Project {
    /// The cloud of `clouds.yaml`.
    pub cloud: String,
    pub id: String,
    pub name: String,
}

/// The answers of earlier searches.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Results {
    /// When the last complete search ended; 0 when none did.
    #[serde(default)]
    pub completed_at: u64,
    #[serde(default)]
    pub found: Vec<Found>,
    /// The projects of each cloud, for completing `--os-project`.
    #[serde(default)]
    pub projects: Vec<Project>,
}

impl Results {
    /// `$XDG_CACHE_HOME/console/search.json` (`~/.cache/...`).
    pub fn path() -> Option<PathBuf> {
        Some(discovery::Cache::path()?.with_file_name("search.json"))
    }

    pub fn load(path: &Path) -> Self {
        read(path)
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    /// Write the results (mode 0600).
    pub fn store(&self, path: &Path) -> Result<()> {
        discovery::write_private(path, &serde_json::to_vec(self)?)
    }

    /// Add FOUND, replacing what was known about the same hosts.
    pub fn add(&mut self, found: Vec<Found>) {
        for new in found {
            match self.found.iter_mut().find(|old| old.host.id == new.host.id) {
                Some(old) => *old = new,
                None => self.found.push(new),
            }
        }
    }

    /// Replace what is known about the projects of the clouds in PROJECTS.
    pub fn add_projects(&mut self, projects: Vec<Project>) {
        let clouds: BTreeSet<&str> = projects.iter().map(|p| p.cloud.as_str()).collect();
        self.projects.retain(|p| !clouds.contains(p.cloud.as_str()));
        self.projects.extend(projects);
    }

    /// Take over the outcome of a search that went through: SEEN are the IDs
    /// it found. Hosts that are gone are forgotten, unless something failed.
    pub fn complete(&mut self, seen: &BTreeSet<String>, failed: bool) {
        if !failed {
            self.found.retain(|f| seen.contains(&f.host.id));
        }
        self.completed_at = now();
    }

    pub fn is_stale(&self) -> bool {
        now().saturating_sub(self.completed_at) >= discovery::DEFAULT_MAX_AGE
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn read(path: &Path) -> Option<String> {
    use std::io::Read as _;
    let mut text = String::new();
    fs::File::open(path)
        .ok()?
        .take(MAX_FILE)
        .read_to_string(&mut text)
        .ok()?;
    Some(text)
}

/// The names under `clouds:` in a `clouds.yaml`. Only the names are looked
/// at: block style, one key per line, as these files are written.
fn cloud_names(text: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut inside = false;
    let mut level = None;
    for line in text.lines() {
        let content = line.trim_start();
        if content.is_empty() || content.starts_with('#') {
            continue;
        }
        let indent = line.len() - content.len();
        if indent == 0 {
            inside = content.trim_end() == "clouds:";
            level = None;
        } else if inside && indent == *level.get_or_insert(indent) {
            let Some((key, _)) = content.split_once(':') else {
                continue;
            };
            let name = key.trim().trim_matches(['"', '\'']);
            if plain(name) {
                names.push(name.to_string());
            }
        }
    }
    names
}

/// The profiles (`[NAME]` lines) of an OCI configuration file.
fn profile_names(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| line.trim().strip_prefix('[')?.strip_suffix(']'))
        .map(str::trim)
        .filter(|name| plain(name))
        .map(str::to_string)
        .collect()
}

/// A name that can be given on a command line.
fn plain(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with(['-', '<'])
        && !name.chars().any(char::is_control)
}

/// An account to search.
#[derive(Debug, PartialEq, Eq)]
struct Account {
    kind: Kind,
    name: String,
    file: PathBuf,
}

/// Where the logins are: the files the configuration names, else the ones the
/// clients would read.
fn files(config: &Config, kind: Kind) -> Vec<PathBuf> {
    let env = |name| {
        std::env::var_os(name)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let home = env("HOME");
    let config_home = env("XDG_CONFIG_HOME").or_else(|| Some(home.as_ref()?.join(".config")));
    let setting = |entry: &Entry| {
        match kind {
            Kind::Openstack => entry.clouds_file.as_deref(),
            _ => entry.config_file.as_deref(),
        }
        .map(|file| PathBuf::from(expand(file)))
    };
    let mut files: Vec<PathBuf> = config
        .discover
        .values()
        .filter(|s| s.kind == kind)
        .map(|s| &s.entry)
        .chain(config.consoles.values().filter(|e| e.kind == Some(kind)))
        .chain([&config.defaults])
        .filter_map(setting)
        .collect();
    let standard = match kind {
        Kind::Openstack => vec![
            env("OS_CLIENT_CONFIG_FILE"),
            config_home.map(|c| c.join("openstack/clouds.yaml")),
            Some("/etc/openstack/clouds.yaml".into()),
        ],
        _ => vec![
            env("OCI_CLI_CONFIG_FILE"),
            config_home.map(|c| c.join("oci/config")),
            home.map(|h| h.join(".oci/config")),
        ],
    };
    files.extend(standard.into_iter().flatten());
    files
}

/// The clouds of every `clouds.yaml` the configuration names or the
/// OpenStack client would read, each once, in file order.
pub fn clouds(config: &Config) -> Vec<String> {
    let mut names = Vec::new();
    for file in files(config, Kind::Openstack) {
        for name in read(&file)
            .map(|text| cloud_names(&text))
            .unwrap_or_default()
        {
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    names
}

/// Every account, the ones the configuration uses first (their results are
/// the likeliest to be wanted). A name is taken from the first file that has
/// it.
fn accounts(config: &Config) -> Vec<Account> {
    let used: BTreeSet<&str> = config
        .discover
        .values()
        .map(|s| &s.entry)
        .chain(config.consoles.values())
        .filter_map(|e| e.cloud.as_deref().or(e.profile.as_deref()))
        .collect();
    let mut accounts: Vec<Account> = Vec::new();
    for kind in [Kind::Oci, Kind::Openstack] {
        for file in files(config, kind) {
            let Some(text) = read(&file) else { continue };
            let names = match kind {
                Kind::Openstack => cloud_names(&text),
                _ => profile_names(&text),
            };
            for name in names {
                if !accounts.iter().any(|a| a.kind == kind && a.name == name) {
                    accounts.push(Account {
                        kind,
                        name,
                        file: file.clone(),
                    });
                }
            }
        }
    }
    // OCI first: one request per profile. Then the clouds in use.
    accounts.sort_by_key(|a| (a.kind != Kind::Oci, !used.contains(a.name.as_str())));
    accounts
}

/// The settings the clients are run with for ACCOUNT.
fn login(config: &Config, account: &Account) -> Entry {
    let mut entry = config
        .discover
        .values()
        .find(|s| s.kind == account.kind)
        .map_or_else(Entry::default, |s| s.entry.clone())
        .with_defaults(&config.defaults.clone().only_for(account.kind));
    entry.kind = Some(account.kind);
    entry.project_id = None;
    entry.compartment_id = None;
    let file = account.file.to_str().map(str::to_string);
    if account.kind == Kind::Openstack {
        entry.cloud = Some(account.name.clone());
        entry.clouds_file = file;
    } else {
        entry.profile = Some(account.name.clone());
        entry.config_file = file;
    }
    entry
}

/// How far a search is.
#[derive(Debug, Default)]
pub struct Progress {
    /// Requests done, and known to be needed (it grows as projects turn up).
    pub done: usize,
    pub total: usize,
    /// What the last request found.
    pub found: Vec<Found>,
    /// Every project of the cloud the last request listed.
    pub projects: Vec<Project>,
    /// Why it failed.
    pub problem: Option<String>,
}

/// Search every account, telling REPORT after each request. Blocks until done
/// or CANCEL is set (which stops the clients).
pub fn run(config: &Config, cancel: &AtomicBool, report: &(dyn Fn(Progress) + Sync)) {
    search(config, &accounts(config), cancel, report);
}

fn search(
    config: &Config,
    accounts: &[Account],
    cancel: &AtomicBool,
    report: &(dyn Fn(Progress) + Sync),
) {
    let (mut done, mut total) = (0, accounts.len());
    // Several clouds often lead to the same projects: each is listed once.
    let mut projects = BTreeSet::new();
    let found = |account: &Account, hosts: Vec<Host>| {
        hosts
            .into_iter()
            .map(|host| Found {
                provider: account.kind.as_str().into(),
                account: account.name.clone(),
                file: account.file.clone(),
                host,
            })
            .collect::<Vec<_>>()
    };
    let problem = |what: String, error: anyhow::Error| Some(format!("{what}: {error:#}"));
    for account in accounts {
        if cancel.load(Ordering::SeqCst) {
            return;
        }
        let entry = login(config, account);
        done += 1;
        if account.kind == Kind::Oci {
            let answer = crate::oci::discover::search(&entry, cancel);
            let mut progress = Progress {
                done,
                total,
                ..Progress::default()
            };
            match answer {
                Ok(hosts) => progress.found = found(account, hosts),
                Err(e) => progress.problem = problem(account.name.clone(), e),
            }
            report(progress);
            continue;
        }
        // A login tied to one project cannot list projects: it has its own.
        let listed = crate::openstack::discover::projects(&entry, cancel);
        let mut cloud_projects = Vec::new();
        let new: Vec<Option<(String, String)>> = match listed {
            Ok(list) => {
                cloud_projects = list
                    .iter()
                    .map(|(id, name)| Project {
                        cloud: account.name.clone(),
                        id: id.clone(),
                        name: name.clone(),
                    })
                    .collect();
                list.into_iter()
                    .filter(|(id, _)| projects.insert(id.clone()))
                    .map(Some)
                    .collect()
            }
            Err(_) => vec![None],
        };
        total += new.len();
        report(Progress {
            done,
            total,
            projects: cloud_projects,
            ..Progress::default()
        });
        for batch in new.chunks(BATCH) {
            if cancel.load(Ordering::SeqCst) {
                return;
            }
            let answers = thread::scope(|scope| {
                let threads = batch
                    .iter()
                    .map(|project| {
                        let entry = &entry;
                        let thread = scope.spawn(move || {
                            let mut source = Source::of(entry.clone());
                            source.brief = true;
                            crate::openstack::discover::servers(
                                entry,
                                &source,
                                project.as_ref().map(|(id, _)| id.as_str()),
                                project.as_ref().map(|(_, name)| name.as_str()),
                                cancel,
                            )
                        });
                        (project, thread)
                    })
                    .collect::<Vec<_>>();
                threads
                    .into_iter()
                    .map(|(project, thread)| {
                        let answer = thread
                            .join()
                            .unwrap_or_else(|_| Err(anyhow!("the search stopped unexpectedly")));
                        (project, answer)
                    })
                    .collect::<Vec<_>>()
            });
            for (project, answer) in answers {
                done += 1;
                let mut progress = Progress {
                    done,
                    total,
                    ..Progress::default()
                };
                match answer {
                    Ok(hosts) => progress.found = found(account, hosts),
                    Err(e) => {
                        let what = project.as_ref().map_or_else(
                            || account.name.clone(),
                            |(_, name)| format!("{} / {name}", account.name),
                        );
                        progress.problem = problem(what, e);
                    }
                }
                report(progress);
            }
        }
    }
}

/// Everything the provider tells about FOUND. Blocks until done or CANCEL is
/// set.
pub fn details(config: &Config, found: &Found, cancel: &AtomicBool) -> Result<Host> {
    let kind = found.kind().ok_or_else(|| anyhow!("unknown provider"))?;
    let account = Account {
        kind,
        name: found.account.clone(),
        file: found.file.clone(),
    };
    let entry = login(config, &account);
    let mut source = Source::of(entry.clone());
    let host = &found.host;
    let hosts = if kind == Kind::Openstack {
        let name = host
            .details
            .iter()
            .find(|(label, _)| label == "Project")
            .map(|(_, name)| name.as_str());
        crate::openstack::discover::servers(&entry, &source, host.project.as_deref(), name, cancel)?
    } else {
        source.compartments.extend(host.compartment.clone());
        source.include.push(host.name.clone());
        crate::oci::discover::list(&entry, &source, cancel)?
    };
    hosts
        .into_iter()
        .find(|h| h.id == host.id)
        .ok_or_else(|| anyhow!("the host is gone"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn account_names_are_read_from_the_login_files() {
        let yaml = "# x\nclouds:\n  prod:\n    auth:\n      password: secret\n  \"dev two\":\n    region_name: a\nother:\n  not-a-cloud:\n";
        assert_eq!(cloud_names(yaml), ["prod", "dev two"]);
        let ini = "[DEFAULT]\nuser=x\n [second] \n";
        assert_eq!(profile_names(ini), ["DEFAULT", "second"]);
    }

    #[test]
    fn every_project_is_listed_once_and_listed_hosts_are_known() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("openstack");
        discovery::fake_client(
            &script,
            r#"#!/bin/sh
case "$*" in
*"tied project list"*) exit 1 ;;
*"project list"*) echo '[{"ID":"p1","Name":"infra"},{"ID":"p2","Name":"lab"}]' ;;
*"tied server list"*) echo '[{"ID":"s3","Name":"own"}]' ;;
*"--os-project-id p1 server list"*) echo '[{"ID":"s1","Name":"web"}]' ;;
*"--os-project-id p2 server list"*) echo '[{"ID":"s2","Name":"db"}]' ;;
*) exit 1 ;;
esac
"#,
        );
        let config = Config::parse(
            &format!(
                "[consoles.web]\ntype = \"openstack\"\ncloud = \"a\"\n[discover.x]\ntype = \"openstack\"\ncloud = \"a\"\nviews = [\"log\"]\nopenstack_bin = \"{}\"",
                script.display()
            ),
            Path::new("config.toml"),
        )
        .unwrap();
        let account = |name: &str| Account {
            kind: Kind::Openstack,
            name: name.into(),
            file: dir.path().join("clouds.yaml"),
        };
        let results = Mutex::new((Results::default(), 0, 0, 0));
        search(
            &config,
            &[account("a"), account("b"), account("tied")],
            &AtomicBool::new(false),
            &|progress| {
                let mut r = results.lock().unwrap();
                r.0.add(progress.found);
                r.0.add_projects(progress.projects);
                r.1 = progress.done;
                r.2 = progress.total;
                r.3 += usize::from(progress.problem.is_some());
            },
        );
        let (results, done, total, problems) = results.into_inner().unwrap();
        // Three clouds, two projects once, and the tied cloud's own one.
        assert_eq!((done, total, problems), (6, 6, 0));
        let new: Vec<&str> = results
            .found
            .iter()
            .filter(|f| !f.is_listed(&config, &BTreeSet::new()))
            .map(|f| f.host.name.as_str())
            .collect();
        assert_eq!(new, ["db", "own"]);
        // Each cloud keeps its own projects, even those another cloud listed.
        let projects: Vec<(&str, &str)> = results
            .projects
            .iter()
            .map(|p| (p.cloud.as_str(), p.name.as_str()))
            .collect();
        assert_eq!(
            projects,
            [("a", "infra"), ("a", "lab"), ("b", "infra"), ("b", "lab")]
        );
        let db = results.found.iter().find(|f| f.host.name == "db").unwrap();
        let console = db.console(&config).unwrap();
        assert_eq!(console.name, "db");
        assert_eq!(console.views.len(), 1);
    }
}
