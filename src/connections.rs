//! Registering tenant database connections on first use, and evicting idle ones.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use laravel::config::database::{ConnectionConfig, Source};
use laravel::db::Driver;

use crate::config::with_config;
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
    /// The tenant the connection was registered for.
    key: TenantKey,
    /// The database the connection reaches.
    database: String,
    /// Scopes currently using the connection.
    active: usize,
    /// Which registration this is, on `State::clock`. A lease releases only the registration it
    /// was taken on, so a lease that outlives `forget` can't release a later registration.
    generation: u64,
    /// When the connection was last entered, on `State::clock`.
    last_used: u64,
}

/// Marks a tenant connection as in use until dropped.
pub(crate) struct Lease {
    connections: Arc<TenantConnections>,
    name: String,
    generation: u64,
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut state = self.connections.lock();
        if let Some(entry) = state.entries.get_mut(&self.name)
            && entry.generation == self.generation
        {
            entry.active = entry.active.saturating_sub(1);
        }
    }
}

impl TenantConnections {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Lease the connection `name` for `key`'s database, registering it first if it isn't
    /// registered, and evict idle connections beyond the cache size.
    ///
    /// A new connection is built from the template and, unless
    /// [`TenancyConfig::verify_tenant_database`] is off, connected once to check that the server
    /// reports the expected database, before it's registered.
    pub(crate) async fn enter(
        self: &Arc<Self>,
        name: &str,
        key: &TenantKey,
        config: &TenancyConfig,
    ) -> laravel::Result<Lease> {
        if let Some(lease) = self.lease_registered(name, key, config) {
            return lease;
        }

        let manager = laravel::db::manager();
        let template = manager
            .configuration(&config.template_connection)
            .map_err(|_| unsupported(config, "it isn't defined"))?;
        let database = config.database_name(key)?;
        if central_database(config).as_deref() == Some(database.as_str()) {
            return Err(TenancyError::TenantIsCentral { database }.into_error());
        }
        let tenant = tenant_config(template, &database, config)?;
        if config.verify_tenant_database {
            // Boxed: the query's future is large, and `tenancy::run` holds this one.
            Box::pin(verify_database(
                &manager.connect(tenant.clone())?,
                &database,
            ))
            .await?;
        }

        let mut state = self.lock();
        // Another request may have registered the connection while this one verified it.
        if let Some(lease) = self.lease_entry(&mut state, name, key, config) {
            return lease;
        }
        if manager
            .connection_names()
            .iter()
            .any(|existing| existing == name)
        {
            // Registered by something other than this registry, such as application code at
            // runtime. Replacing it would hijack that connection.
            return Err(TenancyError::ConnectionNameTaken {
                name: name.to_owned(),
            }
            .into_error());
        }
        state.clock += 1;
        let now = state.clock;
        manager.add_connection(name, tenant);
        state.entries.insert(
            name.to_owned(),
            Entry {
                key: key.clone(),
                database,
                active: 1,
                generation: now,
                last_used: now,
            },
        );
        Self::evict_idle(&mut state, config);

        Ok(Lease {
            connections: Arc::clone(self),
            name: name.to_owned(),
            generation: now,
        })
    }

    /// Lease `name` if it's registered, or fail when it's registered for another tenant.
    fn lease_registered(
        self: &Arc<Self>,
        name: &str,
        key: &TenantKey,
        config: &TenancyConfig,
    ) -> Option<laravel::Result<Lease>> {
        let mut state = self.lock();
        self.lease_entry(&mut state, name, key, config)
    }

    /// [`lease_registered`](Self::lease_registered) with the lock held.
    fn lease_entry(
        self: &Arc<Self>,
        state: &mut State,
        name: &str,
        key: &TenantKey,
        config: &TenancyConfig,
    ) -> Option<laravel::Result<Lease>> {
        state.clock += 1;
        let now = state.clock;
        let entry = state.entries.get_mut(name)?;
        if entry.key != *key {
            return Some(Err(TenancyError::ConnectionNameConflict {
                name: name.to_owned(),
                registered: entry.key.to_string(),
                database: entry.database.clone(),
                key: key.to_string(),
            }
            .into_error()));
        }
        entry.active += 1;
        entry.last_used = now;
        let generation = entry.generation;
        Self::evict_idle(state, config);

        Some(Ok(Lease {
            connections: Arc::clone(self),
            name: name.to_owned(),
            generation,
        }))
    }

    fn evict_idle(state: &mut State, config: &TenancyConfig) {
        let manager = laravel::db::manager();
        for evicted in evict(state, config.connection_cache_size.get()) {
            // Close the pools now, rather than when the last handle drops: application code may
            // still hold a handle to the connection. Evicted connections are idle, so nothing
            // checked out is interrupted.
            manager.disconnect(&evicted);
            manager.remove_connection(&evicted);
        }
    }
}

/// The central connection's database name, as the driver reads it from its configuration.
pub(crate) fn central_database(config: &TenancyConfig) -> Option<String> {
    let name = config
        .central_connection
        .clone()
        .unwrap_or_else(|| laravel::config().database.default.clone());
    database_of(&name)
}

/// In database-per-tenant mode, the current default connection when it reaches a tenant's
/// database: one whose name has the tenant prefix and isn't the central database.
pub(crate) fn tenant_connection_in_use() -> Option<String> {
    laravel::context::Context::current()?;
    let config = with_config(Clone::clone).ok()?;
    if config.mode != crate::Mode::Database || config.database_prefix.is_empty() {
        return None;
    }
    let name = laravel::db::manager().default_connection_name();
    let database = database_of(&name)?;
    let is_tenant = database.starts_with(&config.database_prefix)
        && Some(&database) != central_database(&config).as_ref();
    is_tenant.then_some(name)
}

/// A connection's database name, as the driver reads it from its configuration.
pub(crate) fn database_of(connection: &str) -> Option<String> {
    let source = laravel::db::manager()
        .configuration(connection)
        .ok()?
        .source;
    match source {
        #[cfg(feature = "postgres")]
        Source::Url(url) if url.starts_with("postgres") => Some(postgres_database(
            &url.parse::<laravel::db::sqlx::postgres::PgConnectOptions>()
                .ok()?,
        )),
        Source::Url(url) => {
            let url = url::Url::parse(&url).ok()?;
            Some(url.path().trim_start_matches('/').to_owned()).filter(|name| !name.is_empty())
        }
        #[cfg(feature = "postgres")]
        Source::Postgres(options) => Some(postgres_database(&options)),
        _ => None,
    }
}

/// The database PostgreSQL connects to with `options`: the one named, or, when none is (as in
/// `postgres://app@host`), the user name, as the server defaults to.
#[cfg(feature = "postgres")]
fn postgres_database(options: &laravel::db::sqlx::postgres::PgConnectOptions) -> String {
    options
        .get_database()
        .unwrap_or_else(|| options.get_username())
        .to_owned()
}

/// Fail unless `connection` reaches `expected`, as the server reports it.
async fn verify_database(
    connection: &laravel::db::AnyConnection,
    expected: &str,
) -> laravel::Result<()> {
    let sql = match connection.driver() {
        Driver::Postgres => "SELECT current_database()::text",
        Driver::MySql | Driver::MariaDb => "SELECT DATABASE()",
        Driver::Sqlite => return Ok(()),
    };
    let actual = connection.query(sql).scalar::<String>().await;
    connection.close().await;

    let actual = actual?;
    if actual.as_deref() == Some(expected) {
        Ok(())
    } else {
        Err(TenancyError::DatabaseMismatch {
            expected: expected.to_owned(),
            actual,
        }
        .into_error())
    }
}

impl TenantConnections {
    /// The execution-time check, run before every query in database-per-tenant mode: a query on
    /// a tenant connection this registry registered runs only inside that tenant's scope. A
    /// query built in one scope and run after it (a `for_tenant()` builder awaited later, or a
    /// task that kept the connection but lost the scope) is refused rather than reach a database
    /// with no tenant checked.
    pub(crate) fn check_query(&self, connection: &str) -> laravel::Result<()> {
        let registered = self.lock().entries.contains_key(connection);
        if registered && !crate::tenancy::in_scope_of(connection) {
            return Err(TenancyError::TenantConnectionOutsideScope {
                connection: connection.to_owned(),
            }
            .into_error());
        }
        Ok(())
    }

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
///
/// Refuses a URL with a `dbname` query parameter: `SQLx` applies it after the path, so every
/// tenant would connect to the template's database.
pub(crate) fn with_database(url: &str, database: &str) -> Result<String, &'static str> {
    let mut url = url::Url::parse(url).map_err(|_| "its URL can't be parsed")?;
    if url.cannot_be_a_base() {
        return Err("its URL has no database path");
    }
    if url
        .query_pairs()
        .any(|(key, _)| key.eq_ignore_ascii_case("dbname"))
    {
        return Err(
            "its URL has a `dbname` parameter, which would override every tenant's database",
        );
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
                .map(|&(name, active, last_used)| {
                    (
                        name.to_owned(),
                        Entry {
                            key: TenantKey::parse(name).unwrap(),
                            database: name.to_owned(),
                            active,
                            generation: last_used,
                            last_used,
                        },
                    )
                })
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

    /// REVIEW-2 unverified suspicion: a lease taken before `forget` (as `tenants:drop-database`
    /// does) and dropped after the tenant was entered again releases the *new* entry, so a
    /// connection still in use could be evicted.
    #[test]
    fn a_lease_from_before_forget_does_not_release_the_new_entry() {
        let connections = Arc::new(TenantConnections::default());
        let entry = |generation| {
            state(&[("acme", 1, generation)])
                .entries
                .remove("acme")
                .unwrap()
        };

        connections.lock().entries.insert("acme".into(), entry(1));
        let old = Lease {
            connections: Arc::clone(&connections),
            name: "acme".into(),
            generation: 1,
        };
        // What `forget` does to the registry, without the database manager.
        connections.lock().entries.remove("acme");
        // The tenant is entered again: a new registration, in use by a new scope.
        connections.lock().entries.insert("acme".into(), entry(2));

        drop(old);
        assert_eq!(
            connections.lock().entries["acme"].active,
            1,
            "the old lease released the new scope's connection"
        );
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
    fn with_database_rejects_a_dbname_parameter() {
        for url in [
            "postgres://root@localhost/app?dbname=central",
            "postgres://root@localhost/app?sslmode=disable&DbName=central",
            "postgres://root@localhost/app?%64bname=central",
        ] {
            assert!(with_database(url, "tenant_acme").is_err(), "{url}");
        }
    }

    #[test]
    fn with_database_rejects_urls_without_a_path() {
        assert!(with_database("not a url", "x").is_err());
        assert!(with_database("mailto:root@localhost", "x").is_err());
    }
}
