//! Pending tenant databases: made and migrated ahead of time, so a new tenant gets one by a
//! rename instead of waiting for its migrations. In database-per-tenant mode.
//!
//! **On MySQL**, which can't rename a database, the tenant's database is made empty and every
//! table moves to it in one `RENAME TABLE`. MySQL moves tables, with their indexes and foreign
//! keys, and nothing else: tenant migrations that make a view, a trigger, a routine or an event
//! are refused with [`TenancyError::PendingDatabases`] when the pool is filled.
//!
//! # Setting it up
//!
//! 1. Register the central table, [`migrations`], beside
//!    [`tenant_users::migrations`](crate::tenant_users::migrations) (whose
//!    `tenant_database_user_locks` table holds the pool's locks on a PostgreSQL or MySQL central
//!    database), and run `migrate`.
//! 2. Set [`pending_pool_size`](crate::TenancyConfig::pending_pool_size) above `0`.
//! 3. Schedule the top-up, one line: [`schedule_top_up`].
//! 4. Provision new tenants with
//!    [`Tenants::provision_from_pending`](crate::Tenants::provision_from_pending).
//!
//! # How it works
//!
//! **Names.** A pending database is named
//! [`pending_database_prefix`](crate::TenancyConfig::pending_database_prefix) followed by 24
//! random lowercase letters and digits. Neither that prefix nor
//! [`database_prefix`](crate::TenancyConfig::database_prefix) may start with the other,
//! compared without case, so no tenant key names a pending database: every request, command,
//! orphan check and account derives its database as `{database_prefix}{key}`, so none ever
//! reaches one. Only the pool's own manager may create, drop or rename under the pending
//! prefix, as a second allowed prefix.
//!
//! **Making one** (`tenants:pending-create`), under the pool's lock (a row of the central lock
//! table, `pending:pool`, or on a SQLite central database a lock file in the SQLite directory),
//! so two processes can't overshoot the pool:
//! 1. A central row, state `creating`, with the database's identity and the tenant migrations
//!    it's built with, before the database exists.
//! 2. The database; with [per-tenant roles](crate::postgres_roles), `PUBLIC`'s `CONNECT` and
//!    `TEMPORARY` on it revoked at once.
//! 3. Under its migration lock, a marker that says `pending` with that identity, then the
//!    tenant migrations, outside any tenant scope: **a migration that needs a tenant fails,
//!    and the pool is refused** with an error naming it. While they run, a query on any other
//!    connection is refused, so a migration that ignores its transaction can't reach the
//!    central database.
//! 4. With per-tenant roles, the checks a grant run makes first: `EXECUTE` default-deny for
//!    `PUBLIC`, and a refusal for an unpinned `SECURITY DEFINER` routine or an object another
//!    role owns.
//! 5. The row's state becomes `available`. A failure at any step drops the database and the row.
//!
//! No seeders run, as [`Tenants::provision`](crate::Tenants::provision) runs none.
//!
//! **Claiming one** ([`Tenants::provision_from_pending`](crate::Tenants::provision_from_pending)),
//! for a tenant with no database identity stored, under the tenant's lock (`roles:{key}` in the
//! central lock table; on a SQLite central database, one lock file for every claim):
//! 1. If the tenant's database already exists, [`TenancyError::DatabaseExists`]: it's never
//!    adopted, and nothing falls back.
//! 2. The oldest `available` row, taken with one conditional update to `claiming`, so two claims
//!    never take the same one.
//! 3. If the migrations it was built with aren't the start of the registered list today (one
//!    was removed, renamed or reordered), it's dropped as stale, and the next is tried.
//! 4. A new identity, stored on the tenant's row before the database is the tenant's.
//! 5. Under its migration lock, its marker must still say `pending` with exactly the identity
//!    its row recorded, compared by bytes; it then becomes `provisioning` with the tenant's
//!    identity. Otherwise it's **spoiled**: dropped, with a warning and a
//!    [`PendingDatabaseDiscarded`] event, and the next is tried.
//! 6. Renamed to `{database_prefix}{key}`: `ALTER DATABASE … RENAME` on PostgreSQL, a hard link
//!    and unlink on SQLite, a new database and one `RENAME TABLE` of every table on MySQL. A target that appeared meanwhile fails the claim with
//!    [`TenancyError::DatabaseExists`]; the stored identity is put back and the pending database
//!    dropped.
//! 7. With per-tenant roles, the tenant's roles, created inside the tenant's lock, ending by
//!    logging in with the stored credential.
//! 8. Then provisioning continues as [`Tenants::resume_provisioning`](crate::Tenants::resume_provisioning)
//!    would: migrations added since, the grant run (with its checks again), and `ready`.
//!
//! An empty pool, or one whose every candidate was stale or spoiled, falls back to ordinary
//! provisioning, and the report says `from_pool: false`.
//!
//! A `pending` marker is never ready, on any path: requests refuse it, and provisioning,
//! `tenants:migrate` and `tenants:mark-ready` won't continue one.

use std::time::Duration;

use laravel::db::AssertSqlSafe;
use laravel::db::{Connection, Driver};

use crate::config::with_config;
use crate::database::{AnyDatabaseManager, TenantDatabaseManager as _};
use crate::drop_lock::{DropLock, Shown};
use crate::migrations::TenantMigrations;
use crate::provisioning::{Existing, IfReady, ProvisionReport, Readiness, Steps};
use crate::{Mode, StoredIdentity, TenancyConfig, TenancyError, TenantEntry, TenantKey, Tenants};

/// The central table.
pub(crate) const TABLE: &str = "tenant_pending_databases";

/// Random lowercase letters and digits after the pending prefix.
const NAME_SUFFIX: usize = 24;

/// The command [`schedule_top_up`] schedules.
pub const TOP_UP_COMMAND: &str = "tenants:pending-create --fill";

/// The central `tenant_pending_databases` table. Register it with
/// `Application::configure().with_migrations(..)`, beside
/// [`tenant_users::migrations`](crate::tenant_users::migrations), whose lock table the pool uses
/// on a PostgreSQL or MySQL central database.
#[must_use]
pub fn migrations() -> laravel::db::Migrations {
    pool_migrations()
}

laravel::db::migrations!(fn pool_migrations = "src/pending/migrations");

/// Schedule the pool's top-up, `tenants:pending-create --fill`, every five minutes: one line in
/// the application's schedule. The package schedules nothing itself.
///
/// ```no_run
/// use laravel::Application;
///
/// Application::configure().with_schedule(|schedule, _| {
///     laravel_rust_tenancy::pending::schedule_top_up(schedule);
/// });
/// ```
pub fn schedule_top_up(schedule: &mut laravel::schedule::Schedule) -> &mut laravel::schedule::Task {
    schedule
        .command(TOP_UP_COMMAND)
        .name("tenants:pending-create --fill")
        .every_five_minutes()
}

/// Dispatched, on the central connection, when a pending database is discarded instead of handed
/// to a tenant: its marker didn't say `pending` with the identity its row recorded (spoiled), it
/// was built with migrations the application no longer registers in that order (stale), or it
/// couldn't be renamed. A warning is logged too.
///
/// It's dropped. When that fails it's left with its row, for `tenants:pending-clear --stale`, and
/// `reason` says so.
#[derive(Debug, Clone, laravel::event::Event)]
#[non_exhaustive]
pub struct PendingDatabaseDiscarded {
    /// The pending database.
    pub database: String,
    /// Why it was dropped.
    pub reason: String,
}

fn refusal(reason: impl Into<String>) -> laravel::Error {
    TenancyError::PendingDatabases {
        reason: reason.into(),
    }
    .into_error()
}

/// Fail unless pending databases can work as configured: database-per-tenant mode, and a pending prefix that no tenant key can reach. Checked at boot when
/// [`pending_pool_size`](TenancyConfig::pending_pool_size) is above `0`, and before every
/// pending operation.
pub(crate) fn check_settings(config: &TenancyConfig) -> laravel::Result<()> {
    if config.mode != Mode::Database {
        return Err(refusal(
            "they need database-per-tenant mode (`Mode::Database`)",
        ));
    }
    let driver = crate::driver::tenant_driver(config)?;
    let pending = &config.pending_database_prefix;
    let prefix = &config.database_prefix;
    if pending.is_empty() {
        return Err(refusal("`pending_database_prefix` must not be empty"));
    }
    crate::config::check_database_prefix(pending)
        .map_err(|_| refusal("`pending_database_prefix` must be ASCII letters, digits and `_`"))?;
    let (folded_pending, folded_prefix) =
        (pending.to_ascii_lowercase(), prefix.to_ascii_lowercase());
    if folded_pending.starts_with(&folded_prefix) || folded_prefix.starts_with(&folded_pending) {
        return Err(refusal(format!(
            "`pending_database_prefix` (`{pending}`) and `database_prefix` (`{prefix}`) must not \
             start with each other, compared without case, or a tenant key could name a \
             pending database"
        )));
    }
    let limit = crate::driver::max_database_name_len(driver);
    if pending.len() + NAME_SUFFIX > limit {
        return Err(refusal(format!(
            "`pending_database_prefix` is too long: with {NAME_SUFFIX} random characters a \
             pending name must fit {driver}'s {limit}"
        )));
    }
    let central = crate::connections::database_of(&crate::driver::central_connection_name(config));
    let template = crate::connections::database_of(&config.template_connection);
    for (what, database) in [("central", central), ("template", template)] {
        if let Some(database) = database
            && database.to_ascii_lowercase().starts_with(&folded_pending)
        {
            return Err(refusal(format!(
                "the {what} connection's database `{database}` starts with \
                 `pending_database_prefix` (`{pending}`); choose another prefix"
            )));
        }
    }
    Ok(())
}

/// [`check_settings`], and that the pool is on.
fn require_on(config: &TenancyConfig) -> laravel::Result<()> {
    check_settings(config)?;
    if config.pending_pool_size == 0 {
        return Err(refusal(
            "they're off: set `pending_pool_size` above 0 to use them",
        ));
    }
    Ok(())
}

// Queries on the central connection -------------------------------------------------------------

fn central() -> laravel::Result<Connection> {
    let name = with_config(crate::driver::central_connection_name)?;
    Ok(laravel::db::connection(&name)?.outside_transaction())
}

/// `sql`, written with `?` placeholders, in `driver`'s: `$1`, `$2`, … on PostgreSQL. The text is
/// the package's own.
fn sql(driver: Driver, sql: &str) -> AssertSqlSafe<String> {
    if driver != Driver::Postgres {
        return AssertSqlSafe(sql.to_owned());
    }
    let mut out = String::with_capacity(sql.len() + 8);
    let mut n = 0;
    for c in sql.chars() {
        if c == '?' {
            n += 1;
            out.push('$');
            out.push_str(&n.to_string());
        } else {
            out.push(c);
        }
    }
    AssertSqlSafe(out)
}

/// A pending row, as stored.
#[derive(Debug, Clone)]
pub(crate) struct Row {
    pub(crate) name: String,
    pub(crate) identity: String,
    pub(crate) state: String,
    pub(crate) claimed_by: Option<String>,
    pub(crate) migrations: String,
    pub(crate) created_at: String,
}

/// Every row, oldest first.
pub(crate) async fn rows() -> laravel::Result<Vec<Row>> {
    let central = central()?;
    let found = central
        .query(sql(
            central.driver(),
            "SELECT name, identity, state, claimed_by, migrations, \
             CAST(created_at AS CHAR(32)) AS created FROM tenant_pending_databases \
             ORDER BY created_at, name",
        ))
        .select()
        .await
        .map_err(missing_table)?;
    found
        .iter()
        .map(|row| {
            Ok(Row {
                name: row.try_get("name")?,
                identity: row.try_get("identity")?,
                state: row.try_get("state")?,
                claimed_by: row.try_get("claimed_by")?,
                migrations: row.try_get("migrations")?,
                created_at: row.try_get("created")?,
            })
        })
        .collect()
}

/// A missing central table, named, with what to do.
fn missing_table(error: laravel::Error) -> laravel::Error {
    let text = error.to_string();
    if text.contains(TABLE) || text.contains("no such table") || text.contains("doesn't exist") {
        refusal(format!(
            "the central table `{TABLE}` can't be used ({text}): register \
             `pending::migrations()` and run `migrate`"
        ))
    } else {
        error
    }
}

async fn delete_row(name: &str) -> laravel::Result<()> {
    let central = central()?;
    central
        .query(sql(
            central.driver(),
            "DELETE FROM tenant_pending_databases WHERE name = ?",
        ))
        .bind(name)
        .statement()
        .await?;
    Ok(())
}

async fn set_state(name: &str, state: &str) -> laravel::Result<()> {
    let central = central()?;
    central
        .query(sql(
            central.driver(),
            "UPDATE tenant_pending_databases SET state = ? WHERE name = ?",
        ))
        .bind(state)
        .bind(name)
        .statement()
        .await?;
    Ok(())
}

// Locks -------------------------------------------------------------------------------------------

/// A held pool or claim lock.
enum PoolLock {
    /// A row of the central lock table.
    Central(crate::tenant_lock::CentralLock),
    /// A writer lock on a file in the SQLite directory, for a SQLite central database.
    #[cfg(feature = "sqlite")]
    File(crate::session::SqliteFileLock),
}

impl PoolLock {
    async fn release(self) {
        match self {
            Self::Central(lock) => lock.release().await,
            #[cfg(feature = "sqlite")]
            Self::File(lock) => {
                let _ = lock.release().await;
            }
        }
    }
}

/// The lock a deprovision of a tenant holds while the pending pool is in use: a claim of the
/// same key holds it from before it stores the identity until the database has its name, so a
/// deprovision runs wholly before or wholly after a claim.
pub(crate) struct ClaimGuard(PoolLock);

impl ClaimGuard {
    /// Take `key`'s claim lock, when the pending pool is in use (`None` when it isn't: there's
    /// no claim to wait for).
    pub(crate) async fn take(
        config: &TenancyConfig,
        key: &TenantKey,
    ) -> laravel::Result<Option<Self>> {
        if config.pending_pool_size == 0 || check_settings(config).is_err() {
            return Ok(None);
        }
        Ok(Some(Self(
            lock(config, crate::tenant_lock::claim(key), "claims").await?,
        )))
    }

    pub(crate) async fn release(self) {
        self.0.release().await;
    }
}

/// Take the lock `name` (`pending:pool`, or `claim:{key}` for a claim), waiting at most
/// [`migration_lock_timeout`](TenancyConfig::migration_lock_timeout). On a SQLite central
/// database, `file` names the lock file instead (`pool` or `claims`).
async fn lock(config: &TenancyConfig, name: String, file: &str) -> laravel::Result<PoolLock> {
    if central()?.driver() == Driver::Sqlite {
        return file_lock(config, file).await;
    }
    crate::tenant_lock::acquire(name.clone())
        .await
        .map(PoolLock::Central)
        .map_err(|error| {
            error.into_error(|blocking, waited| {
                refusal(format!(
                    "another process holds the lock `{name}` (held by {blocking}); it wasn't free \
                     within {waited:?}, so nothing was changed"
                ))
            })
        })
}

#[cfg(feature = "sqlite")]
async fn file_lock(config: &TenancyConfig, file: &str) -> laravel::Result<PoolLock> {
    use crate::database::sqlite;

    let directory = config.sqlite_directory.as_deref().ok_or_else(|| {
        refusal("with a SQLite central database the pool's locks live in `sqlite_directory`, which isn't set")
    })?;
    let directory = sqlite::canonical_directory(directory)?;
    let name = format!(
        "{}{file}{}",
        config.pending_database_prefix,
        sqlite::LOCK_SUFFIX
    );
    let path = sqlite::checked_file(&directory, &name)?;
    let timeout = crate::tenant_lock::timeout();
    let deadline = std::time::Instant::now() + timeout;
    let lock = crate::session::SqliteFileLock::acquire(
        &path,
        &[
            "CREATE TABLE IF NOT EXISTS pending_lock (id INTEGER PRIMARY KEY CHECK (id = 1), acquired_at TEXT NOT NULL)",
            "INSERT OR REPLACE INTO pending_lock (id, acquired_at) VALUES (1, CURRENT_TIMESTAMP)",
        ],
        deadline,
    )
    .await?;
    lock.map(PoolLock::File).ok_or_else(|| {
        refusal(format!(
            "another process holds the lock file {} (SQLite doesn't say which); it wasn't free \
             within {timeout:?}, so nothing was changed",
            path.display()
        ))
    })
}

#[cfg(not(feature = "sqlite"))]
#[allow(clippy::unused_async, reason = "without SQLite there's no lock file")]
async fn file_lock(_config: &TenancyConfig, _file: &str) -> laravel::Result<PoolLock> {
    Err(refusal(
        "a SQLite central database needs the `sqlite` feature",
    ))
}

// While a pending database is built -------------------------------------------------------------

tokio::task_local! {
    /// The name of the connection a pending database is being built on.
    static BUILDING: String;
}

/// Refuse a query on any connection but the one a pending database is being built on, while
/// one is: a tenant migration that ignored its transaction and used the default connection
/// would otherwise reach the central database, since no tenant scope is set. Called for every
/// query in database-per-tenant mode.
pub(crate) fn check_query(connection: &str) -> laravel::Result<()> {
    BUILDING
        .try_with(|building| {
            if connection == building {
                Ok(())
            } else {
                Err(refusal(format!(
                    "a tenant migration ran a query on the connection `{connection}` while a \
                     pending database was built; tenant migrations must use the transaction \
                     they're given. No pending database is made until then"
                )))
            }
        })
        .unwrap_or(Ok(()))
}

/// The registered tenant migrations' names, in order.
async fn registered() -> Vec<String> {
    laravel::resolve::<TenantMigrations>().await.map_or_else(
        |_| Vec::new(),
        |migrations| migrations.names().into_iter().map(str::to_owned).collect(),
    )
}

/// Whether the migrations a pending database was built with (`built`, one per line) are the
/// start of `registered`, in order: it then needs only the ones after them.
pub(crate) fn built_with_prefix(built: &str, registered: &[String]) -> bool {
    let built: Vec<&str> = built.lines().filter(|line| !line.is_empty()).collect();
    built.len() <= registered.len()
        && built
            .iter()
            .zip(registered)
            .all(|(built, registered)| *built == registered)
}

/// Whether `error` says a tenant was needed: a tenant migration called a tenant-scoped helper.
fn needs_tenant(error: &laravel::Error) -> bool {
    matches!(
        error.downcast_ref::<TenancyError>(),
        Some(TenancyError::NoTenant)
    ) || error.to_string().contains("no tenant is set")
}

// Making pending databases ----------------------------------------------------------------------

/// `tenants:pending-create`: make `count` pending databases, or with `None` as many as the pool
/// lacks. Returns their names.
pub(crate) async fn create(count: Option<usize>) -> laravel::Result<Vec<String>> {
    let config = with_config(Clone::clone)?;
    require_on(&config)?;
    let manager = AnyDatabaseManager::for_pending()?;
    let registered = registered().await;
    let held = lock(&config, "pending:pool".to_owned(), "pool").await?;
    let made = async {
        let existing = rows()
            .await?
            .iter()
            .filter(|row| row.state != "claiming")
            .count();
        let wanted = count.unwrap_or_else(|| config.pending_pool_size.saturating_sub(existing));
        let mut made = Vec::new();
        for _ in 0..wanted {
            made.push(Box::pin(build_one(&config, &manager, &registered)).await?);
        }
        Ok::<_, laravel::Error>(made)
    }
    .await;
    held.release().await;
    made
}

/// Make one pending database: see [the module](self).
async fn build_one(
    config: &TenancyConfig,
    manager: &AnyDatabaseManager,
    registered: &[String],
) -> laravel::Result<String> {
    let name = format!(
        "{}{}",
        config.pending_database_prefix,
        laravel::str::random(NAME_SUFFIX).to_ascii_lowercase()
    );
    let identity = crate::provisioning::new_identity();
    let central = central()?;
    let recorded = central
        .query(sql(
            central.driver(),
            "INSERT INTO tenant_pending_databases (name, identity, state, migrations, created_at) \
             VALUES (?, ?, 'creating', ?, CURRENT_TIMESTAMP)",
        ))
        .bind(name.as_str())
        .bind(identity.as_str())
        .bind(registered.join("\n"))
        .statement()
        .await;
    if let Err(error) = recorded {
        // The framework repeats an insert whose reply was lost: a row with this identity, made
        // a moment ago, is this run's.
        let ours = laravel::db::is_unique_violation(&error)
            && rows()
                .await?
                .iter()
                .any(|row| row.name == name && row.identity == identity);
        if !ours {
            return Err(missing_table(error));
        }
    }
    match manager.create(&name).await {
        Ok(()) => {}
        // The connection was lost and the database exists: this run made it, since the name is
        // random and its row is this run's.
        Err(error) if crate::database::maybe_created(&error) => {}
        Err(error) => {
            // A database left open keeps its row, so `tenants:pending-clear` finds and drops it.
            if !crate::database::left_open(&error) {
                let _ = delete_row(&name).await;
            }
            return Err(error);
        }
    }
    let built = Box::pin(build_in(config, manager, &name, &identity)).await;
    match built {
        Ok(()) => {
            set_state(&name, "available").await?;
            Ok(name)
        }
        Err(error) => {
            // The row goes only with the database: while it's there, `tenants:pending-clear`
            // finds and drops what's left.
            let error = match manager.drop(&name).await {
                Ok(()) => {
                    let _ = delete_row(&name).await;
                    error
                }
                Err(dropped) => error.context(format!(
                    "the pending database {name} COULDN'T BE DROPPED after this failure \
                     ({dropped}); it remains, closed to PUBLIC, with \
                     its row in `tenant_pending_databases`. `tenants:pending-clear` drops both"
                )),
            };
            Err(if needs_tenant(&error) {
                refusal(format!(
                    "a tenant migration needs a tenant ({error:#}), so pending databases can't \
                     be made for this application: they're migrated before any tenant is \
                     chosen. Set `pending_pool_size` to 0, or make the migration work without \
                     a tenant"
                ))
            } else {
                error.context(format!("the pending database {name} wasn't made"))
            })
        }
    }
}

/// The database `name` exists: close it, mark it pending, migrate it, check it.
async fn build_in(
    config: &TenancyConfig,
    manager: &AnyDatabaseManager,
    name: &str,
    identity: &str,
) -> laravel::Result<()> {
    let roles = crate::postgres_roles::enabled(config);
    if roles {
        Box::pin(crate::postgres_roles::close_database(name)).await?;
    }
    let connection = crate::connections::pending_connection(name)?;
    let migrated = async {
        let mut lock = crate::migrations::lock::Lock::acquire(&connection).await?;
        let outcome = async {
            crate::provisioning::write_pending_marker(&connection, identity).await?;
            if let Ok(migrations) = laravel::resolve::<TenantMigrations>().await {
                BUILDING
                    .scope(
                        connection.name().to_owned(),
                        migrations.run_pending(&connection, &mut lock, &mut |_| {}),
                    )
                    .await?;
            }
            Ok::<_, laravel::Error>(())
        }
        .await;
        let released = lock.release().await;
        outcome?;
        released
    }
    .await;
    connection.close().await;
    migrated?;
    if roles {
        Box::pin(crate::postgres_roles::check_pending(name)).await?;
    }
    manager.check_movable(name).await
}

// Claiming one ----------------------------------------------------------------------------------

/// Drop the pending database `name` and then its row. The row goes only with the database: while
/// it's there, `tenants:pending-clear --stale` finds and drops what's left, and nothing else can.
async fn drop_with_row(manager: &AnyDatabaseManager, name: &str) -> laravel::Result<()> {
    if manager.exists(name).await.unwrap_or(true) {
        manager.drop(name).await.map_err(|error| {
            error.context(format!(
                "the pending database {name} COULDN'T BE DROPPED. It remains, with its row in \
                 `tenant_pending_databases`: `tenants:pending-clear --stale=MINUTES` drops both"
            ))
        })?;
    }
    let _ = delete_row(name).await;
    Ok(())
}

/// Drop `row`'s database and its row, warn, and dispatch [`PendingDatabaseDiscarded`].
async fn discard(manager: &AnyDatabaseManager, name: &str, reason: String) {
    let reason = match drop_with_row(manager, name).await {
        Ok(()) => reason,
        Err(left) => format!("{reason}; {left}"),
    };
    tracing::warn!(
        target: "laravel_rust_tenancy",
        "the pending database {name} was discarded instead of claimed: {reason}"
    );
    let event = PendingDatabaseDiscarded {
        database: name.to_owned(),
        reason,
    };
    let _ = Box::pin(crate::tenancy::central(event.dispatch())).await;
}

/// Whether the pending database `name` is being claimed by the tenant `key`.
async fn taken_by(key: &str, name: &str) -> laravel::Result<bool> {
    Ok(rows().await?.iter().any(|row| {
        row.name == name && row.state == "claiming" && row.claimed_by.as_deref() == Some(key)
    }))
}

/// Take the oldest available row for `key`: `None` when there's none left.
async fn take(key: &str) -> laravel::Result<Option<Row>> {
    let central = central()?;
    let driver = central.driver();
    loop {
        let candidates = rows()
            .await?
            .into_iter()
            .filter(|row| row.state == "available")
            .take(8)
            .collect::<Vec<_>>();
        if candidates.is_empty() {
            return Ok(None);
        }
        for row in candidates {
            let taken = central
                .query(sql(
                    driver,
                    "UPDATE tenant_pending_databases SET state = 'claiming', claimed_by = ?, \
                     claimed_at = CURRENT_TIMESTAMP WHERE name = ? AND state = 'available'",
                ))
                .bind(key)
                .bind(row.name.as_str())
                .update()
                .await?;
            // The framework repeats an update whose reply was lost, and the second run finds the
            // row taken. The caller holds the tenant's claim lock and the row was free a moment
            // ago, so a claim by this tenant is this one.
            if taken == 1 || taken_by(key, &row.name).await? {
                return Ok(Some(row));
            }
        }
    }
}

/// [`Tenants::provision_from_pending`]: see [the module](self).
pub(crate) async fn provision(
    tenant: &TenantEntry,
    tenants: &Tenants,
) -> laravel::Result<ProvisionReport> {
    crate::provisioning::require_database_mode("Tenants::provision_from_pending")?;
    let config = with_config(Clone::clone)?;
    check_settings(&config)?;
    // The pool is on the default server only: a tenant on a registered server is provisioned
    // there now.
    if config.pending_pool_size == 0 || !tenant.placement().is_standard() {
        return fall_back(tenant, tenants).await;
    }
    let key = tenant.key().clone();
    if matches!(tenant.database_identity(), StoredIdentity::Stored(_)) {
        return Err(refusal(format!(
            "tenant `{key}` already has a database identity stored, so it isn't new; use \
             `Tenants::resume_provisioning` for a tenant whose provisioning stopped part-way"
        )));
    }
    let target = crate::driver::database_name(&config, &key)?;
    Box::pin(crate::provisioning::may_change(&config, &target)).await?;
    let manager = AnyDatabaseManager::for_pending()?;
    let exists = || {
        TenancyError::DatabaseExists {
            database: target.clone(),
        }
        .into_error()
    };
    if manager.exists(&target).await? {
        return Err(exists());
    }
    let roles = crate::postgres_roles::enabled(&config);
    // A deprovision of the key holds this lock from before it reads the row until the database
    // is dropped (`ClaimGuard`): the claim and it never interleave.
    let guard = lock(&config, crate::tenant_lock::claim(&key), "claims").await?;
    let claimed = async {
        // A claim that fails after its rename drops the database under the tenant's name.
        let mut drops = Box::pin(DropLock::take(&config, &manager, &target)).await?;
        let claimed = async {
            let held = if roles {
                Some(Box::pin(crate::postgres_roles::claim_lock(&key)).await?)
            } else {
                None
            };
            let claimed = Box::pin(claim(
                (&manager, &mut drops),
                tenant,
                tenants,
                &target,
                roles,
            ))
            .await;
            if let Some(held) = held {
                held.release().await;
            }
            claimed
        }
        .await;
        drops.release().await;
        claimed
    }
    .await;
    guard.release().await;
    match claimed? {
        Some(identity) => {
            let continuing = if tenant.database_identity().is_tracked() {
                tenant.with_identity(StoredIdentity::Stored(identity))
            } else {
                tenant.clone()
            };
            let (mut report, made_ready) = crate::provisioning::provision_quietly(
                &continuing,
                Steps {
                    create: false,
                    existing: Existing::Continue(IfReady::Refuse),
                    migrate: true,
                },
                "Tenants::provision_from_pending",
                Some(tenants),
            )
            .await?;
            report.from_pool = true;
            if made_ready {
                crate::provisioning::announce_provisioned(&continuing, &report).await;
            }
            Ok(report)
        }
        None => fall_back(tenant, tenants).await,
    }
}

/// After a claim's rename, the tenant's row is read again: a change to it that didn't take the
/// claim lock (the application's own code, say) must never leave a tenant whose database
/// carries an identity nothing stores. The database is the claim's own, and is dropped.
async fn still_held(
    (manager, drops): (&AnyDatabaseManager, &mut DropLock),
    tenants: &Tenants,
    key: &TenantKey,
    target: &str,
    row: &str,
    identity: &str,
) -> laravel::Result<()> {
    let held = tenants.verify_identity(key, Some(identity)).await;
    let Err(error) = held else {
        return Ok(());
    };
    let dropped = Box::pin(undo_rename(manager, drops, target, identity)).await;
    let _ = delete_row(row).await;
    Err(match dropped {
        Ok(()) => error,
        Err(left) => error.context(format!(
            "the database `{target}` it was renamed to COULDN'T BE DROPPED ({left}), and nothing \
             serves it. Drop it as the admin account: {}",
            crate::provisioning::drop_statement(target)
        )),
    })
}

/// Drop `target`, the database a claim renamed and gave `identity`. The connection that lost the
/// rename's reply may have been the lock's too, so it's taken again if it has to be: left there,
/// the database would keep the tenant from being created. Whatever another process has put there
/// meanwhile has another marker, and stays.
async fn undo_rename(
    manager: &AnyDatabaseManager,
    drops: &mut DropLock,
    target: &str,
    identity: &str,
) -> laravel::Result<()> {
    let config = with_config(Clone::clone)?;
    drops.keep(&config, manager).await?;
    if !manager.exists(target).await? {
        return Ok(());
    }
    drops.drop_database(manager, &claimed_as(identity)).await
}

/// The marker a claim gave the database it renamed.
fn claimed_as(identity: &str) -> Shown {
    Shown {
        identity: Some(identity.to_owned()),
        dropping: false,
    }
}

/// Ordinary provisioning, reported as not from the pool.
async fn fall_back(tenant: &TenantEntry, tenants: &Tenants) -> laravel::Result<ProvisionReport> {
    let mut report = tenants.provision_entry(tenant).await?;
    report.from_pool = false;
    Ok(report)
}

/// Under the tenant's lock: claim a pending database for `tenant` and rename it to `target`.
/// Returns the identity its marker now carries, or `None` when no candidate was left.
#[expect(
    clippy::too_many_lines,
    reason = "a claim's steps, each undoing the ones before it on failure, read best in order"
)]
async fn claim(
    (manager, drops): (&AnyDatabaseManager, &mut DropLock),
    tenant: &TenantEntry,
    tenants: &Tenants,
    target: &str,
    roles: bool,
) -> laravel::Result<Option<String>> {
    let key = tenant.key();
    let tracked = tenant.database_identity().is_tracked();
    // What the tenant's row held when it was loaded: the identity is stored by compare-and-set
    // against it, so of two runs for one tenant only the first claims a database.
    let expected = match tenant.database_identity() {
        StoredIdentity::Stored(stored) => Some(stored.clone()),
        _ => None,
    };
    if manager.exists(target).await? {
        return Err(TenancyError::DatabaseExists {
            database: target.to_owned(),
        }
        .into_error());
    }
    let registered = registered().await;
    while let Some(row) = take(key.as_str()).await? {
        if !built_with_prefix(&row.migrations, &registered) {
            discard(
                manager,
                &row.name,
                "stale: it was built with tenant migrations that aren't the start of the ones \
                 registered now (one was removed, renamed or reordered)"
                    .to_owned(),
            )
            .await;
            continue;
        }
        let identity = crate::provisioning::new_identity();
        if tracked {
            // The central side decides first: the row holds the identity before the database
            // is the tenant's. Another run that stored first wins (`IdentityConflict`), and the
            // candidate goes back to the pool untouched.
            if let Err(error) = tenants
                .swap_identity(key, expected.as_deref(), Some(identity.clone()))
                .await
            {
                let _ = set_state(&row.name, "available").await;
                return Err(error);
            }
        }
        // Put back what the row held, by compare-and-set: a row another run changed since is
        // left alone.
        let put_back = || async {
            if tracked {
                let _ = tenants
                    .restore_identity(key, &identity, expected.clone())
                    .await;
            }
        };
        match Box::pin(mark_claimed(&row, &identity)).await {
            Ok(true) => {}
            Ok(false) => {
                put_back().await;
                discard(
                    manager,
                    &row.name,
                    "spoiled: its marker doesn't say `pending` with the identity its row \
                     recorded"
                        .to_owned(),
                )
                .await;
                continue;
            }
            Err(error) => {
                put_back().await;
                discard(
                    manager,
                    &row.name,
                    format!("spoiled: its marker couldn't be checked ({error})"),
                )
                .await;
                continue;
            }
        }
        match manager.rename_pending(&row.name, target).await {
            Ok(()) => {}
            Err(error)
                if matches!(
                    error.downcast_ref::<TenancyError>(),
                    Some(TenancyError::DatabaseExists { .. })
                ) =>
            {
                put_back().await;
                return Err(match drop_with_row(manager, &row.name).await {
                    Ok(()) => error,
                    Err(left) => error.context(left.to_string()),
                });
            }
            Err(error) => {
                put_back().await;
                discard(
                    manager,
                    &row.name,
                    format!("it couldn't be renamed to {target} ({error})"),
                )
                .await;
                continue;
            }
        }
        if tracked {
            Box::pin(still_held(
                (manager, drops),
                tenants,
                key,
                target,
                &row.name,
                &identity,
            ))
            .await?;
        }
        delete_row(&row.name).await?;
        if roles
            && let Err(error) = Box::pin(crate::postgres_roles::create_holding(key, target)).await
        {
            // The database is the tenant's by name and marker, but no role of its may connect:
            // it goes, with the identity stored for it, so the next run starts afresh.
            let dropped = Box::pin(undo_rename(manager, drops, target, &identity)).await;
            let restored = if tracked {
                tenants
                    .restore_identity(key, &identity, expected.clone())
                    .await
            } else {
                Ok(())
            };
            return Err(error.context(match (dropped, restored) {
                (Ok(()), Ok(())) => format!(
                    "claiming a pending database for tenant `{key}` failed, and the database \
                     `{target}` it was renamed to was dropped{}",
                    if tracked {
                        " and the identity stored for it removed"
                    } else {
                        ""
                    }
                ),
                (Ok(()), Err(restore)) => format!(
                    "claiming a pending database for tenant `{key}` failed, and the database \
                     `{target}` it was renamed to was dropped, but the identity stored for it \
                     COULDN'T BE REMOVED ({restore}); nothing serves it, and the next \
                     `tenants:create-database --tenant={key}` replaces it"
                ),
                (Err(drop), restored) => format!(
                    "claiming a pending database for tenant `{key}` failed, and the database \
                     `{target}` it was renamed to COULDN'T BE DROPPED ({drop}). It remains, \
                     closed to PUBLIC{}. Drop it as the admin \
                     account: `DROP DATABASE \"{target}\" WITH (FORCE)`",
                    match restored {
                        Ok(()) if tracked =>
                            ", and the tenant's row no longer stores its identity".to_owned(),
                        Ok(()) => String::new(),
                        Err(restore) =>
                            format!(", and the tenant's row still stores its identity ({restore})"),
                    }
                ),
            }));
        }
        return Ok(Some(identity));
    }
    Ok(None)
}

/// Under the pending database's migration lock: its marker must say `pending` with exactly
/// the identity `row` recorded, checked in SQL by bytes and again here; it then becomes
/// `provisioning` with `identity`. Returns whether it did.
async fn mark_claimed(row: &Row, identity: &str) -> laravel::Result<bool> {
    let connection = crate::connections::pending_connection(&row.name)?;
    let checked = async {
        let lock = crate::migrations::lock::Lock::acquire(&connection).await?;
        let outcome = async {
            let before = crate::provisioning::marker(&connection).await?;
            if before.readiness != Readiness::Pending
                || before.identity.as_deref() != Some(row.identity.as_str())
            {
                return Ok(false);
            }
            if !crate::provisioning::claim_marker(&connection, &row.identity, identity).await? {
                return Ok(false);
            }
            let after = crate::provisioning::marker(&connection).await?;
            Ok::<_, laravel::Error>(
                after.readiness == Readiness::Provisioning
                    && after.identity.as_deref() == Some(identity),
            )
        }
        .await;
        let released = lock.release().await;
        let claimed = outcome?;
        released?;
        Ok::<_, laravel::Error>(claimed)
    }
    .await;
    connection.close().await;
    checked
}

// Clearing --------------------------------------------------------------------------------------

/// What `tenants:pending-clear` did, one line per database, and what it left as it was, one
/// line each with the reason.
pub(crate) struct Cleared {
    pub(crate) done: Vec<String>,
    pub(crate) left: Vec<String>,
}

/// `tenants:pending-clear`. A database that can't be cleared is reported in
/// [`Cleared::left`], and the rest of the pool is cleared all the same.
pub(crate) async fn clear(stale: Option<Duration>, unrecorded: bool) -> laravel::Result<Cleared> {
    let config = with_config(Clone::clone)?;
    check_settings(&config)?;
    let manager = AnyDatabaseManager::for_pending()?;
    let held = lock(&config, "pending:pool".to_owned(), "pool").await?;
    let cleared = Box::pin(clear_locked(&config, &manager, stale, unrecorded)).await;
    held.release().await;
    cleared
}

async fn clear_locked(
    config: &TenancyConfig,
    manager: &AnyDatabaseManager,
    stale: Option<Duration>,
    unrecorded: bool,
) -> laravel::Result<Cleared> {
    let mut cleared = Cleared {
        done: Vec::new(),
        left: Vec::new(),
    };
    let stale_names = match stale {
        Some(age) => stale_claims(age).await?,
        None => Vec::new(),
    };
    let rows = rows().await?;
    for row in &rows {
        match Box::pin(clear_row(config, manager, row, &stale_names)).await {
            Ok(Some(line)) => cleared.done.push(line),
            Ok(None) => {}
            Err(error) => cleared
                .left
                .push(format!("{}: left as it is: {error}", row.name)),
        }
    }
    if unrecorded {
        let recorded: Vec<&str> = rows.iter().map(|row| row.name.as_str()).collect();
        for name in manager.pending_databases().await? {
            if !recorded.contains(&name.as_str()) {
                match Box::pin(drop_unrecorded(manager, &name)).await {
                    Ok(()) => cleared
                        .done
                        .push(format!("{name}: no row recorded it: dropped")),
                    Err(error) => cleared.left.push(format!("{name}: left as it is: {error}")),
                }
            }
        }
    }
    Ok(cleared)
}

/// Drop `name`, under the pending prefix with no row, only when its marker says `pending`: a
/// database that merely has the prefix (another application's, or one made by hand) isn't the
/// pool's to drop.
async fn drop_unrecorded(manager: &AnyDatabaseManager, name: &str) -> laravel::Result<()> {
    let connection = crate::connections::pending_connection(name)?;
    let found = Box::pin(crate::provisioning::marker(&connection)).await;
    connection.close().await;
    if found?.readiness != Readiness::Pending {
        return Err(refusal(
            "its marker doesn't say `pending`, so it isn't a pending database; it has only the \
             prefix",
        ));
    }
    manager.drop(name).await
}

/// The tenant database a claiming row's claim renames to, when its key is still a valid key.
fn claim_target(config: &TenancyConfig, row: &Row) -> Option<(String, String)> {
    let key = row.claimed_by.as_deref()?;
    let parsed = TenantKey::parse(key).ok()?;
    let target = crate::driver::database_name(config, &parsed).ok()?;
    Some((key.to_owned(), target))
}

/// Clear one row's database and the row, saying what was done; `None` for a claim that isn't
/// stale, which is left alone.
async fn clear_row(
    config: &TenancyConfig,
    manager: &AnyDatabaseManager,
    row: &Row,
    stale_names: &[String],
) -> laravel::Result<Option<String>> {
    if row.state == "claiming" {
        if !stale_names.contains(&row.name) {
            return Ok(None);
        }
        // A SQLite claim stopped between the hard link and the unlink of its rename: the file
        // is under both names, and the tenant's name is the one it was going to keep.
        if let Some((key, target)) = claim_target(config, row)
            && manager.finish_rename(&row.name, &target)?
        {
            // Killed before its marker said it was the tenant's (the claim marks it first, so
            // only a database changed by hand is in this state): still a pending database, now
            // under the tenant's name, which nothing would ever use. It goes.
            let connection = crate::connections::pending_connection(&target)?;
            let found = Box::pin(crate::provisioning::marker(&connection)).await;
            connection.close().await;
            let found = found?;
            if found.readiness == Readiness::Pending
                && found.identity.as_deref() == Some(row.identity.as_str())
            {
                let mut drops = Box::pin(DropLock::take(config, manager, &target)).await?;
                let dropped =
                    Box::pin(drops.drop_database(manager, &claimed_as(&row.identity))).await;
                drops.release().await;
                dropped?;
                delete_row(&row.name).await?;
                return Ok(Some(format!(
                    "{}: a claim by `{key}` stopped in the middle of its rename, before it \
                     marked the database as the tenant's: dropped. If the tenant has no \
                     database, it may have an identity stored with none: provision it again",
                    row.name
                )));
            }
            delete_row(&row.name).await?;
            return Ok(Some(format!(
                "{}: a claim by `{key}` stopped in the middle of its rename: the rename was \
                 finished, and `{target}` is the tenant's. Finish the tenant with \
                 `tenants:migrate --tenant={key}`",
                row.name
            )));
        }
        let key = row.claimed_by.clone().unwrap_or_default();
        let mut exists = manager.exists(&row.name).await?;
        // A MySQL claim stopped with its tables moved, or before that with the tenant's database
        // made for them: either way one of the two is empty, and goes.
        if exists && manager.is_hollow(&row.name).await? {
            manager.drop(&row.name).await?;
            exists = false;
        } else if exists
            && let Some((_, target)) = claim_target(config, row)
            && manager.is_hollow(&target).await?
        {
            let drops = Box::pin(DropLock::take(config, manager, &target)).await?;
            let dropped = match manager.is_hollow(&target).await {
                Ok(true) => manager.drop(&target).await,
                found => found.map(drop),
            };
            drops.release().await;
            dropped?;
        }
        if exists {
            manager.drop(&row.name).await?;
            delete_row(&row.name).await?;
            return Ok(Some(format!(
                "{}: a claim by `{key}` that never finished, before its rename: dropped. If \
                 the tenant has no database, it may have an identity stored with none: provision \
                 it again",
                row.name
            )));
        }
        delete_row(&row.name).await?;
        return Ok(Some(format!(
            "{}: a claim by `{key}` that never finished, after its rename: row removed. Finish \
             the tenant with `tenants:migrate --tenant={key}`",
            row.name
        )));
    }
    let exists = manager.exists(&row.name).await?;
    if exists {
        manager.drop(&row.name).await?;
    }
    delete_row(&row.name).await?;
    Ok(Some(format!(
        "{}: {} pending database {}",
        row.name,
        row.state,
        if exists {
            "dropped"
        } else {
            "had no database; row removed"
        }
    )))
}

/// The rows in state `claiming` whose claim started more than `age` ago.
async fn stale_claims(age: Duration) -> laravel::Result<Vec<String>> {
    let central = central()?;
    let minutes = i64::try_from(age.as_secs() / 60).unwrap_or(i64::MAX);
    let query = match central.driver() {
        Driver::Postgres => central
            .query(
                "SELECT name FROM tenant_pending_databases WHERE state = 'claiming' \
                 AND claimed_at < CURRENT_TIMESTAMP - make_interval(mins => $1::int)",
            )
            .bind(i32::try_from(minutes).unwrap_or(i32::MAX)),
        Driver::Sqlite => central
            .query(
                "SELECT name FROM tenant_pending_databases WHERE state = 'claiming' \
                 AND claimed_at < datetime('now', ?)",
            )
            .bind(format!("-{minutes} minutes")),
        _ => central
            .query(
                "SELECT name FROM tenant_pending_databases WHERE state = 'claiming' \
                 AND claimed_at < CURRENT_TIMESTAMP - INTERVAL ? MINUTE",
            )
            .bind(minutes),
    };
    query
        .select()
        .await?
        .iter()
        .map(|row| row.try_get::<String>("name"))
        .collect()
}

// Reporting -------------------------------------------------------------------------------------

/// What `tenants:doctor` and `tenants:pending-list` report: each row with whether its database
/// exists and whether its migrations are still the start of the registered ones, and every
/// database under the pending prefix that no row records.
pub(crate) struct Report {
    /// Each row, whether its database exists, whether it's current, and what's wrong with it
    /// when it can't be looked at as usual.
    pub(crate) rows: Vec<(Row, bool, bool, Option<String>)>,
    pub(crate) unrecorded: Vec<String>,
}

pub(crate) async fn report() -> laravel::Result<Report> {
    let config = with_config(Clone::clone)?;
    check_settings(&config)?;
    let manager = AnyDatabaseManager::for_pending()?;
    let registered = registered().await;
    let mut rows = Vec::new();
    for row in self::rows().await? {
        let current = built_with_prefix(&row.migrations, &registered);
        // One row whose file can't be looked at never stops the others being listed.
        let half_renamed = match claim_target(&config, &row) {
            Some((key, target)) if row.state == "claiming" => manager
                .half_renamed(&row.name, &target)
                .unwrap_or(false)
                .then(|| {
                    format!(
                        "a claim by `{key}` stopped in the middle of its rename: one file under \
                         both names. `tenants:pending-clear --stale=MINUTES` finishes it"
                    )
                }),
            _ => None,
        };
        let (exists, problem) = match half_renamed {
            Some(problem) => (true, Some(problem)),
            None => match manager.exists(&row.name).await {
                Ok(exists) => (exists, None),
                Err(error) => (false, Some(format!("can't be looked at: {error}"))),
            },
        };
        rows.push((row, exists, current, problem));
    }
    let unrecorded = manager
        .pending_databases()
        .await?
        .into_iter()
        .filter(|name| !rows.iter().any(|(row, _, _, _)| &row.name == name))
        .collect();
    Ok(Report { rows, unrecorded })
}

#[cfg(test)]
mod tests {
    use super::{built_with_prefix, sql};
    use laravel::db::Driver;

    #[test]
    fn a_pool_built_with_the_start_of_todays_migrations_is_current() {
        let today = ["a".to_owned(), "b".to_owned(), "c".to_owned()];
        assert!(built_with_prefix("a\nb", &today));
        assert!(built_with_prefix("", &today));
        assert!(built_with_prefix("a\nb\nc", &today));
        assert!(!built_with_prefix("a\nc", &today), "one removed");
        assert!(!built_with_prefix("b\na", &today), "reordered");
        assert!(!built_with_prefix("a\nb\nc\nd", &today), "one unregistered");
        assert!(!built_with_prefix("a\nx", &today), "renamed");
    }

    #[test]
    fn placeholders_follow_the_driver() {
        assert_eq!(
            sql(Driver::Postgres, "a = ? AND b = ?").0,
            "a = $1 AND b = $2"
        );
        assert_eq!(sql(Driver::Sqlite, "a = ?").0, "a = ?");
    }
}
