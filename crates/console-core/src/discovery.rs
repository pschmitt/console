//! Consoles found at a provider instead of being written down: the
//! `[discover.NAME]` sections of the configuration.
//!
//! [`refresh`] asks the providers (through their CLIs, read-only) and
//! [`Cache`] keeps the answer, so that [`apply`] can add the hosts to a
//! configuration without waiting for any cloud.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::DirBuilderExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::{Config, Entry, Kind};

/// How old a cached answer may be before it is asked for again.
pub const DEFAULT_MAX_AGE: u64 = 3600;
const MAX_CACHE: u64 = 16 * 1024 * 1024;
/// How many provider clients run at once, in all sources together. They are
/// heavy (the `openstack` and `oci` ones are large Python programs).
const CLIENTS: usize = 2;
static RUNNING: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());

/// The right to run one provider client, until dropped.
pub(crate) struct Slot;

impl Slot {
    /// Wait for a free slot; fails once CANCEL is set.
    pub(crate) fn take(cancel: &AtomicBool) -> Result<Self> {
        let (running, free) = &RUNNING;
        let mut running = running.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if cancel.load(Ordering::SeqCst) {
                bail!("cancelled");
            }
            if *running < CLIENTS {
                *running += 1;
                return Ok(Self);
            }
            running = free
                .wait_timeout(running, Duration::from_millis(50))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        *RUNNING.0.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
        RUNNING.1.notify_one();
    }
}

/// Make CMD yield the CPU to everything else, and die with us. For a command
/// the spawning thread waits for.
pub(crate) fn background(cmd: &mut Command) {
    // SAFETY: the closure runs between fork and exec and only makes the async
    // signal safe system calls setpriority and prctl, with plain integers.
    unsafe {
        cmd.pre_exec(|| {
            // Neither is worth failing for.
            libc::setpriority(libc::PRIO_PROCESS, 0, 19);
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            Ok(())
        });
    }
}

/// One `[discover.NAME]` section: where to look, and the settings of the
/// consoles found there.
#[derive(Debug, Clone, Deserialize)]
#[serde(try_from = "BTreeMap<String, serde_json::Value>")]
pub struct Source {
    pub kind: Kind,
    /// OpenStack projects (names or IDs, `*` for all of the user's); the
    /// cloud's own project when empty.
    pub projects: Vec<String>,
    /// OCI compartment OCIDs; every one with an instance when empty.
    pub compartments: Vec<String>,
    /// Names to list (`*` and `?` are wildcards); all of them when empty.
    pub include: Vec<String>,
    /// Names to leave out.
    pub exclude: Vec<String>,
    /// Seconds before the answer is stale.
    pub max_age: u64,
    /// Console settings of the hosts found.
    pub entry: Entry,
    /// Only list the hosts, without asking for more about them.
    pub(crate) brief: bool,
}

impl TryFrom<BTreeMap<String, serde_json::Value>> for Source {
    type Error = String;

    fn try_from(mut map: BTreeMap<String, serde_json::Value>) -> Result<Self, String> {
        fn take<T: serde::de::DeserializeOwned + Default>(
            map: &mut BTreeMap<String, serde_json::Value>,
            key: &str,
        ) -> Result<T, String> {
            map.remove(key).map_or_else(
                || Ok(T::default()),
                |v| serde_json::from_value(v).map_err(|e| format!("{key}: {e}")),
            )
        }
        let projects: Vec<String> = take(&mut map, "projects")?;
        let compartments: Vec<String> = take(&mut map, "compartments")?;
        let include = take(&mut map, "include")?;
        let exclude = take(&mut map, "exclude")?;
        let max_age: Option<u64> = take(&mut map, "max_age")?;
        let entry: Entry = serde_json::from_value(map.into_iter().collect())
            .map_err(|e| format!("discover: {e}"))?;
        let kind = match entry.kind {
            Some(kind @ (Kind::Oci | Kind::Openstack)) => kind,
            _ => return Err("discover: type must be oci or openstack".into()),
        };
        if entry.server.is_some() || entry.instance.is_some() {
            return Err("discover: server and instance come from the provider".into());
        }
        if kind != Kind::Openstack && !projects.is_empty() {
            return Err("discover: projects is an openstack setting".into());
        }
        if kind != Kind::Oci && !compartments.is_empty() {
            return Err("discover: compartments is an oci setting".into());
        }
        if !projects.is_empty() && entry.project_id.is_some() {
            return Err("discover: set projects or project_id, not both".into());
        }
        let foreign = entry.foreign_fields(kind);
        if !foreign.is_empty() {
            return Err(format!(
                "discover: {} not valid for type {}",
                foreign.join(", "),
                kind.as_str()
            ));
        }
        Ok(Self {
            kind,
            projects,
            compartments,
            include,
            exclude,
            max_age: max_age.unwrap_or(DEFAULT_MAX_AGE),
            entry,
            brief: false,
        })
    }
}

impl Source {
    /// A source for the account of ENTRY, without filters.
    pub(crate) fn of(entry: Entry) -> Self {
        Self {
            kind: entry.kind.unwrap_or(Kind::Openstack),
            projects: Vec::new(),
            compartments: Vec::new(),
            include: Vec::new(),
            exclude: Vec::new(),
            max_age: DEFAULT_MAX_AGE,
            entry,
            brief: false,
        }
    }

    /// Does NAME pass `include` and `exclude`?
    pub(crate) fn wants(&self, name: &str) -> bool {
        (self.include.is_empty() || self.include.iter().any(|p| glob(p, name)))
            && !self.exclude.iter().any(|p| glob(p, name))
    }

    /// Changes when the section (or the defaults it uses) does.
    fn fingerprint(&self, defaults: &Entry) -> String {
        let text = format!("{self:?}{defaults:?}");
        Sha256::digest(text.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }
}

/// `*` matches any run of characters, `?` one.
fn glob(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut p, mut t, mut star) = (0, 0, None);
    while t < text.len() {
        if p < pattern.len() && pattern[p] == '*' {
            star = Some((p, t));
            p += 1;
        } else if p < pattern.len() && (pattern[p] == '?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if let Some((at, from)) = star {
            p = at + 1;
            t = from + 1;
            star = Some((at, from + 1));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|c| *c == '*')
}

/// A server or instance a provider reported.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Host {
    pub name: String,
    /// Server ID or instance OCID.
    pub id: String,
    /// OpenStack project ID, when it is not the cloud's own.
    #[serde(default)]
    pub project: Option<String>,
    /// OCI compartment OCID.
    #[serde(default)]
    pub compartment: Option<String>,
    /// What else is known, as labels and values to show.
    #[serde(default)]
    pub details: Vec<(String, String)>,
}

impl Host {
    /// Add a detail, unless VALUE is empty. Control characters would reach the
    /// terminal, so they are dropped.
    pub(crate) fn detail(&mut self, label: &str, value: impl AsRef<str>) {
        let value = clean(value.as_ref());
        if !value.is_empty() {
            self.details.push((label.to_string(), value));
        }
    }
}

fn clean(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .take(300)
        .collect::<String>()
        .trim()
        .to_string()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct SourceCache {
    fingerprint: String,
    fetched_at: u64,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    hosts: Vec<Host>,
}

/// What the providers last answered.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Cache {
    #[serde(default)]
    sources: BTreeMap<String, SourceCache>,
}

impl Cache {
    /// `$XDG_CACHE_HOME/console/discovery.json` (`~/.cache/...`).
    pub fn path() -> Option<PathBuf> {
        let var = |name| {
            std::env::var_os(name)
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
        };
        let base = var("XDG_CACHE_HOME").or_else(|| Some(var("HOME")?.join(".cache")))?;
        Some(base.join("console").join("discovery.json"))
    }

    /// The cache at PATH; empty when there is none that can be read.
    pub fn load(path: &Path) -> Self {
        use std::io::Read as _;
        let read = || -> Option<Self> {
            let mut text = Vec::new();
            fs::File::open(path)
                .ok()?
                .take(MAX_CACHE)
                .read_to_end(&mut text)
                .ok()?;
            serde_json::from_slice(&text).ok()
        };
        read().unwrap_or_default()
    }

    /// Write the cache (mode 0600), replacing the file in one step.
    pub fn store(&self, path: &Path) -> Result<()> {
        write_private(path, &serde_json::to_vec(self)?)
    }

    /// The IDs of the hosts of CONFIG's sources that are listed.
    pub fn listed_ids(&self, config: &Config) -> BTreeSet<String> {
        config
            .discover
            .iter()
            .filter_map(|(name, source)| Some((source, self.current(config, name, source)?)))
            .flat_map(|(source, cached)| {
                cached
                    .hosts
                    .iter()
                    .filter(|host| source.wants(&host.name))
                    .map(|host| host.id.clone())
            })
            .collect()
    }

    /// The sources of CONFIG that were never answered.
    pub fn missing(&self, config: &Config) -> Vec<String> {
        self.select(config, |_, cached| cached.is_none())
    }

    /// The sources of CONFIG to ask again: never answered, failed, or older
    /// than their `max_age`.
    pub fn stale(&self, config: &Config) -> Vec<String> {
        let now = now();
        self.select(config, |source, cached| {
            cached.is_none_or(|c| {
                c.error.is_some() || now.saturating_sub(c.fetched_at) >= source.max_age
            })
        })
    }

    fn select(
        &self,
        config: &Config,
        pick: impl Fn(&Source, Option<&SourceCache>) -> bool,
    ) -> Vec<String> {
        config
            .discover
            .iter()
            .filter(|(name, source)| pick(source, self.current(config, name, source)))
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// The cached answer for the section as it is configured now.
    fn current(&self, config: &Config, name: &str, source: &Source) -> Option<&SourceCache> {
        self.sources
            .get(name)
            .filter(|c| c.fingerprint == source.fingerprint(&config.defaults))
    }

    /// Why asking failed, per source of CONFIG.
    pub fn errors(&self, config: &Config) -> Vec<(String, String)> {
        config
            .discover
            .iter()
            .filter_map(|(name, source)| {
                let error = self.current(config, name, source)?.error.clone()?;
                Some((name.clone(), clean(&error)))
            })
            .collect()
    }
}

/// Replace PATH in one step by a file of mode 0600 holding DATA.
pub(crate) fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    let dir = path.parent().context("the cache path has no directory")?;
    let write = || -> Result<()> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        file.write_all(data)?;
        file.persist(path)?;
        Ok(())
    };
    write().with_context(|| format!("cannot write {}", path.display()))
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn fetch(source: &Source, defaults: &Entry, cancel: &AtomicBool) -> Result<Vec<Host>> {
    let entry = source
        .entry
        .clone()
        .with_defaults(&defaults.clone().only_for(source.kind));
    match source.kind {
        Kind::Openstack => crate::openstack::discover::list(&entry, source, cancel),
        Kind::Oci => crate::oci::discover::list(&entry, source, cancel),
        _ => bail!("this type cannot be discovered"),
    }
}

/// The reply of one source's provider, to [`Cache::record`].
#[derive(Debug)]
pub struct Answer {
    source: String,
    result: Result<Vec<Host>, String>,
}

/// Ask the provider of the source NAME. Blocks for as long as the provider
/// takes, until CANCEL is set (which stops its clients); `None` when there is
/// no such source.
pub fn ask(config: &Config, name: &str, cancel: &AtomicBool) -> Option<Answer> {
    let source = config.discover.get(name)?;
    Some(Answer {
        source: name.to_string(),
        result: fetch(source, &config.defaults, cancel).map_err(|e| clean(&format!("{e:#}"))),
    })
}

impl Cache {
    /// Remember ANSWER. A source that failed keeps the hosts it had.
    pub fn record(&mut self, config: &Config, answer: Answer) {
        let Some(source) = config.discover.get(&answer.source) else {
            return;
        };
        let fingerprint = source.fingerprint(&config.defaults);
        let mut next = SourceCache {
            fingerprint: fingerprint.clone(),
            fetched_at: now(),
            ..SourceCache::default()
        };
        match answer.result {
            Ok(hosts) => next.hosts = hosts,
            Err(error) => {
                next.error = Some(error);
                if let Some(old) = self.sources.remove(&answer.source)
                    && old.fingerprint == fingerprint
                {
                    next.hosts = old.hosts;
                    next.fetched_at = old.fetched_at;
                }
            }
        }
        self.sources.insert(answer.source, next);
    }
}

/// Ask the providers of the sources NAMES, all at once, and return CACHE with
/// their answers.
pub fn refresh(config: &Config, mut cache: Cache, names: &[String]) -> Cache {
    let answers = thread::scope(|scope| {
        let threads = names
            .iter()
            .map(|name| scope.spawn(move || ask(config, name, &AtomicBool::new(false))))
            .collect::<Vec<_>>();
        // A thread that panicked leaves its source as it was.
        threads
            .into_iter()
            .filter_map(|thread| thread.join().ok().flatten())
            .collect::<Vec<_>>()
    });
    for answer in answers {
        cache.record(config, answer);
    }
    cache
}

/// What discovery knows about one console.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Info {
    /// The `[discover.NAME]` section that reported it.
    pub source: String,
    /// The last attempt to ask failed: this is what was known before.
    pub outdated: bool,
    pub details: Vec<(String, String)>,
}

/// A console name: what [`Config`] accepts, made from a provider's name.
pub(crate) fn console_name(name: &str) -> String {
    let word: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._-+".contains(c) {
                c
            } else {
                '-'
            }
        })
        .take(100)
        .collect();
    word.trim_start_matches('-').to_string()
}

/// Is ENTRY (the console called NAME) the host HOST of SOURCE? An ID says so
/// by itself; a name only within the same cloud or profile, where one that is
/// not set on either side counts as the same.
pub(crate) fn same_host(
    name: &str,
    entry: &Entry,
    source: &Source,
    host: &Host,
    defaults: &Entry,
) -> bool {
    if entry.kind != Some(source.kind) {
        return false;
    }
    let entry = entry
        .clone()
        .with_defaults(&defaults.clone().only_for(source.kind));
    let found = source
        .entry
        .clone()
        .with_defaults(&defaults.clone().only_for(source.kind));
    let agree = |a: Option<&String>, b: Option<&String>| a.is_none() || b.is_none() || a == b;
    let (target, same_account) = match source.kind {
        Kind::Openstack => (
            entry.server.as_deref(),
            agree(entry.cloud.as_ref(), found.cloud.as_ref())
                && agree(entry.project_id.as_ref(), host.project.as_ref()),
        ),
        _ => (
            entry.instance.as_deref(),
            agree(entry.profile.as_ref(), found.profile.as_ref()),
        ),
    };
    let target = target.unwrap_or(name);
    target == host.id || (same_account && target == host.name)
}

/// CONFIG with the cached hosts added as consoles, and what is known about
/// each console. No host is listed twice: a console of the configuration wins
/// over a host it names, and the first section (by name) over later ones.
pub fn apply(config: &Config, cache: &Cache) -> (Config, BTreeMap<String, Info>) {
    let mut out = config.clone();
    let mut info = BTreeMap::new();
    let mut new = Vec::new();
    // Server IDs and instance OCIDs are unique, whoever reports them.
    let mut reported = BTreeSet::new();
    for (source_name, source) in &config.discover {
        let Some(cached) = cache.current(config, source_name, source) else {
            continue;
        };
        for host in &cached.hosts {
            if !source.wants(&host.name) || !reported.insert((source.kind.as_str(), &host.id)) {
                continue;
            }
            let known = Info {
                source: source_name.clone(),
                outdated: cached.error.is_some(),
                details: host
                    .details
                    .iter()
                    .map(|(label, value)| (clean(label), clean(value)))
                    .collect(),
            };
            let mut written = false;
            let addresses = crate::ssh::Addresses::from_details(&host.details);
            for (name, entry) in &config.consoles {
                if same_host(name, entry, source, host, &config.defaults) {
                    info.insert(name.clone(), known.clone());
                    if let Some(entry) = out.consoles.get_mut(name)
                        && entry.addresses.is_none()
                    {
                        entry.addresses = Some(addresses.clone());
                    }
                    written = true;
                }
            }
            if !written {
                new.push((source_name, source, host, known));
            }
        }
    }
    let mut seen = BTreeSet::new();
    let shared: BTreeSet<String> = new
        .iter()
        .map(|(_, _, host, _)| console_name(&host.name))
        .filter(|name| !seen.insert(name.clone()))
        .collect();
    for (source_name, source, host, known) in new {
        let mut base = console_name(&host.name);
        if base.is_empty() {
            base = console_name(&host.id);
        }
        if base.is_empty() {
            continue;
        }
        if shared.contains(&base) || out.consoles.contains_key(&base) {
            // The project tells hosts of one section apart.
            let project = host
                .details
                .iter()
                .find(|(label, _)| label == "Project")
                .map(|(_, project)| console_name(project))
                .filter(|project| !project.is_empty());
            let from = project.unwrap_or_else(|| console_name(source_name));
            base = format!("{base}@{from}");
        }
        let mut name = base.clone();
        let mut n = 1;
        while out.consoles.contains_key(&name) {
            n += 1;
            name = format!("{base}-{n}");
        }
        let mut entry = source.entry.clone();
        match source.kind {
            Kind::Openstack => {
                entry.server = Some(host.id.clone());
                if host.project.is_some() {
                    entry.project_id.clone_from(&host.project);
                }
            }
            _ => {
                entry.instance = Some(host.id.clone());
                if host.compartment.is_some() {
                    entry.compartment_id.clone_from(&host.compartment);
                }
            }
        }
        entry.addresses = Some(crate::ssh::Addresses::from_details(&host.details));
        info.insert(name.clone(), known);
        out.consoles.insert(name, entry);
    }
    (out, info)
}

/// A configuration that lists the servers of one OpenStack project and
/// nothing else: CONFIG's consoles and `[discover]` sections are left out.
/// PROJECT is a name or an ID. CLOUD defaults to `$OS_CLOUD`, else the one of
/// CONFIG's OpenStack discovery or defaults. Settings of such a section (views,
/// ...), preferably one for the same cloud, apply to the consoles.
pub fn project_config(config: &Config, cloud: Option<&str>, project: &str) -> Result<Config> {
    if project.is_empty() || project == "*" || project.starts_with('-') {
        bail!("give the name or the ID of one OpenStack project");
    }
    let cloud = cloud
        .map(str::to_string)
        .or_else(|| std::env::var("OS_CLOUD").ok().filter(|c| !c.is_empty()));
    let sections = || {
        config
            .discover
            .values()
            .filter(|s| s.kind == Kind::Openstack)
    };
    let mut entry = sections()
        .find(|s| cloud.is_some() && s.entry.cloud == cloud)
        .or_else(|| sections().next())
        .map_or_else(Entry::default, |s| s.entry.clone());
    entry.kind = Some(Kind::Openstack);
    entry.cloud = cloud
        .or(entry.cloud)
        .or_else(|| config.defaults.cloud.clone());
    entry.project_id = None;
    // The project tells the cached answers apart.
    let name = match &entry.cloud {
        Some(cloud) => format!("{cloud}/{project}"),
        None => project.to_string(),
    };
    let mut source = Source::of(entry);
    source.projects = vec![project.to_string()];
    let mut defaults = config.defaults.clone();
    defaults.project_id = None;
    Ok(Config {
        defaults,
        consoles: BTreeMap::new(),
        discover: BTreeMap::from([(name, source)]),
        tui: config.tui.clone(),
    })
}

/// A fake provider client for tests, ready to be run.
#[cfg(test)]
pub(crate) fn fake_client(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt as _;
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    // A child another test forked meanwhile may hold the file open for
    // writing ("text file busy") until it execs: wait until it runs.
    for _ in 0..500 {
        match std::process::Command::new(path).output() {
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                thread::sleep(std::time::Duration::from_millis(10));
            }
            result => {
                result.unwrap();
                return;
            }
        }
    }
    panic!("the fake client stays busy");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(text: &str) -> Config {
        Config::parse(text, Path::new("config.toml")).unwrap()
    }

    fn cache(config: &Config, sources: &[(&str, &[(&str, &str)])]) -> Cache {
        let sources = sources
            .iter()
            .map(|(name, hosts)| {
                let cached = SourceCache {
                    fingerprint: config.discover[*name].fingerprint(&config.defaults),
                    fetched_at: now(),
                    error: None,
                    hosts: hosts
                        .iter()
                        .map(|(name, id)| {
                            let mut host = Host {
                                name: (*name).into(),
                                id: (*id).into(),
                                ..Host::default()
                            };
                            host.detail("Status", "ACTIVE\x1b[2J");
                            host
                        })
                        .collect(),
                };
                ((*name).to_string(), cached)
            })
            .collect();
        Cache { sources }
    }

    const TWO: &str = r#"
[consoles.web-1]
type = "openstack"
cloud = "prod"
description = "written down"

[discover.a]
type = "openstack"
cloud = "prod"
views = ["log"]
exclude = ["tmp-*"]

[discover.b]
type = "openstack"
cloud = "staging"
"#;

    #[test]
    fn hosts_become_consoles_and_written_ones_win() {
        let config = config(TWO);
        let cache = cache(
            &config,
            &[
                (
                    "a",
                    &[("web-1", "id-1"), ("db 1", "id-2"), ("tmp-x", "id-3")],
                ),
                ("b", &[("db 1", "id-4"), ("web-1", "id-5")]),
            ],
        );
        let (out, info) = apply(&config, &cache);
        let names: Vec<&str> = out.names().collect();
        assert_eq!(names, ["db-1@a", "db-1@b", "web-1", "web-1@b"]);
        // The written console keeps its settings and gets the details.
        assert_eq!(
            out.consoles["web-1"].description.as_deref(),
            Some("written down")
        );
        assert_eq!(info["web-1"].source, "a");
        assert_eq!(info["web-1"].details[0].1, "ACTIVE[2J");
        let found = &out.consoles["db-1@a"];
        assert_eq!(found.server.as_deref(), Some("id-2"));
        assert_eq!(found.views.as_ref().unwrap().len(), 1);
        out.console("db-1@a").unwrap();
        assert!(cache.stale(&config).is_empty());
    }

    #[test]
    fn discovered_addresses_reach_the_ssh_view() {
        let config = config(
            r#"
[discover.prod]
type = "openstack"
cloud = "prod"
views = ["log", "ssh"]
"#,
        );
        let mut cache = cache(&config, &[("prod", &[("web-1", "id-1")])]);
        for source in cache.sources.values_mut() {
            source.hosts[0].details = vec![
                ("FIP".into(), "192.0.2.7".into()),
                ("IP".into(), "10.0.0.5 (private)".into()),
            ];
        }
        let (found, _) = apply(&config, &cache);
        let console = found.console("web-1").unwrap();
        let crate::config::Target::Ssh(t) = &console.views[1].target else {
            panic!("expected an ssh view");
        };
        assert!(!t.needs_lookup());
        let cmd = t.command(&AtomicBool::new(false)).unwrap();
        assert_eq!(cmd.get_args().last().unwrap(), "192.0.2.7");
    }

    #[test]
    fn a_changed_section_is_asked_again_and_the_cache_round_trips() {
        let old = config(TWO);
        let answered = cache(&old, &[("a", &[("db", "id")]), ("b", &[])]);
        let changed = config(&TWO.replace("tmp-*", "other-*"));
        assert_eq!(answered.missing(&changed), ["a"]);
        assert!(apply(&changed, &answered).0.consoles.keys().eq(["web-1"]));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("console/discovery.json");
        answered.store(&path).unwrap();
        assert!(Cache::load(&path).missing(&old).is_empty());
        use std::os::unix::fs::PermissionsExt as _;
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0);
    }

    #[test]
    fn cancelling_stops_the_clients() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("openstack");
        fake_client(&script, "#!/bin/sh\n[ $# = 0 ] || exec sleep 60\n");
        let config = config(&format!(
            "[discover.a]\ntype = \"openstack\"\nopenstack_bin = \"{}\"",
            script.display()
        ));
        let cancel = AtomicBool::new(false);
        let started = std::time::Instant::now();
        let answer = thread::scope(|scope| {
            let asking = scope.spawn(|| ask(&config, "a", &cancel));
            thread::sleep(Duration::from_millis(300));
            cancel.store(true, Ordering::SeqCst);
            asking.join().unwrap().unwrap()
        });
        assert!(answer.result.is_err());
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn one_project_is_listed_without_the_rest_of_the_configuration() {
        let config = config(TWO);
        let one = project_config(&config, Some("staging"), "lab").unwrap();
        assert!(one.consoles.is_empty());
        assert!(one.discover.keys().eq(["staging/lab"]));
        let source = &one.discover["staging/lab"];
        assert_eq!(source.projects, ["lab"]);
        assert_eq!(source.entry.cloud.as_deref(), Some("staging"));
        // The settings come from the section of that cloud.
        let other = project_config(&config, Some("prod"), "lab").unwrap();
        assert!(other.discover["prod/lab"].entry.views.is_some());
        let answers = cache(&one, &[("staging/lab", &[("db", "id")])]);
        assert!(apply(&one, &answers).0.names().eq(["db"]));
        assert!(project_config(&config, None, "*").is_err());
    }

    #[test]
    fn no_host_is_listed_twice() {
        let config = config(
            r#"
[consoles.by-name]
type = "openstack"
server = "web"

[consoles.by-id]
type = "openstack"
cloud = "other"
server = "id-db"

[discover.a]
type = "openstack"
cloud = "prod"

[discover.b]
type = "openstack"
cloud = "prod"
"#,
        );
        let hosts: &[(&str, &str)] = &[("web", "id-web"), ("db", "id-db"), ("new", "id-new")];
        let cache = cache(&config, &[("a", hosts), ("b", hosts)]);
        let (out, info) = apply(&config, &cache);
        assert!(out.names().eq(["by-id", "by-name", "new"]));
        assert_eq!(info.len(), 3);
        assert_eq!(info["new"].source, "a");
    }

    #[test]
    fn a_failed_source_keeps_its_hosts() {
        let config = config(TWO);
        let mut known = cache(&config, &[("a", &[("db", "id")]), ("b", &[])]);
        known.record(
            &config,
            Answer {
                source: "a".into(),
                result: Err("no route".into()),
            },
        );
        assert_eq!(known.errors(&config), [("a".into(), "no route".into())]);
        assert_eq!(known.stale(&config), ["a"]);
        assert!(apply(&config, &known).1["db"].outdated);
    }

    #[test]
    fn sections_are_checked() {
        for bad in [
            "[discover.x]\ntype = \"vnc\"",
            "[discover.x]\ntype = \"oci\"\nprojects = [\"a\"]",
            "[discover.x]\ntype = \"openstack\"\nserver = \"a\"",
            "[discover.x]\ntype = \"openstack\"\nidentity = \"~/k\"",
            "[discover.x]\ntype = \"openstack\"\nnonsense = 1",
        ] {
            assert!(
                Config::parse(bad, Path::new("config.toml")).is_err(),
                "{bad}"
            );
        }
        for (pattern, name, expected) in [
            ("rofl-*", "rofl-10", true),
            ("rofl-?", "rofl-10", false),
            ("*-1*", "rofl-10", true),
            ("rofl", "rofl-10", false),
        ] {
            assert_eq!(glob(pattern, name), expected, "{pattern} {name}");
        }
    }
}
