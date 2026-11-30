//! The hosts of the `[discover]` sections, for the command line: the cache
//! they are read from, and asking the providers again.

use std::collections::BTreeMap;

use console_core::Config;
use console_core::discovery::{self, Cache, Info};

/// The cache as it is on disk.
pub fn cache() -> Cache {
    Cache::path().map_or_else(Cache::default, |path| Cache::load(&path))
}

/// CONFIG with the cached hosts. Never contacts a provider.
pub fn cached(config: &Config) -> (Config, BTreeMap<String, Info>) {
    discovery::apply(config, &cache())
}

/// Write the cache.
pub fn store(cache: &Cache) -> anyhow::Result<()> {
    Cache::path().map_or(Ok(()), |path| cache.store(&path))
}

/// What went wrong, one line per problem.
pub fn problems(config: &Config, cache: &Cache, stored: anyhow::Result<()>) -> Vec<String> {
    cache
        .errors(config)
        .into_iter()
        .map(|(source, error)| format!("discovery {source}: {error}"))
        .chain(stored.err().map(|error| format!("{error:#}")))
        .collect()
}

/// Ask for NAMES and wait, report problems on stderr, and return CONFIG with
/// the hosts.
pub fn update(config: &Config, names: &[String]) -> Config {
    let cache = discovery::refresh(config, cache(), names);
    let stored = if names.is_empty() {
        Ok(())
    } else {
        store(&cache)
    };
    for problem in problems(config, &cache, stored) {
        eprintln!("console: {problem}");
    }
    discovery::apply(config, &cache).0
}
