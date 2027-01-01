//! Registering tenant database connections on first use, and evicting idle ones.

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, PoisonError};

#[cfg(feature = "postgres")]
use laravel::config::database::PostgresOptions;
use laravel::config::database::{ConnectionConfig, Source};
use laravel::db::Driver;

use crate::config::with_config;
use crate::{StoredIdentity, TenancyConfig, TenancyError, TenantKey};

/// Why a tenant connection is being entered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Purpose {
    /// Ordinary tenant work. A new registration needs the tenant to be ready: its database
    /// exists and is marked provisioned. An entry registered for provisioning and not yet ready
    /// is refused.
    Request,
    /// [`Tenants::provision`](crate::Tenants::provision) and the commands built on it: the
    /// database exists, but may not be ready yet.
    Provisioning,
}

/// The tenant connections registered with the application's database manager.
///
/// Holds at most [`TenancyConfig::connection_cache_size`] idle connections. A connection in use
/// by a running scope is never evicted, so a busy application may briefly hold more.
#[derive(Debug, Default)]
pub(crate) struct TenantConnections {
    state: Mutex<State>,
    /// Told when a place may have come free, for [`slot`](TenantConnections::slot).
    freed: tokio::sync::Notify,
    /// Set once row-level security was found to hold, by [`rls::check`](crate::rls::check).
    rows_checked: tokio::sync::OnceCell<()>,
}

#[derive(Debug, Default)]
struct State {
    entries: HashMap<String, Entry>,
    clock: u64,
    /// Places held for connections being checked before they're registered.
    opening: usize,
}

#[derive(Debug)]
struct Entry {
    /// The tenant the connection was registered for.
    key: TenantKey,
    /// The database the connection reaches.
    database: String,
    /// The registered server it's on, or `None` for the default server.
    server: Option<String>,
    /// Whether that's a schema in the central database.
    schema: bool,
    /// Scopes currently using the connection.
    active: usize,
    /// Which registration this is, on `State::clock`. A lease releases only the registration it
    /// was taken on, so a lease that outlives `forget` can't release a later registration.
    generation: u64,
    /// When the connection was last entered, on `State::clock`.
    last_used: u64,
    /// Whether the tenant was ready when registered, or was marked ready by provisioning since.
    /// A connection registered for provisioning isn't, until provisioning finishes.
    ready: bool,
    /// What the database was when last checked: its marker's identity, and on SQLite its file.
    check: Check,
}

/// What a registered tenant connection is checked against, and when it was last checked.
#[derive(Debug, Clone)]
struct Check {
    /// The connection's configuration, for checking with a fresh connection.
    config: ConnectionConfig,
    /// What the server must report: the database's name, or SQLite's canonical path.
    expected: String,
    /// The marker's identity when last checked. `None` for a database marked before identities
    /// existed, or when checks are off.
    identity: Option<String>,
    /// Whether to check the database again on an interval and after failed queries: off when
    /// both [`TenancyConfig::verify_tenant_database`] and
    /// [`TenancyConfig::check_tenant_readiness`] are.
    revalidate: bool,
    /// Whether that check also compares the database the server reports
    /// ([`TenancyConfig::verify_tenant_database`]).
    verify_name: bool,
    /// When the database was last checked.
    checked: std::time::Instant,
    /// Queries started on the connection that haven't reported success: failed, or still
    /// running. Read when no scope holds the connection.
    pending: u64,
    /// The tenant's maintenance, read from its marker at registration and at each revalidation:
    /// see [`maintenance`](crate::maintenance).
    maintenance: Option<crate::maintenance::Maintenance>,
    /// On SQLite, the tenant file's path and identity at registration, checked on every entry.
    #[cfg(feature = "sqlite")]
    file: Option<(
        std::path::PathBuf,
        Option<crate::database::sqlite::FileIdentity>,
    )>,
}

/// The outcome of looking a registered connection up.
enum Looked {
    /// Leased.
    Lease(Lease),
    /// Due a check with a fresh connection before it's leased again.
    Due { generation: u64, check: Box<Check> },
    /// Its SQLite file isn't the one registered, or the tenant's stored identity isn't the one
    /// it was registered with: forget it and register again.
    Stale { generation: u64 },
}

/// Marks a tenant connection as in use until dropped.
pub(crate) struct Lease {
    connections: Arc<TenantConnections>,
    name: String,
    generation: u64,
}

impl Lease {
    /// The registration this lease was taken on.
    pub(crate) const fn generation(&self) -> u64 {
        self.generation
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut state = self.connections.lock();
        if let Some(entry) = state.entries.get_mut(&self.name)
            && entry.generation == self.generation
        {
            entry.active = entry.active.saturating_sub(1);
            if entry.active == 0 {
                self.connections.freed.notify_waiters();
            }
        }
    }
}

/// A place for one more tenant's connection, held while it's checked and registered.
struct Slot<'a>(&'a TenantConnections);

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.opening = state.opening.saturating_sub(1);
        drop(state);
        self.0.freed.notify_waiters();
    }
}

impl TenantConnections {
    /// Take a place for the connection `name` within [`TenancyConfig::max_open_tenants`]: at the
    /// limit, the connection idle longest is closed for it, and while there's none it waits. `None`
    /// when another request registered `name` meanwhile, so there may be one to share.
    async fn slot(&self, name: &str, config: &TenancyConfig) -> laravel::Result<Option<Slot<'_>>> {
        let mut waited = false;
        let deadline = tokio::time::Instant::now() + config.open_tenants_wait;
        loop {
            // Listening before looking, so nothing that comes free in between is missed.
            let mut freed = std::pin::pin!(self.freed.notified());
            freed.as_mut().enable();
            {
                let mut state = self.lock();
                if waited && state.entries.contains_key(name) {
                    return Ok(None);
                }
                let limit = config
                    .max_open_tenants
                    .map_or(usize::MAX, NonZeroUsize::get);
                if state.entries.len() + state.opening >= limit
                    && let Some(oldest) = oldest_idle(&state)
                {
                    state.entries.remove(&oldest);
                    let manager = laravel::db::manager();
                    manager.disconnect(&oldest);
                    manager.remove_connection(&oldest);
                }
                if state.entries.len() + state.opening < limit {
                    state.opening += 1;
                    return Ok(Some(Slot(self)));
                }
                if tokio::time::Instant::now() >= deadline {
                    return Err(TenancyError::TenantConnectionsBusy { limit }.into_error());
                }
            }
            let _ = tokio::time::timeout_at(deadline, freed).await;
            waited = true;
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Lease the connection `name` for `key`'s database, registering it first if it isn't
    /// registered, and evict idle connections beyond the cache size.
    ///
    /// A new connection is built from the template and, unless
    /// [`TenancyConfig::verify_tenant_database`] is off, connected once to check that the server
    /// reports the expected database, before it's registered.
    ///
    /// For a request, `stored` is the identity the application stored for the tenant. When it's
    /// tracked, registration reads the marker whatever the checks say and refuses a database
    /// whose identity differs, and an existing registration is used only while its identity is
    /// the stored one: the tenant's row is loaded per request, so a tenant provisioned again
    /// under the same key is seen at once, without waiting for the revalidation interval.
    pub(crate) async fn enter(
        self: &Arc<Self>,
        name: &str,
        key: &TenantKey,
        config: &TenancyConfig,
        purpose: Purpose,
        stored: &StoredIdentity,
    ) -> laravel::Result<Lease> {
        let stored = if purpose == Purpose::Request {
            stored
        } else {
            // Provisioning compares identities itself, under the tenant's migration lock.
            &StoredIdentity::Untracked
        };
        if !stored.is_tracked() && purpose == Purpose::Request {
            warn_untracked_once();
        }
        let _slot = match self
            .lease_or_slot(name, key, config, purpose, stored)
            .await?
        {
            Ok(lease) => return Ok(lease),
            Err(slot) => slot,
        };

        let manager = laravel::db::manager();
        // On a registered server, the template pointed at it.
        let template = crate::servers::template_config(config)?;
        let driver = crate::driver::tenant_driver(config)?;
        let database = crate::driver::database_name(config, key)?;
        // Boxed: on MySQL this asks the server.
        if Box::pin(crate::protected::is_protected(
            config,
            &database,
            config.verify_tenant_database,
        ))
        .await?
        {
            return Err(TenancyError::TenantIsCentral { database }.into_error());
        }
        let target = Target::new(driver, &database, config)?;
        Box::pin(crate::placement::require_traceable(key)).await?;
        let credentials = Box::pin(credentials_for(driver, key, config, purpose)).await?;
        let tenant = tenant_config(template, &target, config, credentials.as_ref())?;
        let Checked {
            identity,
            maintenance,
        } = Box::pin(check_new(&target, &tenant, key, config, purpose, stored)).await?;

        let mut state = self.lock();
        // Another request may have registered the connection while this one verified it.
        match self.lease_entry(&mut state, name, key, config, purpose, false, stored) {
            Some(Ok(Looked::Lease(lease))) => return Ok(lease),
            Some(Err(error)) => return Err(error),
            Some(Ok(Looked::Stale { .. })) => {
                return Err(identity_mismatch(key, &database, stored));
            }
            Some(Ok(Looked::Due { .. })) => {
                unreachable!("an entry leased without checks is never due")
            }
            None => {}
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
        let check = Check {
            config: tenant.clone(),
            expected: target.expected.clone(),
            identity,
            revalidate: config.verify_tenant_database
                || config.check_tenant_readiness
                || stored.is_tracked(),
            verify_name: config.verify_tenant_database,
            checked: std::time::Instant::now(),
            pending: 0,
            maintenance,
            #[cfg(feature = "sqlite")]
            file: target.path.clone().map(|path| {
                let identity = crate::database::sqlite::identity(&path);
                (path, identity)
            }),
        };
        manager.add_connection(name, tenant);
        state.entries.insert(
            name.to_owned(),
            Entry {
                key: key.clone(),
                database,
                server: crate::servers::current_name(),
                schema: target.schema_of.is_some(),
                active: 1,
                generation: now,
                last_used: now,
                ready: purpose == Purpose::Request,
                check,
            },
        );
        Self::evict_idle(&mut state, config);

        Ok(Lease {
            connections: Arc::clone(self),
            name: name.to_owned(),
            generation: now,
        })
    }

    /// With row-level security, lease the connection for `key`'s rows in the shared database, and
    /// return its name: a copy of [`rls::source`](crate::rls::source) whose every session starts
    /// with the tenant's key in the setting the policies read.
    pub(crate) async fn enter_rows(
        self: &Arc<Self>,
        key: &TenantKey,
        config: &TenancyConfig,
    ) -> laravel::Result<(String, Lease)> {
        let name = format!("{ROWS}{key}");
        let look = |state: &mut State| {
            let untracked = StoredIdentity::Untracked;
            let found = self.lease_entry(
                state,
                &name,
                key,
                config,
                Purpose::Request,
                false,
                &untracked,
            );
            match found {
                Some(Ok(Looked::Lease(lease))) => Some(Ok(lease)),
                Some(Err(error)) => Some(Err(error)),
                _ => None,
            }
        };
        let _slot = loop {
            if let Some(found) = look(&mut self.lock()) {
                return found.map(|lease| (name.clone(), lease));
            }
            if let Some(slot) = self.slot(&name, config).await? {
                break slot;
            }
        };
        let manager = laravel::db::manager();
        let source = crate::rls::source(config);
        self.rows_checked
            .get_or_try_init(|| async {
                let connection = manager.connection(&source)?.outside_transaction();
                crate::rls::check(&connection, config).await
            })
            .await?;
        let mut connection = manager.configuration(&source)?;
        // The setting's name is the package's, and a key is lowercase letters, digits, `_` and `-`.
        connection
            .init_sql
            .push(laravel::db::SqlSafeStr::into_sql_str(
                laravel::db::AssertSqlSafe(format!(
                    "SELECT set_config('{}', '{key}', false)",
                    crate::rls::SETTING
                )),
            ));
        let mut state = self.lock();
        // Another request may have registered it meanwhile.
        if let Some(found) = look(&mut state) {
            return found.map(|lease| (name.clone(), lease));
        }
        if manager.connection_names().contains(&name) {
            return Err(TenancyError::ConnectionNameTaken { name }.into_error());
        }
        state.clock += 1;
        let now = state.clock;
        let database = database_of(&source).unwrap_or_default();
        manager.add_connection(&name, connection.clone());
        state.entries.insert(
            name.clone(),
            Entry {
                key: key.clone(),
                database: database.clone(),
                server: None,
                schema: false,
                active: 1,
                generation: now,
                last_used: now,
                ready: true,
                check: Check {
                    config: connection,
                    expected: database,
                    identity: None,
                    revalidate: false,
                    verify_name: false,
                    checked: std::time::Instant::now(),
                    pending: 0,
                    maintenance: None,
                    #[cfg(feature = "sqlite")]
                    file: None,
                },
            },
        );
        Self::evict_idle(&mut state, config);
        Ok((
            name.clone(),
            Lease {
                connections: Arc::clone(self),
                name,
                generation: now,
            },
        ))
    }

    /// Lease `name` as [`lease_existing`](Self::lease_existing) does, or the place to register it in.
    async fn lease_or_slot(
        self: &Arc<Self>,
        name: &str,
        key: &TenantKey,
        config: &TenancyConfig,
        purpose: Purpose,
        stored: &StoredIdentity,
    ) -> laravel::Result<Result<Lease, Slot<'_>>> {
        loop {
            if let Some(lease) = self
                .lease_existing(name, key, config, purpose, stored)
                .await?
            {
                return Ok(Ok(lease));
            }
            if let Some(slot) = self.slot(name, config).await? {
                return Ok(Err(slot));
            }
        }
    }

    /// Lease `name` if it's registered and still its tenant's database; `None` when it must be
    /// registered (again).
    async fn lease_existing(
        self: &Arc<Self>,
        name: &str,
        key: &TenantKey,
        config: &TenancyConfig,
        purpose: Purpose,
        stored: &StoredIdentity,
    ) -> laravel::Result<Option<Lease>> {
        // A registered connection is leased as it is, checked again first when it's due, or
        // forgotten and registered afresh when its database isn't the one it registered.
        for _ in 0..2 {
            let looked = {
                let mut state = self.lock();
                self.lease_entry(&mut state, name, key, config, purpose, true, stored)
            };
            match looked {
                None => break,
                Some(Err(error)) => return Err(error),
                Some(Ok(Looked::Lease(lease))) => return Ok(Some(lease)),
                Some(Ok(Looked::Stale { generation })) => {
                    self.forget_generation(name, generation);
                    break;
                }
                Some(Ok(Looked::Due { generation, check })) => {
                    if let Some(maintenance) = Box::pin(still_the_same(&check)).await {
                        self.checked(name, generation, maintenance);
                    } else {
                        self.forget_generation(name, generation);
                        break;
                    }
                }
            }
        }
        Ok(None)
    }

    /// Lease the registered `name`, or say it's due a check or stale; `None` when it isn't
    /// registered, or an error when it's registered for another tenant or isn't ready.
    ///
    /// A request whose tenant's stored identity isn't the one the entry was registered with
    /// finds it stale, with or without `checks`: the tenant was provisioned again since.
    #[allow(clippy::too_many_arguments)]
    fn lease_entry(
        self: &Arc<Self>,
        state: &mut State,
        name: &str,
        key: &TenantKey,
        config: &TenancyConfig,
        purpose: Purpose,
        checks: bool,
        stored: &StoredIdentity,
    ) -> Option<laravel::Result<Looked>> {
        state.clock += 1;
        let now = state.clock;
        let entry = state.entries.get_mut(name)?;
        if purpose == Purpose::Request && !entry.ready {
            // Registered by provisioning in this process, which hasn't finished.
            return Some(Err(not_ready(key, config)));
        }
        if entry.key != *key {
            return Some(Err(TenancyError::ConnectionNameConflict {
                name: name.to_owned(),
                registered: entry.key.to_string(),
                database: entry.database.clone(),
                key: key.to_string(),
            }
            .into_error()));
        }
        if entry.server != crate::servers::current_name() {
            // The connection reaches the database on another server than the tenant names now.
            return Some(Err(crate::servers::moved(
                key,
                entry.server.as_deref(),
                crate::servers::current_name().as_deref(),
            )));
        }
        // The tenant had a database and has a schema now, or the other way round.
        let moved = !name.starts_with(ROWS) && entry.schema != crate::placement::in_schema();
        if moved || purpose == Purpose::Request && !stored.accepts(entry.check.identity.as_deref())
        {
            return Some(Ok(Looked::Stale {
                generation: entry.generation,
            }));
        }
        if checks && purpose == Purpose::Request {
            let generation = entry.generation;
            #[cfg(feature = "sqlite")]
            if !entry.check.same_file() {
                return Some(Ok(Looked::Stale { generation }));
            }
            let due = entry.check.revalidate
                && (entry.check.checked.elapsed() >= config.readiness_revalidate_interval
                    || (entry.active == 0 && entry.check.pending > 0));
            if due {
                return Some(Ok(Looked::Due {
                    generation,
                    check: Box::new(entry.check.clone()),
                }));
            }
        }
        entry.active += 1;
        entry.last_used = now;
        let generation = entry.generation;
        Self::evict_idle(state, config);

        Some(Ok(Looked::Lease(Lease {
            connections: Arc::clone(self),
            name: name.to_owned(),
            generation,
        })))
    }

    /// Record that the registration `generation` of `name` was checked just now.
    fn checked(
        &self,
        name: &str,
        generation: u64,
        maintenance: Option<crate::maintenance::Maintenance>,
    ) {
        if let Some(entry) = self.lock().entries.get_mut(name)
            && entry.generation == generation
        {
            entry.check.checked = std::time::Instant::now();
            entry.check.pending = 0;
            entry.check.maintenance = maintenance;
        }
    }

    /// The maintenance recorded for the registration `generation` of `name`, as its marker said
    /// at registration or at the last revalidation; `None` when it isn't down or isn't
    /// registered.
    pub(crate) fn maintenance_of(
        &self,
        name: &str,
        generation: Option<u64>,
    ) -> Option<crate::maintenance::Maintenance> {
        let state = self.lock();
        let entry = state.entries.get(name)?;
        if generation.is_some_and(|generation| generation != entry.generation) {
            return None;
        }
        entry.check.maintenance.clone()
    }

    /// Record that `name`'s tenant was taken down or brought up by this process, so its own
    /// requests see it at once.
    pub(crate) fn set_maintenance(
        &self,
        name: &str,
        maintenance: Option<crate::maintenance::Maintenance>,
    ) {
        if let Some(entry) = self.lock().entries.get_mut(name) {
            entry.check.maintenance = maintenance;
        }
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
    if crate::schemas::of(&laravel::db::manager().configuration(&name).ok()?).is_some() {
        return Some(name);
    }
    let database = database_of(&name)?;
    let driver = laravel::db::manager().connection(&name).ok()?.driver();
    let is_tenant = database.starts_with(&config.database_prefix)
        && !central_database(&config)
            .is_some_and(|central| crate::protected::same_name(driver, &central, &database));
    is_tenant.then_some(name)
}

/// A connection's database name, as the driver reads it from its configuration. For SQLite it's
/// the file's name without its extension, so `tenant_acme.sqlite` is `tenant_acme`: the central
/// and template protections then compare it like a server's database name, which errs on the
/// side of refusing (two files of the same name in different directories count as the same).
/// The user a PostgreSQL connection logs in as, or `None` when it isn't one or can't be told.
#[cfg(feature = "postgres")]
pub(crate) fn postgres_user_of(connection: &str) -> Option<String> {
    let source = laravel::db::manager()
        .configuration(connection)
        .ok()?
        .source;
    let user = postgres_options(&source)?.username;
    Some(user).filter(|user| !user.is_empty())
}

pub(crate) fn database_of(connection: &str) -> Option<String> {
    let source = laravel::db::manager()
        .configuration(connection)
        .ok()?
        .source;
    match source {
        #[cfg(feature = "postgres")]
        Source::Url(url) if is_postgres_url(&url) => {
            Some(postgres_database(&postgres_options(&Source::Url(url))?))
        }
        #[cfg(feature = "mysql")]
        Source::Url(url) if url.starts_with("mysql:") || url.starts_with("mariadb:") => {
            mysql_url_database(&url)
        }
        Source::Url(url) if url.starts_with("sqlite:") => sqlite_stem(&sqlite_url_path(&url)?),
        Source::Url(url) => {
            let url = url::Url::parse(&url).ok()?;
            Some(url.path().trim_start_matches('/').to_owned()).filter(|name| !name.is_empty())
        }
        #[cfg(feature = "postgres")]
        Source::Postgres(options) => Some(postgres_database(&options)),
        #[cfg(feature = "mysql")]
        Source::MySql(options) | Source::MariaDb(options) => options.database,
        #[cfg(feature = "sqlite")]
        Source::Sqlite(options) => sqlite_stem(&options.filename),
        #[allow(
            unreachable_patterns,
            reason = "reachable with other drivers' features"
        )]
        _ => None,
    }
}

/// The file an SQLite connection opens, as its configuration gives it, with a relative path
/// joined to the application's base path as Laravel Rust 0.3 joins it; `None` for an in-memory
/// database or another driver.
#[cfg_attr(not(feature = "sqlite"), allow(dead_code))]
pub(crate) fn sqlite_path_of(connection: &str) -> Option<std::path::PathBuf> {
    let source = laravel::db::manager()
        .configuration(connection)
        .ok()?
        .source;
    let path = match source {
        Source::Url(url) if url.starts_with("sqlite:") => sqlite_url_path(&url)?,
        #[cfg(feature = "sqlite")]
        Source::Sqlite(options) if !options.in_memory => options.filename,
        _ => return None,
    };
    sqlite_stem(&path)?;
    Some(if path.is_absolute() {
        path
    } else {
        laravel::config().app.base_path.join(path)
    })
}

/// The file an `sqlite:` URL names, percent-decoded as Laravel Rust decodes it.
fn sqlite_url_path(url: &str) -> Option<std::path::PathBuf> {
    let rest = url
        .strip_prefix("sqlite://")
        .or_else(|| url.strip_prefix("sqlite:"))?;
    let file = rest.split_once('?').map_or(rest, |(file, _)| file);
    Some(std::path::PathBuf::from(percent_decode(file)?))
}

/// `text` with `%XX` escapes decoded, as an SQLite URL's file name is decoded; `None` when the
/// result isn't UTF-8 or an escape is malformed, where Laravel Rust would substitute characters:
/// such a template is never matched.
pub(crate) fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = text.get(index + 1..index + 3)?;
            decoded.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

/// An SQLite file's name without its extension; `None` for an in-memory database.
fn sqlite_stem(path: &std::path::Path) -> Option<String> {
    if path.as_os_str().is_empty() || path == std::path::Path::new(":memory:") {
        return None;
    }
    Some(path.file_stem()?.to_str()?.to_owned())
}

/// The database PostgreSQL connects to with `options`: the one named, or, when none is (as in
/// `postgres://app@host`), the user name, as the server defaults to.
#[cfg(feature = "postgres")]
fn postgres_database(options: &PostgresOptions) -> String {
    options
        .database
        .clone()
        .unwrap_or_else(|| options.username.clone())
}

/// Whether `url` is a PostgreSQL URL, by its scheme.
#[cfg(feature = "postgres")]
fn is_postgres_url(url: &str) -> bool {
    url.starts_with("postgres:") || url.starts_with("postgresql:")
}

/// A PostgreSQL connection's options as Laravel Rust 0.3 reads them from `source`: typed options
/// as they are, or a URL read by the framework's rules (`localhost:5432`, user `postgres` and
/// `sslmode=prefer` unless it says otherwise; `host`, `port`, `user`, `password`, `dbname`,
/// `sslmode` and `sslrootcert` parameters override the rest). The framework has no public
/// parser, so this one follows it, and reads only what the package needs. Unlike `SQLx`, no
/// `PG*` environment variable is read. `None` for another driver, or a URL that can't be read.
#[cfg(feature = "postgres")]
pub(crate) fn postgres_options(source: &Source) -> Option<PostgresOptions> {
    let url = match source {
        Source::Postgres(options) => return Some(options.clone()),
        Source::Url(url) if is_postgres_url(url) => url,
        _ => return None,
    };
    let parsed = url::Url::parse(url).ok()?;
    let mut options = PostgresOptions::new();
    if let Some(host) = parsed.host_str().filter(|host| !host.is_empty()) {
        options.host = url_decode(host.trim_start_matches('[').trim_end_matches(']'));
    }
    if let Some(port) = parsed.port() {
        options.port = port;
    }
    if !parsed.username().is_empty() {
        options.username = url_decode(parsed.username());
    }
    if let Some(password) = parsed.password() {
        options.password = Some(url_decode(password));
    }
    let database = parsed.path().trim_start_matches('/');
    if !database.is_empty() {
        options.database = Some(url_decode(database));
    }
    for (key, value) in parsed.query_pairs() {
        match key.as_ref() {
            "host" if value.starts_with('/') => {
                options.socket = Some(value.into_owned().into());
            }
            "host" if !value.is_empty() => options.host = value.into_owned(),
            "port" => options.port = value.parse().ok()?,
            "user" => options.username = value.into_owned(),
            "password" => options.password = Some(value.into_owned()),
            "dbname" => options.database = Some(value.into_owned()),
            "sslmode" | "ssl-mode" => options.ssl_mode = value.parse().ok()?,
            "sslrootcert" => options.ssl_root_cert = Some(value.into_owned().into()),
            _ => {}
        }
    }
    Some(options)
}

/// The database a MySQL URL names: its path, percent-decoded.
#[cfg(feature = "mysql")]
fn mysql_url_database(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let database = parsed.path().trim_start_matches('/');
    (!database.is_empty()).then(|| url_decode(database))
}

/// `text` percent-decoded, as the framework decodes URL parts: `%XX` becomes its byte, anything
/// else (`+` and a `%` without two hex digits included) stays as written, and invalid UTF-8 is
/// replaced.
#[cfg(any(feature = "postgres", feature = "mysql"))]
pub(crate) fn url_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let hex = |at: usize| {
            bytes
                .get(at)
                .and_then(|byte| char::from(*byte).to_digit(16))
        };
        if bytes[index] == b'%'
            && let (Some(high), Some(low)) = (hex(index + 1), hex(index + 2))
        {
            #[allow(clippy::cast_possible_truncation, reason = "two hex digits fit a byte")]
            decoded.push((high * 16 + low) as u8);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// Where a tenant connection points, per driver.
struct Target {
    driver: Driver,
    /// The tenant database's name.
    database: String,
    /// What the server must report for the connection: the database name, or for SQLite the
    /// file's canonical path.
    expected: String,
    /// For SQLite, the checked path of the tenant's file.
    #[cfg_attr(not(feature = "sqlite"), allow(dead_code))]
    path: Option<std::path::PathBuf>,
    /// The database that `database` is a schema of, for a tenant with one.
    schema_of: Option<String>,
}

impl Target {
    /// Whether the tenant's database exists: its file, or a central query on the server.
    async fn exists(&self) -> laravel::Result<bool> {
        if let Some(path) = &self.path {
            return Ok(path.exists());
        }
        crate::database::TenantDatabaseManager::exists(
            &crate::database::AnyDatabaseManager::from_config()?,
            &self.database,
        )
        .await
    }

    fn new(driver: Driver, database: &str, config: &TenancyConfig) -> laravel::Result<Self> {
        match driver {
            #[cfg(feature = "sqlite")]
            Driver::Sqlite => {
                use crate::database::sqlite;
                let directory = config
                    .sqlite_directory
                    .as_deref()
                    .ok_or_else(|| unsupported(config, "SQLite tenants need `sqlite_directory`"))?;
                let directory = sqlite::canonical_directory(directory)?;
                let path = sqlite::checked_file(&directory, &sqlite::file_name(database, ""))?;
                let expected = path
                    .to_str()
                    .ok_or_else(|| unsupported(config, "the tenant path isn't valid UTF-8"))?
                    .to_owned();
                Ok(Self {
                    driver,
                    database: database.to_owned(),
                    expected,
                    path: Some(path),
                    schema_of: None,
                })
            }
            _ => {
                if !crate::driver::enabled(driver) {
                    return Err(unsupported(
                        config,
                        "its driver isn't enabled in laravel-rust-tenancy",
                    ));
                }
                let schema_of = crate::placement::schema_home(config, database)?;
                Ok(Self {
                    driver,
                    database: database.to_owned(),
                    expected: match &schema_of {
                        Some(home) => format!("{home}.{database}"),
                        None => database.to_owned(),
                    },
                    path: None,
                    schema_of,
                })
            }
        }
    }
}

/// With per-tenant MySQL users, the tenant's own user, which it logs in as or not at all. With
/// per-tenant PostgreSQL roles, a request's connection logs in as the tenant's login role, or
/// not at all, and provisioning's (an [admin registration](admin_connection_name)) as the
/// template's role. Otherwise `None`, and it logs in as the template's user.
async fn credentials_for(
    driver: Driver,
    key: &TenantKey,
    config: &TenancyConfig,
    purpose: Purpose,
) -> laravel::Result<Option<crate::tenant_users::Credentials>> {
    if driver == Driver::MySql && crate::tenant_users::enabled(config) {
        crate::tenant_lock::require_table(config).await?;
        Ok(Some(crate::tenant_users::require(key).await?))
    } else if driver == Driver::Postgres
        && purpose == Purpose::Request
        && crate::postgres_roles::enabled(config)
    {
        crate::tenant_lock::require_table(config).await?;
        let credentials = crate::postgres_roles::require(key).await?;
        Ok(Some(routed(config, &credentials)))
    } else {
        Ok(None)
    }
}

/// `credentials` as a connection logs in with them: on the default server the role's name ends with
/// [`TenancyConfig::postgres_login_suffix`], which the proxy in front of it takes off again.
#[cfg_attr(not(feature = "postgres"), allow(dead_code))]
fn routed(
    config: &TenancyConfig,
    credentials: &crate::tenant_users::Credentials,
) -> crate::tenant_users::Credentials {
    let suffix = match crate::servers::current() {
        None => config.postgres_login_suffix.as_str(),
        Some(_) => "",
    };
    crate::tenant_users::Credentials {
        username: format!("{}{suffix}", credentials.username),
        password: credentials.password.clone(),
    }
}

/// What the connections of tenants whose rows share a database are named after.
const ROWS: &str = "tenant_rows_";

/// The suffix of an admin registration's connection name.
const ADMIN_SUFFIX: &str = "__admin";

/// The connection name `name`, a tenant's, is registered under for `purpose`. With per-tenant
/// PostgreSQL roles, provisioning (migrations, the marker, maintenance) runs on a connection of
/// its own that logs in as the template's role, the admin account, never shared with requests,
/// which log in as the tenant's role under `name`.
pub(crate) fn registered_name(name: &str, config: &TenancyConfig, purpose: Purpose) -> String {
    if purpose == Purpose::Provisioning && crate::postgres_roles::enabled(config) {
        admin_connection_name(name)
    } else {
        name.to_owned()
    }
}

/// The admin registration's name for the tenant connection `name`.
pub(crate) fn admin_connection_name(name: &str) -> String {
    format!("{name}{ADMIN_SUFFIX}")
}

/// What a new registration learnt from the tenant's marker.
#[derive(Default)]
struct Checked {
    identity: Option<String>,
    maintenance: Option<crate::maintenance::Maintenance>,
}

/// Before registering a new connection: check that it reaches `target` and, for a request,
/// that the database exists, is ready and carries an identity `stored` accepts. Returns the
/// marker's identity and maintenance, or nothing when the marker wasn't read.
async fn check_new(
    target: &Target,
    tenant: &ConnectionConfig,
    key: &TenantKey,
    config: &TenancyConfig,
    purpose: Purpose,
    stored: &StoredIdentity,
) -> laravel::Result<Checked> {
    let check_readiness = config.check_tenant_readiness && purpose == Purpose::Request;
    // A tracked identity is compared whatever the checks say, so the marker is read.
    let read_marker = check_readiness || stored.is_tracked();
    if !config.verify_tenant_database && !read_marker {
        return Ok(Checked::default());
    }
    if purpose == Purpose::Request && !Box::pin(target.exists()).await? {
        return Err(not_ready(key, config));
    }
    let connection = laravel::db::manager().connect(tenant.clone())?;
    // Boxed: the query's future is large, and `tenancy::run` holds this one.
    let marker = if config.verify_tenant_database {
        Box::pin(verify_database(&connection, &target.expected, read_marker)).await?
    } else {
        let marker = Box::pin(crate::provisioning::marker(&connection)).await;
        connection.close().await;
        Some(marker?)
    };
    let Some(marker) = marker else {
        return Ok(Checked::default());
    };
    // Not ready first: a tenant whose provisioning is running has stored nothing yet, or stored
    // the identity of the database being provisioned.
    if marker.readiness != crate::provisioning::Readiness::Ready {
        return Err(not_ready(key, config));
    }
    if !stored.accepts(marker.identity.as_deref()) {
        return Err(identity_mismatch(key, &target.database, stored));
    }
    Ok(Checked {
        identity: marker.identity,
        maintenance: marker.maintenance,
    })
}

/// The identity-mismatch error, for a tenant that stored `stored`.
fn identity_mismatch(key: &TenantKey, database: &str, stored: &StoredIdentity) -> laravel::Error {
    TenancyError::DatabaseIdentityMismatch {
        key: key.to_string(),
        database: database.to_owned(),
        recorded: matches!(stored, StoredIdentity::Stored(_)),
    }
    .into_error()
}

/// Log, once per process, that a tenant was registered without a stored database identity, so
/// orphan protection is off.
fn warn_untracked_once() {
    static WARNED: std::sync::Once = std::sync::Once::new();
    WARNED.call_once(|| {
        tracing::warn!(
            target: "laravel_rust_tenancy",
            "tenants return no database identity (`Tenant::database_identity`), so orphan \
             protection is off: a database left behind by an earlier tenant with the same key is \
             served to the next one. See the documentation's \"Database identity\" page."
        );
    });
}

/// The not-ready error, with the configured status.
fn not_ready(key: &TenantKey, config: &TenancyConfig) -> laravel::Error {
    laravel::Error::new(
        config.not_ready_status,
        TenancyError::TenantNotReady {
            key: key.to_string(),
        },
    )
}

/// Fail unless `connection` reaches `expected`, as the server reports it. With `read_marker`,
/// also read the tenant's provisioning marker and return it; otherwise return `None`. Closes
/// `connection`.
async fn verify_database(
    connection: &laravel::db::Connection,
    expected: &str,
    read_marker: bool,
) -> laravel::Result<Option<crate::provisioning::Marker>> {
    let sql = match connection.driver() {
        Driver::Postgres if crate::schemas::of(connection.configuration()).is_some() => {
            "SELECT current_database()::text || '.' || current_schema()::text"
        }
        Driver::Postgres => "SELECT current_database()::text",

        Driver::MySql | Driver::MariaDb => "SELECT DATABASE()",
        // The canonical path of the file SQLite opened for `main`.
        Driver::Sqlite => "SELECT file FROM pragma_database_list WHERE name = 'main'",
    };
    #[cfg(feature = "mysql")]
    if connection.driver() == Driver::MySql
        && let Err(error) = crate::driver::refuse_mariadb_server(connection).await
    {
        connection.close().await;
        return Err(error);
    }
    let actual = connection.query(sql).scalar::<String>().await;
    let marker = if read_marker
        && actual
            .as_ref()
            .is_ok_and(|actual| actual.as_deref() == Some(expected))
    {
        Some(crate::provisioning::marker(connection).await)
    } else {
        None
    };
    connection.close().await;

    let actual = actual?;
    if actual.as_deref() == Some(expected) {
        marker.transpose()
    } else {
        Err(TenancyError::DatabaseMismatch {
            expected: expected.to_owned(),
            actual,
        }
        .into_error())
    }
}

/// Whether the database `check` describes is still the one registered: the server reports the
/// same database, its marker says ready, and the marker's identity is the one registered. Any
/// error counts as no. When it is, returns the marker's maintenance, which revalidation
/// refreshes.
#[allow(
    clippy::option_option,
    reason = "outer: still the same; inner: the maintenance it records"
)]
async fn still_the_same(check: &Check) -> Option<Option<crate::maintenance::Maintenance>> {
    let Ok(connection) = laravel::db::manager().connect(check.config.clone()) else {
        return None;
    };
    let marker = if check.verify_name {
        verify_database(&connection, &check.expected, true).await
    } else {
        let marker = crate::provisioning::marker(&connection).await;
        connection.close().await;
        marker.map(Some)
    };
    match marker {
        Ok(Some(marker))
            if marker.readiness == crate::provisioning::Readiness::Ready
                && marker.identity == check.identity =>
        {
            Some(marker.maintenance)
        }
        _ => None,
    }
}

#[cfg(feature = "sqlite")]
impl Check {
    /// On SQLite, whether the tenant's path still passes the directory check and is the file
    /// registered (same device and inode). Always `true` on other drivers.
    fn same_file(&self) -> bool {
        let Some((path, registered)) = &self.file else {
            return true;
        };
        let (Some(directory), Some(file_name)) = (
            path.parent(),
            path.file_name().and_then(|name| name.to_str()),
        ) else {
            return false;
        };
        if crate::database::sqlite::checked_file(directory, file_name).is_err() {
            return false;
        }
        match registered {
            Some(registered) => {
                crate::database::sqlite::identity(path).as_ref() == Some(registered)
            }
            None => true,
        }
    }
}

impl TenantConnections {
    /// The execution-time check, run before every query in database-per-tenant mode: a query on
    /// a tenant connection this registry registered runs only inside that tenant's scope. A
    /// query built in one scope and run after it (a `for_tenant()` builder awaited later, or a
    /// task that kept the connection but lost the scope) is refused rather than reach a database
    /// with no tenant checked.
    ///
    /// It also runs the [backstop](crate::tenant_guard), which refuses statements that name
    /// another database (MySQL, SQLite) or manage the server (PostgreSQL). On PostgreSQL, and for
    /// a tenant on a registered server, it runs whatever `sql_backstop` says.
    pub(crate) fn check_query(
        &self,
        connection: &str,
        driver: Driver,
        sql: &str,
        others: &crate::tenant_guard::Others,
    ) -> laravel::Result<()> {
        let found = self
            .lock()
            .entries
            .get(connection)
            .map(|entry| (entry.database.clone(), entry.server.is_some(), entry.schema));
        let Some((database, on_server, schema)) = found else {
            return Ok(());
        };
        if !crate::tenancy::in_scope_of(connection) {
            return Err(TenancyError::TenantConnectionOutsideScope {
                connection: connection.to_owned(),
            }
            .into_error());
        }
        // On a registered server the backstop always runs.
        if !others.enabled && driver != Driver::Postgres && !on_server {
            return Ok(());
        }
        crate::tenant_guard::check(connection, driver, sql, &database, others)?;
        match schema
            .then(|| crate::schemas::leaves(sql, &database, &others.prefix))
            .flatten()
        {
            Some(reason) => Err(TenancyError::OutsideTenantDatabase {
                connection: connection.to_owned(),
                reason,
            }
            .into_error()),
            None => Ok(()),
        }
    }

    /// Mark the registration `generation` of `name` ready after provisioning finished, so
    /// requests in this process may use it, and record the marker's identity. A later
    /// registration of the same name (after a deprovision and a new provision started) is left
    /// alone: it isn't the one this provisioning run prepared.
    pub(crate) fn mark_ready(
        &self,
        name: &str,
        generation: u64,
        identity: Option<String>,
        maintenance: Option<crate::maintenance::Maintenance>,
    ) {
        if let Some(entry) = self.lock().entries.get_mut(name)
            && entry.generation == generation
        {
            entry.ready = true;
            entry.check.identity = identity;
            entry.check.maintenance = maintenance;
            entry.check.checked = std::time::Instant::now();
            entry.check.pending = 0;
        }
    }

    /// After provisioning failed: forget the registration `generation` of `name` if it never
    /// became ready and no other scope (a concurrent provisioning run) is using it, so the next
    /// request checks the database afresh.
    pub(crate) fn forget_unready(&self, name: &str, generation: u64) {
        let unready = self.lock().entries.get(name).is_some_and(|entry| {
            !entry.ready && entry.generation == generation && entry.active == 0
        });
        if unready {
            self.forget_generation(name, generation);
        }
    }

    /// [`forget`](Self::forget) `name` if it's still the registration `generation`.
    fn forget_generation(&self, name: &str, generation: u64) {
        let current = self
            .lock()
            .entries
            .get(name)
            .is_some_and(|entry| entry.generation == generation);
        if current {
            self.forget(name);
        }
    }

    /// A query is about to run on `connection`: count it until it reports success.
    pub(crate) fn started(&self, connection: &str) {
        if let Some(entry) = self.lock().entries.get_mut(connection) {
            entry.check.pending += 1;
        }
    }

    /// A query on `connection` succeeded. Transaction control is reported here without having
    /// been counted as started, so it isn't counted.
    pub(crate) fn succeeded(&self, connection: &str, sql: &str) {
        let first = sql
            .trim_start()
            .split(|c: char| !c.is_ascii_alphabetic())
            .next()
            .unwrap_or_default();
        let control = [
            "BEGIN",
            "START",
            "COMMIT",
            "ROLLBACK",
            "SAVEPOINT",
            "RELEASE",
        ]
        .iter()
        .any(|word| word.eq_ignore_ascii_case(first));
        if control {
            return;
        }
        if let Some(entry) = self.lock().entries.get_mut(connection) {
            entry.check.pending = entry.check.pending.saturating_sub(1);
        }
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

/// The connection no scope is using that was entered longest ago.
fn oldest_idle(state: &State) -> Option<String> {
    state
        .entries
        .iter()
        .filter(|(_, entry)| entry.active == 0)
        .min_by_key(|(_, entry)| entry.last_used)
        .map(|(name, _)| name.clone())
}

/// Remove the least recently used idle entries until at most `capacity` remain.
fn evict(state: &mut State, capacity: usize) -> Vec<String> {
    let mut evicted = Vec::new();
    while state.entries.len() > capacity {
        let Some(name) = oldest_idle(state) else {
            break;
        };
        state.entries.remove(&name);
        evicted.push(name);
    }
    evicted
}

/// The template's configuration pointed at the tenant's database: the database swapped in a
/// server URL or typed options, or for SQLite, the tenant's checked file. With `credentials`
/// (per-tenant MySQL users), the user and password are swapped too.
///
/// The template's password provider (Laravel Rust 0.4's short-lived passwords, such as Amazon RDS
/// IAM tokens) is kept when the tenant logs in as the template's user, and dropped with
/// `credentials`: the tenant's own user logs in with its own stored password, which a provider
/// would replace.
fn tenant_config(
    mut template: ConnectionConfig,
    target: &Target,
    config: &TenancyConfig,
    credentials: Option<&crate::tenant_users::Credentials>,
) -> laravel::Result<ConnectionConfig> {
    // A reader or writer endpoint has its own URL, which would still point at the template's
    // database. Refuse rather than send tenant queries there.
    if template.read.is_some() || template.write.is_some() {
        return Err(unsupported(
            config,
            "read and write endpoints aren't supported on the tenant template",
        ));
    }

    let database = target.schema_of.as_deref().unwrap_or(&target.database);
    template.source = match (target.driver, template.source) {
        #[cfg(feature = "sqlite")]
        (Driver::Sqlite, source) => {
            let pragmas = crate::database::sqlite::check_template_source(&source)
                .map_err(|reason| unsupported(config, reason))?;
            let path = target.path.as_deref().expect("an SQLite target has a path");
            // Every connection the pool opens checks it opened this file, and fails (so the pool
            // discards it) otherwise.
            template
                .init_sql
                .push(laravel::db::SqlSafeStr::into_sql_str(
                    laravel::db::AssertSqlSafe(crate::database::sqlite::verify_file_sql(
                        &target.expected,
                    )),
                ));
            crate::database::sqlite::tenant_source(path, pragmas)
        }
        (_, Source::Url(url)) if url.starts_with("sqlite:") => {
            return Err(unsupported(config, "its URL doesn't match its driver"));
        }
        (_, Source::Url(url)) => {
            let url =
                with_database(&url, database).map_err(|reason| unsupported(config, reason))?;
            Source::Url(match credentials {
                Some(credentials) => with_credentials(&url, credentials)
                    .map_err(|reason| unsupported(config, reason))?,
                None => url,
            })
        }
        #[cfg(feature = "postgres")]
        (_, Source::Postgres(options)) => Source::Postgres(match credentials {
            Some(credentials) => options
                .database(database)
                .username(&credentials.username)
                .password(&credentials.password),
            None => options.database(database),
        }),
        #[cfg(feature = "mysql")]
        (_, Source::MySql(options)) => Source::MySql(match credentials {
            Some(credentials) => options
                .database(database)
                .username(&credentials.username)
                .password(&credentials.password),
            None => options.database(database),
        }),
        _ => {
            return Err(unsupported(
                config,
                "only URL and typed PostgreSQL or MySQL sources are supported",
            ));
        }
    };
    if credentials.is_some() {
        template.password_provider = None;
    }
    if target.schema_of.is_some() {
        crate::schemas::enter(&mut template, &target.database, config);
    }

    Ok(template)
}

/// A connection to the pending database `database`, outside every tenant scope and registry:
/// the template's configuration pointed at it, as provisioning's would be, logging in as the
/// template's user. For building and claiming pending databases. Close it when done.
pub(crate) fn pending_connection(database: &str) -> laravel::Result<laravel::db::Connection> {
    let config = with_config(Clone::clone)?;
    let manager = laravel::db::manager();
    let template = crate::servers::template_config(&config)?;
    let driver = crate::driver::tenant_driver(&config)?;
    crate::database::check_database_name(database, driver)?;
    let target = Target::new(driver, database, &config)?;
    let pending = tenant_config(template, &target, &config, None)?;
    Ok(manager.connect(pending)?.outside_transaction())
}

/// How to log in to `database` as `credentials`' user on its own, outside every pool: the
/// template connection's source with the database, user and password swapped, as a tenant
/// connection would get them, and nothing else of the template's (no `init_sql`). Open it with
/// [`session::dedicated`](crate::session::dedicated). For checking a MySQL account's password
/// before it's stored.
#[cfg(feature = "mysql")]
pub(crate) fn mysql_login_config(
    database: &str,
    credentials: &crate::tenant_users::Credentials,
) -> laravel::Result<ConnectionConfig> {
    let config = with_config(Clone::clone)?;
    let template = crate::servers::template_config(&config)?;
    match template.source {
        Source::Url(url) if url.starts_with("mysql:") => {
            let url = with_database(&url, database)
                .and_then(|url| with_credentials(&url, credentials))
                .map_err(|reason| unsupported(&config, reason))?;
            Ok(ConnectionConfig::new(url))
        }
        Source::MySql(options) => Ok(ConnectionConfig::mysql(
            options
                .database(database)
                .username(&credentials.username)
                .password(&credentials.password),
        )),
        _ => Err(unsupported(&config, "it isn't a MySQL connection")),
    }
}

/// How to log in to `database` on its own, outside every pool: the template connection's
/// source with the database swapped, and with `credentials` the role and password too, and
/// nothing else of the template's (no `init_sql`). Open it with
/// [`session::dedicated`](crate::session::dedicated). For the admin account's statements inside
/// a tenant database, and for checking a tenant role's password.
///
/// Without `credentials` it logs in as the template's role, so it keeps the template's password
/// provider, if any; with them, the tenant role's own password is used.
#[cfg(feature = "postgres")]
pub(crate) fn postgres_login_config(
    database: &str,
    credentials: Option<&crate::tenant_users::Credentials>,
) -> laravel::Result<ConnectionConfig> {
    let config = with_config(Clone::clone)?;
    let template = crate::servers::template_config(&config)?;
    let credentials = credentials.map(|credentials| routed(&config, credentials));
    // A tenant's schema is reached through the database it's in.
    let home = crate::placement::schema_home(&config, database)?;
    let mut login = postgres_login(
        template,
        home.as_deref().unwrap_or(database),
        credentials.as_ref(),
    )
    .map_err(|reason| unsupported(&config, reason))?;
    if home.is_some() {
        crate::schemas::enter(&mut login, database, &config);
    }
    Ok(login)
}

/// [`postgres_login_config`] from the template's configuration.
#[cfg(feature = "postgres")]
fn postgres_login(
    template: ConnectionConfig,
    database: &str,
    credentials: Option<&crate::tenant_users::Credentials>,
) -> Result<ConnectionConfig, &'static str> {
    let mut login = match template.source {
        Source::Url(url) if is_postgres_url(&url) => {
            let url = with_database(&url, database)?;
            ConnectionConfig::new(match credentials {
                Some(credentials) => with_credentials(&url, credentials)?,
                None => url,
            })
        }
        Source::Postgres(options) => {
            let options = options.database(database);
            ConnectionConfig::postgres(match credentials {
                Some(credentials) => options
                    .username(&credentials.username)
                    .password(&credentials.password),
                None => options,
            })
        }
        _ => return Err("it isn't a PostgreSQL connection"),
    };
    if credentials.is_none() {
        login.password_provider = template.password_provider;
    }
    Ok(login)
}

/// `url` with its user and password replaced by `credentials`'. The user name is letters, digits
/// and `_`; the password is the server's, generated with punctuation, so it's percent-encoded.
///
/// `user` and `password` query parameters are removed: Laravel Rust reads them after the URL's
/// user info, so a template URL holding `?user=` would log every tenant in as that user.
fn with_credentials(
    url: &str,
    credentials: &crate::tenant_users::Credentials,
) -> Result<String, &'static str> {
    let mut url = url::Url::parse(url).map_err(|_| "its URL can't be parsed")?;
    let kept: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(key, _)| key != "user" && key != "password")
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    if kept.is_empty() {
        url.set_query(None);
    } else {
        url.query_pairs_mut().clear().extend_pairs(kept);
    }
    url.set_username(&credentials.username)
        .map_err(|()| "its URL can't carry a user")?;
    // Every byte but letters and digits percent-encoded: `set_password` leaves `%` as it is,
    // and the driver decodes the URL, so a generated password holding `%4f` would change.
    url.set_password(Some(&percent_encoded(&credentials.password)))
        .map_err(|()| "its URL can't carry a password")?;
    Ok(url.into())
}

/// `text` with every byte but ASCII letters and digits percent-encoded.
pub(crate) fn percent_encoded(text: &str) -> String {
    use std::fmt::Write as _;
    text.bytes().fold(String::new(), |mut encoded, byte| {
        if byte.is_ascii_alphanumeric() {
            encoded.push(char::from(byte));
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
        encoded
    })
}

/// `url` with its path replaced by `/database`.
///
/// Refuses a URL with a `dbname` query parameter: Laravel Rust applies it after the path, so
/// every tenant would connect to the template's database.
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

    /// A provider that's never asked: these tests only check which configurations keep it.
    #[cfg(feature = "postgres")]
    fn provider() -> laravel::config::database::PasswordProvider {
        laravel::config::database::PasswordProvider::new(|_request| async {
            Ok(String::from("token"))
        })
    }

    #[cfg(feature = "postgres")]
    fn tenant_credentials() -> crate::tenant_users::Credentials {
        crate::tenant_users::Credentials {
            username: "tenancy_u_acme".to_owned(),
            password: "secret".to_owned(),
        }
    }

    /// A tenant connection keeps the template's short-lived-password provider when it logs in as
    /// the template's user, and drops it when it logs in as its own: the provider would replace
    /// the tenant user's stored password.
    #[cfg(feature = "postgres")]
    #[test]
    fn a_tenant_connection_keeps_the_password_provider_only_as_the_templates_user() {
        let config = TenancyConfig::default();
        let target = Target::new(Driver::Postgres, "tenancy_acme", &config).unwrap();
        let mut template = ConnectionConfig::new("postgres://app@db.internal/app");
        template.password_provider = Some(provider());

        let shared = tenant_config(template.clone(), &target, &config, None).unwrap();
        assert!(shared.password_provider.is_some());

        let own = tenant_config(template, &target, &config, Some(&tenant_credentials())).unwrap();
        assert!(own.password_provider.is_none());
        assert!(matches!(&own.source, Source::Url(url) if url.contains("tenancy_u_acme:secret@")));
    }

    /// The admin account's dedicated login inside a tenant database logs in as the template's
    /// role, so it keeps the provider; a tenant role's login doesn't.
    #[cfg(feature = "postgres")]
    #[test]
    fn a_dedicated_postgres_login_keeps_the_password_provider_only_as_the_templates_role() {
        let mut template = ConnectionConfig::new("postgres://app@db.internal/app");
        template.password_provider = Some(provider());
        assert!(
            postgres_login(template.clone(), "tenancy_acme", None)
                .unwrap()
                .password_provider
                .is_some()
        );
        assert!(
            postgres_login(template, "tenancy_acme", Some(&tenant_credentials()))
                .unwrap()
                .password_provider
                .is_none()
        );
    }

    /// URL parts decode as Laravel Rust decodes them (`percent_decode_str`, lossy UTF-8).
    #[cfg(any(feature = "postgres", feature = "mysql"))]
    #[test]
    fn url_parts_decode_as_the_framework_decodes_them() {
        assert_eq!(url_decode("a%20b"), "a b");
        assert_eq!(url_decode("a+b"), "a+b");
        assert_eq!(url_decode("a&b=c"), "a&b=c");
        assert_eq!(url_decode("100%"), "100%");
        assert_eq!(url_decode("%zz%4"), "%zz%4");
        assert_eq!(url_decode("%C3%A9"), "\u{e9}");
        assert_eq!(url_decode("%FF"), "\u{fffd}");
    }

    /// The package reads a PostgreSQL URL's host, TLS mode and user as Laravel Rust does.
    #[cfg(feature = "postgres")]
    #[test]
    fn postgres_urls_read_as_the_framework_reads_them() {
        use laravel::config::database::SslMode;
        let read = |url: &str| postgres_options(&Source::Url(url.to_owned())).unwrap();
        let options =
            read("postgresql://us%26er:p%40ss@db.example.com:6543/app%20db?sslmode=verify-full");
        assert_eq!(options.host, "db.example.com");
        assert_eq!(options.port, 6543);
        assert_eq!(options.username, "us&er");
        assert_eq!(options.password.as_deref(), Some("p@ss"));
        assert_eq!(options.database.as_deref(), Some("app db"));
        assert_eq!(options.ssl_mode, SslMode::VerifyFull);
        let options = read("postgres://u@127.0.0.1/app?host=/tmp&sslmode=require&ssl-mode=disable");
        assert_eq!(
            options.socket.as_deref(),
            Some(std::path::Path::new("/tmp"))
        );
        assert_eq!(options.ssl_mode, SslMode::Disable);
        let options = read("postgres://u@127.0.0.1/app?host=db.example.com&user=other");
        assert_eq!(options.host, "db.example.com");
        assert_eq!(options.username, "other");
        assert!(postgres_options(&Source::Url("postgres://u@h/app?sslmode=nope".into())).is_none());
        assert!(postgres_options(&Source::Url("postgres://u@h/app?port=x".into())).is_none());
    }

    #[test]
    fn generated_passwords_survive_the_url() {
        assert_eq!(percent_encoded("aZ9"), "aZ9");
        assert_eq!(percent_encoded("%4f@:/ x"), "%254f%40%3A%2F%20x");
        let url = with_credentials(
            "mysql://template@127.0.0.1:3306/tenant_a",
            &crate::tenant_users::Credentials {
                username: "tnt_abc".into(),
                password: "p%4f@d/s".into(),
            },
        )
        .unwrap();
        assert_eq!(
            url,
            "mysql://tnt_abc:p%254f%40d%2Fs@127.0.0.1:3306/tenant_a"
        );
    }

    /// A template URL's `user` and `password` parameters would win over the tenant's own user
    /// info, so they're dropped, and the other parameters kept.
    #[cfg(feature = "postgres")]
    #[test]
    fn credentials_in_query_parameters_never_replace_the_tenants() {
        let url = with_credentials(
            "postgres://admin:admin-pw@127.0.0.1/t?user=admin&sslmode=verify-full&password=x",
            &crate::tenant_users::Credentials {
                username: "tnt_abc".into(),
                password: "secret".into(),
            },
        )
        .unwrap();
        assert_eq!(
            url,
            "postgres://tnt_abc:secret@127.0.0.1/t?sslmode=verify-full"
        );
        let options = postgres_options(&Source::Url(url)).unwrap();
        assert_eq!(options.username, "tnt_abc");
        assert_eq!(options.password.as_deref(), Some("secret"));
        let only = with_credentials(
            "postgres://a@127.0.0.1/t?user=admin",
            &crate::tenant_users::Credentials {
                username: "tnt_abc".into(),
                password: "secret".into(),
            },
        )
        .unwrap();
        assert_eq!(only, "postgres://tnt_abc:secret@127.0.0.1/t");
    }

    fn state(entries: &[(&str, usize, u64)]) -> State {
        State {
            opening: 0,
            entries: entries
                .iter()
                .map(|&(name, active, last_used)| {
                    (
                        name.to_owned(),
                        Entry {
                            key: TenantKey::parse(name).unwrap(),
                            database: name.to_owned(),
                            schema: false,
                            server: None,
                            active,
                            generation: last_used,
                            last_used,
                            ready: true,
                            check: check(),
                        },
                    )
                })
                .collect(),
            clock: 0,
        }
    }

    fn check() -> Check {
        Check {
            config: ConnectionConfig::new("sqlite::memory:"),
            expected: String::new(),
            identity: None,
            revalidate: true,
            verify_name: true,
            checked: std::time::Instant::now(),
            pending: 0,
            maintenance: None,
            #[cfg(feature = "sqlite")]
            file: None,
        }
    }

    /// REVIEW-4 suspicion 2: a provisioning run that finishes after a deprovision and a second
    /// provision of the same tenant have started marked the *second* run's registration ready,
    /// by connection name. Now it marks only the registration it used.
    #[test]
    fn mark_ready_acts_on_its_own_registration_only() {
        let connections = Arc::new(TenantConnections::default());
        let mut first = state(&[("acme", 0, 1)]).entries.remove("acme").unwrap();
        first.ready = false;
        connections.lock().entries.insert("acme".into(), first);
        // Deprovisioned, then a second provisioning run registered the name again.
        connections.lock().entries.remove("acme");
        let mut second = state(&[("acme", 1, 2)]).entries.remove("acme").unwrap();
        second.ready = false;
        connections.lock().entries.insert("acme".into(), second);

        // The first run finishes.
        connections.mark_ready("acme", 1, Some("first".into()), None);
        let entry = &connections.lock().entries["acme"];
        assert!(
            !entry.ready,
            "the first run marked the second run's entry ready"
        );
        assert_eq!(entry.check.identity, None);
    }

    /// REVIEW-4 suspicion 3: a failed provisioning run forgot the connection while a concurrent
    /// run for the same tenant was still using it. Now it leaves an entry in use alone, and a
    /// later registration of the name too.
    #[test]
    fn a_failed_run_does_not_forget_an_entry_in_use_or_a_later_one() {
        let connections = Arc::new(TenantConnections::default());
        let mut shared = state(&[("acme", 1, 1)]).entries.remove("acme").unwrap();
        shared.ready = false;
        connections.lock().entries.insert("acme".into(), shared);
        connections.forget_unready("acme", 1);
        assert!(connections.lock().entries.contains_key("acme"));
        connections.forget_unready("acme", 7);
        assert!(connections.lock().entries.contains_key("acme"));
    }

    #[test]
    fn a_failed_query_makes_the_entry_due_a_check() {
        let connections = Arc::new(TenantConnections::default());
        connections.lock().entries.insert(
            "acme".into(),
            state(&[("acme", 0, 1)]).entries.remove("acme").unwrap(),
        );
        connections.started("acme");
        connections.succeeded("acme", "COMMIT");
        assert_eq!(connections.lock().entries["acme"].check.pending, 1);
        connections.succeeded("acme", "SELECT 1");
        assert_eq!(connections.lock().entries["acme"].check.pending, 0);
        connections.started("acme");
        assert_eq!(
            connections.lock().entries["acme"].check.pending,
            1,
            "failed: never succeeded"
        );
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
    fn sqlite_file_names_are_decoded_as_the_framework_decodes_them() {
        assert_eq!(percent_decode("a%5Fb").as_deref(), Some("a_b"));
        assert_eq!(percent_decode("plain").as_deref(), Some("plain"));
        assert_eq!(percent_decode("bad%5"), None);
        assert_eq!(percent_decode("bad%zz"), None);
    }

    #[test]
    fn with_database_rejects_urls_without_a_path() {
        assert!(with_database("not a url", "x").is_err());
        assert!(with_database("mailto:root@localhost", "x").is_err());
    }
}
