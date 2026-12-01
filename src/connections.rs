//! Registering tenant database connections on first use, and evicting idle ones.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use laravel::config::database::{ConnectionConfig, Source};

use crate::{TenancyConfig, TenancyError, TenantKey};

/// The tenant connections registered with the application's database manager.
///
/// Holds at most [`TenancyConfig::connection_cache_size`] idle connections. A connection in use
/// by a running scope is never evicted, so a busy application may briefly hold more.
#[derive(Debug, Default)]
pub(crate) struct TenantConnections {
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    entries: HashMap<String, Entry>,
    clock: u64,
}

#[derive(Debug)]
struct Entry {
    /// Scopes currently using the connection.
    active: usize,
    /// When the connection was last entered, on `State::clock`.
    last_used: u64,
}

/// Marks a tenant connection as in use until dropped.
pub(crate) struct Lease {
    connections: Arc<TenantConnections>,
    name: String,
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut state = self.connections.lock();
        if let Some(entry) = state.entries.get_mut(&self.name) {
            entry.active = entry.active.saturating_sub(1);
        }
    }
}

impl TenantConnections {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Register the connection `name` for `key`'s database if it isn't registered, mark it in
    /// use, and evict idle connections beyond the cache size.
    pub(crate) fn enter(
        self: &Arc<Self>,
        name: &str,
        key: &TenantKey,
        config: &TenancyConfig,
    ) -> laravel::Result<Lease> {
        let manager = laravel::db::manager();
        let mut state = self.lock();
        state.clock += 1;
        let now = state.clock;

        if let Some(entry) = state.entries.get_mut(name) {
            entry.active += 1;
            entry.last_used = now;
        } else {
            let template = manager
                .configuration(&config.template_connection)
                .map_err(|_| unsupported(config, "it isn't defined"))?;
            let database = config.database_name(key)?;
            manager.add_connection(name, tenant_config(template, &database, config)?);
            state.entries.insert(
                name.to_owned(),
                Entry {
                    active: 1,
                    last_used: now,
                },
            );
        }

        for evicted in evict(&mut state, config.connection_cache_size.get()) {
            // Close the pools now, rather than when the last handle drops: application code may
            // still hold a handle to the connection. Evicted connections are idle, so nothing
            // checked out is interrupted.
            manager.disconnect(&evicted);
            manager.remove_connection(&evicted);
        }

        Ok(Lease {
            connections: Arc::clone(self),
            name: name.to_owned(),
        })
    }
}

impl TenantConnections {
    /// Unregister `name` and close its pools, such as before its database is dropped.
    pub(crate) fn forget(&self, name: &str) {
        let removed = self.lock().entries.remove(name).is_some();
        if removed {
            let manager = laravel::db::manager();
            manager.disconnect(name);
            manager.remove_connection(name);
        }
    }
}

/// Remove the least recently used idle entries until at most `capacity` remain.
fn evict(state: &mut State, capacity: usize) -> Vec<String> {
    let mut evicted = Vec::new();
    while state.entries.len() > capacity {
        let oldest = state
            .entries
            .iter()
            .filter(|(_, entry)| entry.active == 0)
            .min_by_key(|(_, entry)| entry.last_used)
            .map(|(name, _)| name.clone());
        let Some(name) = oldest else { break };
        state.entries.remove(&name);
        evicted.push(name);
    }
    evicted
}

/// The template's configuration with its database swapped for `database`.
fn tenant_config(
    mut template: ConnectionConfig,
    database: &str,
    config: &TenancyConfig,
) -> laravel::Result<ConnectionConfig> {
    // A reader or writer endpoint has its own URL, which would still point at the template's
    // database. Refuse rather than send tenant queries there.
    if template.read.is_some() || template.write.is_some() {
        return Err(unsupported(
            config,
            "read and write endpoints aren't supported in v0.1",
        ));
    }

    template.source = match template.source {
        Source::Url(url) => Source::Url(
            with_database(&url, database).map_err(|reason| unsupported(config, reason))?,
        ),
        #[cfg(feature = "postgres")]
        Source::Postgres(options) => Source::Postgres(options.database(database)),
        _ => {
            return Err(unsupported(
                config,
                "only URL and PostgreSQL sources are supported",
            ));
        }
    };

    Ok(template)
}

/// `url` with its path replaced by `/database`.
pub(crate) fn with_database(url: &str, database: &str) -> Result<String, &'static str> {
    let mut url = url::Url::parse(url).map_err(|_| "its URL can't be parsed")?;
    if url.cannot_be_a_base() {
        return Err("its URL has no database path");
    }
    url.set_path(&format!("/{database}"));
    Ok(url.into())
}

fn unsupported(config: &TenancyConfig, reason: &str) -> laravel::Error {
    TenancyError::UnsupportedTemplate {
        connection: config.template_connection.clone(),
        reason: reason.to_owned(),
    }
    .into_error()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(entries: &[(&str, usize, u64)]) -> State {
        State {
            entries: entries
                .iter()
                .map(|&(name, active, last_used)| (name.to_owned(), Entry { active, last_used }))
                .collect(),
            clock: 0,
        }
    }

    #[test]
    fn eviction_removes_the_least_recently_used_idle_entries() {
        let mut state = state(&[("a", 0, 1), ("b", 0, 3), ("c", 0, 2)]);

        assert_eq!(evict(&mut state, 1), ["a", "c"]);
        assert!(state.entries.contains_key("b"));
    }

    #[test]
    fn eviction_never_removes_an_entry_in_use() {
        let mut state = state(&[("a", 1, 1), ("b", 2, 2), ("c", 0, 3)]);

        assert_eq!(evict(&mut state, 1), ["c"]);
        assert_eq!(state.entries.len(), 2);
    }

    #[test]
    fn with_database_swaps_only_the_path() {
        assert_eq!(
            with_database(
                "postgres://root:secret@127.0.0.1:5432/postgres?sslmode=disable",
                "tenant_acme"
            )
            .unwrap(),
            "postgres://root:secret@127.0.0.1:5432/tenant_acme?sslmode=disable"
        );
        assert_eq!(
            with_database("postgres://root@localhost", "tenant_acme").unwrap(),
            "postgres://root@localhost/tenant_acme"
        );
    }

    #[test]
    fn with_database_rejects_urls_without_a_path() {
        assert!(with_database("not a url", "x").is_err());
        assert!(with_database("mailto:root@localhost", "x").is_err());
    }
}
