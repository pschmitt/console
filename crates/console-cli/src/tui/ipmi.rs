//! Bounded, selection-aware background polling of matching IPMI hosts.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use console_core::config::{Config, Kind};
use console_core::ipmi::{Ipmi, Status};

use super::Picker;

const MAX_QUERIES: usize = 8;
const REFRESH: Duration = Duration::from_secs(30);

type Answer = (String, Ipmi, Status);

pub(super) struct Queries {
    send: Sender<Answer>,
    answers: Receiver<Answer>,
    running: BTreeSet<String>,
    known: BTreeMap<String, Ipmi>,
    watching: bool,
    fetch: Arc<dyn Fn(&Ipmi) -> Status + Send + Sync>,
}

impl Queries {
    pub(super) fn new() -> Self {
        let (send, answers) = mpsc::channel();
        Self {
            send,
            answers,
            running: BTreeSet::new(),
            known: BTreeMap::new(),
            watching: false,
            fetch: Arc::new(Ipmi::status),
        }
    }

    pub(super) fn active(&self) -> bool {
        self.watching || !self.running.is_empty()
    }

    pub(super) fn update(&mut self, config: &Config, picker: &mut Picker) {
        let visible = picker.visible();
        let selected = picker.selected().map(|i| picker.rows[i].name.clone());
        let mut matches = Vec::new();
        for i in visible {
            let row = &picker.rows[i];
            if !row.console.as_ref().is_ok_and(|c| c.kind == Kind::Ipmi) {
                continue;
            }
            let Some(entry) = config.consoles.get(&row.name) else {
                continue;
            };
            let Ok(ipmi) = entry.clone().with_defaults(&config.defaults).ipmi() else {
                continue;
            };
            if self.known.get(&row.name).is_some_and(|old| old != &ipmi) {
                picker.ipmi_status.remove(&row.name);
            }
            self.known.insert(row.name.clone(), ipmi);
            matches.push(row.name.clone());
        }
        self.watching = !matches.is_empty();
        while let Ok((name, ipmi, status)) = self.answers.try_recv() {
            self.running.remove(&name);
            if self.known.get(&name) == Some(&ipmi) {
                picker.ipmi_status.insert(name, (Instant::now(), status));
            }
        }

        for name in schedule(
            matches,
            selected.as_deref(),
            &self.running,
            &picker.ipmi_status,
            Instant::now(),
        ) {
            let Some(ipmi) = self.known.get(&name).cloned() else {
                continue;
            };
            self.running.insert(name.clone());
            let send = self.send.clone();
            let fetch = Arc::clone(&self.fetch);
            thread::spawn(move || {
                let status =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fetch(&ipmi)))
                        .unwrap_or(Status {
                            power: None,
                            faults: None,
                        });
                let _ = send.send((name, ipmi, status));
            });
        }
    }
}

fn schedule(
    mut matches: Vec<String>,
    selected: Option<&str>,
    running: &BTreeSet<String>,
    cache: &BTreeMap<String, (Instant, Status)>,
    now: Instant,
) -> Vec<String> {
    matches.retain(|name| {
        !running.contains(name)
            && cache
                .get(name)
                .is_none_or(|(at, _)| now.duration_since(*at) >= REFRESH)
    });
    // Never-refreshed hosts first, then the oldest results; the selected
    // host takes precedence over both. Keep a slot for a new selection.
    matches.sort_by_key(|name| {
        (
            selected != Some(name.as_str()),
            cache.get(name).map(|(at, _)| *at),
        )
    });
    let mut count = running.len();
    matches
        .into_iter()
        .filter(|name| {
            let limit = if selected == Some(name.as_str()) {
                MAX_QUERIES
            } else {
                MAX_QUERIES - 1
            };
            if count >= limit {
                return false;
            }
            count += 1;
            true
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefetches_only_ipmi_hosts_matching_the_group() {
        let config = Config::parse(
            "[consoles.a]\ntype = 'ipmi'\nhost = 'a.example.com'\npassword_command = 'true'\ngroup = 'rack-a'\n\
             [consoles.b]\ntype = 'ipmi'\nhost = 'b.example.com'\npassword_command = 'true'\ngroup = 'rack-a'\n\
             [consoles.c]\ntype = 'ipmi'\nhost = 'c.example.com'\npassword_command = 'true'\ngroup = 'rack-b'\n\
             [consoles.d]\ntype = 'command'\ncommand = 'true'\ngroup = 'rack-a'\n",
            std::path::Path::new("fixture.toml"),
        ).unwrap();
        let mut picker = Picker::new(&config, false);
        picker.only_group = Some("rack-a".into());
        picker.search("");
        let (send, receive) = mpsc::channel();
        let mut queries = Queries::new();
        queries.fetch = Arc::new(move |ipmi| {
            send.send(ipmi.host.clone()).unwrap();
            Status {
                power: Some(true),
                faults: Some(vec![]),
            }
        });
        queries.update(&config, &mut picker);
        let mut hosts = vec![
            receive.recv_timeout(Duration::from_secs(2)).unwrap(),
            receive.recv_timeout(Duration::from_secs(2)).unwrap(),
        ];
        hosts.sort();
        assert_eq!(hosts, ["a.example.com", "b.example.com"]);
        assert!(receive.try_recv().is_err());
    }

    #[test]
    fn prioritizes_selected_reserves_capacity_and_avoids_duplicate_or_fresh_queries() {
        let now = Instant::now();
        let names = (0..12).map(|i| format!("host-{i:02}")).collect::<Vec<_>>();
        let running = BTreeSet::from(["host-01".to_string()]);
        let cache = BTreeMap::from([(
            "host-02".into(),
            (
                now,
                Status {
                    power: Some(true),
                    faults: Some(vec![]),
                },
            ),
        )]);
        let chosen = schedule(names, Some("host-11"), &running, &cache, now);
        assert_eq!(chosen.first().map(String::as_str), Some("host-11"));
        assert_eq!(chosen.len(), MAX_QUERIES - 2);
        assert!(!chosen.contains(&"host-01".into()));
        assert!(!chosen.contains(&"host-02".into()));
        let mut saturated = running;
        saturated.extend(chosen);
        let next = schedule(
            vec!["new-selected".into(), "another".into()],
            Some("new-selected"),
            &saturated,
            &cache,
            now,
        );
        assert_eq!(next, ["new-selected"]);
    }

    #[test]
    fn new_hosts_are_fetched_before_refreshing_old_results() {
        let now = Instant::now();
        let cache = BTreeMap::from([(
            "old".into(),
            (
                now,
                Status {
                    power: None,
                    faults: None,
                },
            ),
        )]);
        assert_eq!(
            schedule(
                vec!["old".into(), "new".into()],
                None,
                &BTreeSet::new(),
                &cache,
                now + REFRESH
            ),
            ["new", "old"]
        );
    }
}
