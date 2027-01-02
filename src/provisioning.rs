//! Provisioning tenants: creating a tenant's database, migrating it, and marking it ready.
//!
//! # How the package knows a tenant is ready
//!
//! Each tenant database has a one-row `tenant_provisioning` table. [`Tenants::provision`] writes
//! `provisioning` to it straight after creating the database, with a random identity for that
//! database, runs the tenant migrations, and writes `ready` last, all while holding the tenant's
//! migration lock. A request reads the marker when it registers the tenant's connection, which
//! happens once per tenant per process (until the connection is evicted), so a ready tenant
//! costs no query per request.
//!
//! Readiness is therefore per process. Another process may drop the database and create it
//! again, so a registered connection is checked again, with a fresh connection, at the first
//! scope entry after
//! [`readiness_revalidate_interval`](crate::TenancyConfig::readiness_revalidate_interval) (30
//! seconds by default), and at the first entry after a query on it failed: the database must
//! still be ready and carry the identity registered. Otherwise the connection is forgotten and
//! registered afresh, which fails with [`TenancyError::TenantNotReady`] until the new database is
//! provisioned. On SQLite, every scope entry also re-runs the path check and compares the file's
//! device and inode with the ones registered, and every connection the pool opens checks it
//! opened that file.
//!
//! A new registration for a request needs, in order: the database to exist (a central query, or
//! for SQLite a file check), the connection to reach it, and the marker to say `ready`.
//! Otherwise the request fails with [`TenancyError::TenantNotReady`], `503` by default
//! ([`TenancyConfig::not_ready_status`](crate::TenancyConfig::not_ready_status)), before any
//! scope is entered: it never falls through to the central database or another tenant. Inside
//! the process that is provisioning, a connection provisioning registered stays not ready
//! until provisioning finishes, so a concurrent request there can't reuse it early.
//!
//! A database with no marker isn't ready, with one exception for upgrades: on PostgreSQL, a
//! tenant provisioned before 0.1.0-beta.3 has no marker, and counts as ready while every
//! registered tenant migration is recorded as applied. Run `tenants:mark-ready` once after
//! upgrading to give those tenants a marker (see UPGRADE.md). [`mark_ready`] marks a database
//! made some other way, such as restored from a backup.
//!
//! [`Tenants::provision`]: crate::Tenants::provision

use std::sync::{Arc, Mutex, PoisonError};

use laravel::container::Inject;
use laravel::db::{Connection, Driver};
use laravel::queue::{Attempt, job};

use crate::config::with_config;
use crate::connections::TenantConnections;
use crate::database::{AnyDatabaseManager, TenantDatabaseManager as _};
use crate::drop_lock::{DropLock, Shown};
use crate::migrations::TenantMigrations;
use crate::migrations::lock::Lock;
use crate::{Mode, StoredIdentity, TenancyError, TenantEntry, TenantKey, Tenants, tenancy};

/// The marker table in each tenant database.
pub const TABLE: &str = "tenant_provisioning";

/// The marker status of a pending database.
pub(crate) const PENDING: &str = "pending";

/// The marker status of a database a deprovision has started to drop: written before the
/// tenant's identity is cleared, so a deprovision that stops after that can be run again.
pub(crate) const DROPPING: &str = "dropping";

/// The marker status of a database a provisioning run made and then failed on, which it's dropping
/// or couldn't. It never was ready, so whichever run comes next drops it and makes it anew.
pub(crate) const FAILED: &str = "failed";

/// The marker table as PostgreSQL statements name it, schema-qualified, so a temporary table of
/// the same name (searched before every other schema) is never read or written in its place.
pub(crate) const QUALIFIED_TABLE: &str = "public.tenant_provisioning";

/// The marker table's name in `driver`'s statements: [`QUALIFIED_TABLE`] on PostgreSQL.
const fn marker_table(driver: Driver) -> &'static str {
    match driver {
        Driver::Postgres => QUALIFIED_TABLE,
        _ => TABLE,
    }
}

/// `SELECT <column> FROM <marker> WHERE id = 1` for `driver`.
const fn select_marker(driver: Driver, column: Column) -> &'static str {
    match (driver, column) {
        (Driver::Postgres, Column::Status) => {
            "SELECT status FROM public.tenant_provisioning WHERE id = 1"
        }
        (Driver::Postgres, Column::Identity) => {
            "SELECT identity FROM public.tenant_provisioning WHERE id = 1"
        }
        (_, Column::Status) => "SELECT status FROM tenant_provisioning WHERE id = 1",
        (_, Column::Identity) => "SELECT identity FROM tenant_provisioning WHERE id = 1",
    }
}

/// A marker column read on its own.
#[derive(Clone, Copy)]
enum Column {
    Status,
    Identity,
}

/// What a tenant database's marker says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Readiness {
    /// Provisioned: the marker says `ready`, or there's no marker but there are tenant
    /// migrations (a tenant from before the marker existed).
    Ready,
    /// The marker says provisioning started and hasn't finished.
    Provisioning,
    /// A pending database, made ahead of time for a tenant not yet chosen (see
    /// [`pending`](crate::pending)). Never ready, on any path: requests refuse it, provisioning
    /// and `tenants:mark-ready` won't continue it, and only a claim turns it into a tenant's.
    Pending,
    /// A deprovision started dropping it: never ready, never continued. Only a deprovision of
    /// the tenant, run again, finishes it.
    Dropping,
    /// The provisioning run that made it failed: never ready, never continued. The next run drops
    /// it, and makes the tenant's database anew.
    Failed,
    /// Neither a marker nor tenant migrations.
    Unprovisioned,
}

impl Readiness {
    /// Whether the database is about to go: its drop has begun, or may be run by whoever comes.
    pub(crate) fn is_going(self) -> bool {
        matches!(self, Self::Dropping | Self::Failed)
    }
}

/// A tenant database's marker: its readiness, and the random identity provisioning gave it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Marker {
    pub(crate) readiness: Readiness,
    /// `None` for a database marked before identities existed, or with no marker.
    pub(crate) identity: Option<String>,
    /// The tenant's maintenance, when it's down: see [`maintenance`](crate::maintenance).
    pub(crate) maintenance: Option<crate::maintenance::Maintenance>,
}

/// The current database's marker.
pub(crate) async fn marker(connection: &Connection) -> laravel::Result<Marker> {
    let driver = connection.driver();
    if table_exists(connection, driver, marker_table(driver)).await? {
        // Columns by name, never `*`: SQLx's SQLite statement cache keeps a `SELECT *`'s column
        // list from before a column was added.
        let status = connection
            .query(crate::schemas::sql(
                connection,
                select_marker(driver, Column::Status),
            ))
            .scalar::<String>()
            .await?;
        // A marker table from before the identity column has none.
        let identity = match connection
            .query(crate::schemas::sql(
                connection,
                select_marker(driver, Column::Identity),
            ))
            .scalar::<Option<String>>()
            .await
        {
            // Untrusted: the tenant can write its own marker. Anything that isn't an identity this
            // package could have made counts as none.
            Ok(identity) => identity.flatten().filter(|identity| well_formed(identity)),
            Err(_) if !has_column(connection, "identity").await? => None,
            Err(error) => return Err(error),
        };
        let maintenance = crate::maintenance::read(connection).await?;
        return Ok(Marker {
            readiness: match status.as_deref() {
                Some("ready") => Readiness::Ready,
                Some(PENDING) => Readiness::Pending,
                Some(DROPPING) => Readiness::Dropping,
                Some(FAILED) => Readiness::Failed,
                _ => Readiness::Provisioning,
            },
            identity,
            maintenance,
        });
    }
    // No marker. A PostgreSQL tenant provisioned before 0.1.0-beta.3 has none; it counts as
    // ready only when every registered tenant migration is recorded as applied. MySQL and SQLite
    // tenants are all newer than the marker, so a database without one is never ready there.
    let legacy = driver == Driver::Postgres
        && table_exists(connection, driver, crate::migrations::TABLE).await?
        && all_migrations_applied(connection).await?;
    Ok(Marker {
        readiness: if legacy {
            Readiness::Ready
        } else {
            Readiness::Unprovisioned
        },
        identity: None,
        maintenance: None,
    })
}

/// Whether the application registers tenant migrations and every one is recorded as applied on
/// `connection`'s database.
async fn all_migrations_applied(connection: &Connection) -> laravel::Result<bool> {
    let Ok(migrations) = laravel::resolve::<TenantMigrations>().await else {
        return Ok(false);
    };
    let statuses = migrations.status(connection).await?;
    Ok(!statuses.is_empty()
        && statuses
            .iter()
            .all(|status| status.batch.is_some() && !status.partially_applied))
}

/// Fail for a tenant that doesn't store its database's identity, when
/// [`TenancyConfig::require_database_identity`] asks for one.
pub(crate) fn require_identity(
    config: &crate::TenancyConfig,
    key: &TenantKey,
    stored: &StoredIdentity,
) -> laravel::Result<()> {
    if config.require_database_identity && !stored.is_tracked() {
        return Err(TenancyError::DatabaseIdentityRequired {
            key: key.to_string(),
        }
        .into_error());
    }
    Ok(())
}

/// A new random identity for a tenant database: 32 letters and digits (about 190 bits) from
/// the framework's `laravel::str::random`, which draws from the operating system's
/// cryptographically secure generator (`getrandom`), and panics only when the operating system
/// can't provide random bytes. It isn't a secret; it tells one database from another made later
/// under the same name, so it must not be predictable.
pub(crate) fn new_identity() -> String {
    laravel::str::random(IDENTITY_LENGTH)
}

/// Characters in a new identity.
const IDENTITY_LENGTH: usize = 32;

/// Whether `identity` has the shape of one [`new_identity`] makes (or an earlier release made):
/// 1 to 64 ASCII letters and digits.
pub(crate) fn well_formed(identity: &str) -> bool {
    (1..=64).contains(&identity.len()) && identity.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

/// Whether the marker table has `column`.
pub(crate) async fn has_column(
    connection: &Connection,
    column: &'static str,
) -> laravel::Result<bool> {
    let sql = match connection.driver() {
        Driver::Postgres => {
            "SELECT CAST(count(*) AS BIGINT) FROM information_schema.columns \
             WHERE table_schema = 'public' AND table_name = 'tenant_provisioning' \
             AND column_name = $1::text"
        }
        Driver::MySql | Driver::MariaDb => {
            "SELECT COUNT(*) FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = DATABASE() \
             AND TABLE_NAME = 'tenant_provisioning' AND COLUMN_NAME = ?"
        }
        Driver::Sqlite => {
            "SELECT count(*) FROM pragma_table_info('tenant_provisioning') WHERE name = ?"
        }
    };
    Ok(connection
        .query(crate::schemas::sql(connection, sql))
        .bind(column)
        .scalar::<i64>()
        .await?
        .unwrap_or(0)
        > 0)
}

/// Add `column` with `definition` to the marker table unless it has it. Both are the package's
/// own constants.
pub(crate) async fn add_column_if_missing(
    connection: &Connection,
    column: &'static str,
    definition: &'static str,
) -> laravel::Result<()> {
    if !has_column(connection, column).await? {
        let sql = format!(
            "ALTER TABLE {} ADD COLUMN {column} {definition}",
            marker_table(connection.driver())
        );
        connection
            .query(crate::schemas::sql(connection, &sql))
            .statement()
            .await?;
    }
    Ok(())
}

/// Give the marker an identity if it has none: a database marked before identities existed, or
/// whose marker table predates the column.
async fn ensure_identity(connection: &Connection) -> laravel::Result<()> {
    let driver = connection.driver();
    add_column_if_missing(connection, "identity", "VARCHAR(64)").await?;
    crate::maintenance::add_columns(connection).await?;
    let fill = if driver == Driver::Postgres {
        "UPDATE public.tenant_provisioning SET identity = $1 WHERE id = 1 AND identity IS NULL"
    } else {
        "UPDATE tenant_provisioning SET identity = ? WHERE id = 1 AND identity IS NULL"
    };
    connection
        .query(crate::schemas::sql(connection, fill))
        .bind(new_identity())
        .statement()
        .await?;
    Ok(())
}

pub(crate) async fn table_exists(
    connection: &Connection,
    driver: Driver,
    table: &'static str,
) -> laravel::Result<bool> {
    // On PostgreSQL `table` may be schema-qualified; unqualified, it's found on the search path.
    let sql = match driver {
        Driver::Postgres => {
            "SELECT CAST(count(*) AS BIGINT) FROM pg_catalog.pg_class WHERE oid = to_regclass($1::text)"
        }
        Driver::MySql | Driver::MariaDb => {
            "SELECT COUNT(*) FROM information_schema.TABLES \
             WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ?"
        }
        Driver::Sqlite => "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = ?",
    };
    Ok(connection
        .query(sql)
        .bind(crate::schemas::sql(connection, table).0)
        .scalar::<i64>()
        .await?
        .unwrap_or(0)
        > 0)
}

/// The marker table's definition on MySQL, as `table`.
fn mysql_table(table: &str) -> String {
    format!(
        "CREATE TABLE IF NOT EXISTS {table} (\
         id INT PRIMARY KEY CHECK (id = 1), \
         status VARCHAR(16) NOT NULL, \
         identity VARCHAR(64), \
         maintenance_since VARCHAR(64), \
         maintenance_message VARCHAR(1000), \
         maintenance_retry_after BIGINT, \
         updated_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP)"
    )
}

async fn create_table(connection: &Connection) -> laravel::Result<()> {
    let sql = match connection.driver() {
        Driver::Postgres => {
            "CREATE TABLE IF NOT EXISTS public.tenant_provisioning (\
             id INTEGER PRIMARY KEY CHECK (id = 1), \
             status VARCHAR(16) NOT NULL, \
             identity VARCHAR(64), \
             maintenance_since VARCHAR(64), \
             maintenance_message VARCHAR(1000), \
             maintenance_retry_after BIGINT, \
             updated_at TIMESTAMPTZ NOT NULL DEFAULT now())"
        }
        Driver::MySql | Driver::MariaDb => {
            let sql = mysql_table("tenant_provisioning");
            let sql = laravel::db::AssertSqlSafe(sql);
            connection.query(sql).statement().await?;
            return Ok(());
        }
        Driver::Sqlite => {
            "CREATE TABLE IF NOT EXISTS tenant_provisioning (\
             id INTEGER PRIMARY KEY CHECK (id = 1), \
             status TEXT NOT NULL, \
             identity TEXT, \
             maintenance_since TEXT, \
             maintenance_message TEXT, \
             maintenance_retry_after INTEGER, \
             updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP)"
        }
    };
    connection
        .query(crate::schemas::sql(connection, sql))
        .statement()
        .await?;
    Ok(())
}

/// Write `provisioning` unless the database already has a marker: provisioning never makes a
/// ready tenant unready.
async fn mark_provisioning(connection: &Connection) -> laravel::Result<()> {
    create_table(connection).await?;
    let sql = match connection.driver() {
        Driver::Postgres => {
            "INSERT INTO public.tenant_provisioning (id, status) VALUES (1, 'provisioning') \
             ON CONFLICT (id) DO NOTHING"
        }
        Driver::MySql | Driver::MariaDb => {
            "INSERT IGNORE INTO tenant_provisioning (id, status) VALUES (1, 'provisioning')"
        }
        Driver::Sqlite => {
            "INSERT OR IGNORE INTO tenant_provisioning (id, status) VALUES (1, 'provisioning')"
        }
    };
    connection
        .query(crate::schemas::sql(connection, sql))
        .statement()
        .await?;
    ensure_identity(connection).await
}

/// Write the marker of a database this run created: `provisioning`, with `identity`, the one
/// already stored for the tenant.
pub(crate) async fn write_new_marker(
    connection: &Connection,
    identity: &str,
) -> laravel::Result<()> {
    create_table(connection).await?;
    let sql = if connection.driver() == Driver::Postgres {
        "INSERT INTO public.tenant_provisioning (id, status, identity) \
         VALUES (1, 'provisioning', $1)"
    } else {
        "INSERT INTO tenant_provisioning (id, status, identity) VALUES (1, 'provisioning', ?)"
    };
    let inserted = connection
        .query(crate::schemas::sql(connection, sql))
        .bind(identity)
        .statement()
        .await;
    accept_own_marker(connection, inserted, &Readiness::Provisioning, identity).await
}

/// [`write_new_marker`] on MySQL, from a `session` that isn't in `database`. A sealed session's
/// statements are sent once: a repeat would need a new login, which it refuses.
#[cfg(feature = "mysql")]
pub(crate) async fn write_new_marker_in(
    session: &Connection,
    database: &str,
    identity: &str,
) -> laravel::Result<()> {
    // Quoted: ASCII letters, digits, `_` and `-` only.
    crate::database::check_database_name(database, Driver::MySql)?;
    let table = format!("`{database}`.tenant_provisioning");
    let made = laravel::db::AssertSqlSafe(mysql_table(&table));
    session.query(made).statement().await?;
    session
        .query(laravel::db::AssertSqlSafe(format!(
            "INSERT INTO {table} (id, status, identity) VALUES (1, 'provisioning', ?)"
        )))
        .bind(identity)
        .statement()
        .await?;
    Ok(())
}

/// Put the marker a restore loaded into `table` in the place of `database`'s own (MySQL), which
/// becomes `old`: in one statement, so the database is never without one. From a sealed `session`,
/// as [`write_new_marker_in`].
#[cfg(feature = "mysql")]
pub(crate) async fn swap_marker_in(
    session: &Connection,
    database: &str,
    table: &str,
    old: &str,
) -> laravel::Result<()> {
    crate::database::check_database_name(database, Driver::MySql)?;
    // A tenant that stores no identity had no marker written before the load.
    let there = session
        .query(
            "SELECT COUNT(*) FROM information_schema.TABLES \
             WHERE TABLE_SCHEMA = ? AND TABLE_NAME = 'tenant_provisioning'",
        )
        .bind(database)
        .scalar::<i64>()
        .await?;
    let away = if there == Some(0) {
        String::new()
    } else {
        format!("`{database}`.tenant_provisioning TO `{database}`.`{old}`, ")
    };
    session
        .query(laravel::db::AssertSqlSafe(format!(
            "RENAME TABLE {away}`{database}`.`{table}` TO `{database}`.tenant_provisioning"
        )))
        .statement()
        .await?;
    Ok(())
}

/// `inserted`, the result of inserting a marker with `identity`, taking a unique violation as
/// success when the marker there says `readiness` with exactly `identity`. The framework repeats
/// an insert whose reply was lost, and an identity is random and made for one run, so that marker
/// is this run's own.
async fn accept_own_marker<T>(
    connection: &Connection,
    inserted: laravel::Result<T>,
    readiness: &Readiness,
    identity: &str,
) -> laravel::Result<()> {
    match inserted {
        Ok(_) => Ok(()),
        Err(error) if laravel::db::is_unique_violation(&error) => {
            let found = Box::pin(marker(connection)).await?;
            if found.readiness == *readiness && found.identity.as_deref() == Some(identity) {
                Ok(())
            } else {
                Err(error)
            }
        }
        Err(error) => Err(error),
    }
}

/// Mark the database `connection` reaches as provisioned, so requests may use it.
///
/// [`Tenants::provision`](crate::Tenants::provision) does this itself. Call it for a tenant
/// database made another way, such as restored from a backup, once it's complete. Run it on the
/// tenant's own database, outside any tenant scope, for example on a connection from
/// `laravel::db::manager().connect(..)`.
///
/// # Errors
///
/// Returns an error when the marker table can't be created or written.
///
/// ```no_run
/// # async fn example(restored: laravel::db::Connection) -> laravel::Result<()> {
/// laravel_rust_tenancy::provisioning::mark_ready(&restored).await?;
/// # Ok(()) }
/// ```
pub async fn mark_ready(connection: &Connection) -> laravel::Result<()> {
    create_table(connection).await?;
    write_ready(connection, &[PENDING]).await
}

/// Write `ready` to an existing marker table. A marker that says one of `never` is left as it is,
/// and the call fails: a `pending` database is no tenant's, and one that says `dropping` is about
/// to go.
async fn write_ready(connection: &Connection, never: &[&str]) -> laravel::Result<()> {
    let kept = never
        .iter()
        .map(|status| format!("'{status}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = match connection.driver() {
        Driver::Postgres => format!(
            "INSERT INTO public.tenant_provisioning (id, status) VALUES (1, 'ready') \
             ON CONFLICT (id) DO UPDATE SET status = 'ready', updated_at = now() \
             WHERE public.tenant_provisioning.status NOT IN ({kept})"
        ),
        Driver::MySql | Driver::MariaDb => format!(
            "INSERT INTO tenant_provisioning (id, status) VALUES (1, 'ready') \
             ON DUPLICATE KEY UPDATE \
             updated_at = IF(status IN ({kept}), updated_at, CURRENT_TIMESTAMP), \
             status = IF(status IN ({kept}), status, 'ready')"
        ),
        Driver::Sqlite => format!(
            "INSERT INTO tenant_provisioning (id, status) VALUES (1, 'ready') \
             ON CONFLICT (id) DO UPDATE SET status = 'ready', updated_at = CURRENT_TIMESTAMP \
             WHERE tenant_provisioning.status NOT IN ({kept})"
        ),
    };
    connection
        .query(crate::schemas::sql(connection, &sql))
        .statement()
        .await?;
    let status = connection
        .query(crate::schemas::sql(
            connection,
            select_marker(connection.driver(), Column::Status),
        ))
        .scalar::<String>()
        .await?;
    match status.as_deref() {
        Some(PENDING) => Err(pending_refusal("the database")),
        Some(found) if never.contains(&found) => Err(laravel::Error::msg(
            "another run failed and is dropping the database, so it wasn't made ready",
        )),
        _ => ensure_identity(connection).await,
    }
}

/// [`mark_ready`] for a provisioning run. The run that made the database may have failed since and
/// be dropping it, when this one lost the lock that keeps them apart: it would go with whatever a
/// tenant told it's ready writes.
async fn write_finished(connection: &Connection) -> laravel::Result<()> {
    write_ready(connection, &[PENDING, DROPPING, FAILED]).await
}

/// Fail when `marker` is a pending database's: nothing but a claim continues one.
fn refuse_pending(marker: &Marker, database: &str) -> laravel::Result<()> {
    if marker.readiness == Readiness::Pending {
        return Err(pending_refusal(database));
    }
    Ok(())
}

/// A database whose marker says a deprovision started dropping it.
fn dropping_refusal(key: &TenantKey, database: &str) -> laravel::Error {
    laravel::Error::msg(format!(
        "`{database}`'s marker says a deprovision of tenant `{key}` started dropping it, so it \
         isn't continued: run the deprovision again (`Tenants::deprovision`, or \
         `tenants:drop-database --tenant={key} --force`) to finish it, then provision the tenant"
    ))
}

/// A database whose marker says the run that made it failed.
fn failed_refusal(key: &TenantKey, database: &str) -> laravel::Error {
    laravel::Error::msg(format!(
        "`{database}`'s marker says the run that made it for tenant `{key}` failed, so it isn't \
         continued: `tenants:create-database --migrate --tenant={key}` drops it and makes it anew"
    ))
}

fn pending_refusal(database: &str) -> laravel::Error {
    TenancyError::PendingDatabases {
        reason: format!(
            "{database}'s marker says `pending`: it's a pending database, made for a tenant not \
             yet chosen, and is never marked ready or continued; only a claim \
             (`Tenants::provision_from_pending`) turns one into a tenant's"
        ),
    }
    .into_error()
}

/// Create the marker of a pending database: `pending`, with `identity`, the one its central row
/// records.
pub(crate) async fn write_pending_marker(
    connection: &Connection,
    identity: &str,
) -> laravel::Result<()> {
    create_table(connection).await?;
    let sql = if connection.driver() == Driver::Postgres {
        "INSERT INTO public.tenant_provisioning (id, status, identity) VALUES (1, 'pending', $1)"
    } else {
        "INSERT INTO tenant_provisioning (id, status, identity) VALUES (1, 'pending', ?)"
    };
    let inserted = connection
        .query(crate::schemas::sql(connection, sql))
        .bind(identity)
        .statement()
        .await;
    accept_own_marker(connection, inserted, &Readiness::Pending, identity).await
}

/// Turn a pending database's marker into a tenant's: `provisioning`, with `identity`, only if it
/// still says `pending` with exactly `pending_identity` (compared by bytes). Returns whether it
/// says so now: the framework repeats an update whose reply was lost, and the second run no
/// longer finds `pending`, but `identity` is random and only this claim writes it.
pub(crate) async fn claim_marker(
    connection: &Connection,
    pending_identity: &str,
    identity: &str,
) -> laravel::Result<bool> {
    let sql = if connection.driver() == Driver::Postgres {
        "UPDATE public.tenant_provisioning SET status = 'provisioning', identity = $1 \
         WHERE id = 1 AND status = 'pending' AND identity COLLATE \"C\" = $2"
    } else {
        "UPDATE tenant_provisioning SET status = 'provisioning', identity = ? \
         WHERE id = 1 AND status = 'pending' AND identity = ?"
    };
    let changed = connection
        .query(crate::schemas::sql(connection, sql))
        .bind(identity)
        .bind(pending_identity)
        .update()
        .await?;
    if changed == 1 {
        return Ok(true);
    }
    let now = Box::pin(marker(connection)).await?;
    Ok(now.readiness == Readiness::Provisioning && now.identity.as_deref() == Some(identity))
}

/// What [`Tenants::provision`](crate::Tenants::provision) did.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ProvisionReport {
    /// The tenant database's name.
    pub database: String,
    /// Whether this call created the database. Always `true` from
    /// [`Tenants::provision`](crate::Tenants::provision); from
    /// [`Tenants::resume_provisioning`](crate::Tenants::resume_provisioning) and the commands,
    /// `false` when it already existed, including when a concurrent call created it first.
    pub created: bool,
    /// The tenant migrations this call ran, in order.
    pub migrated: Vec<&'static str>,
    /// Whether the tenant is marked ready. `false` only when the call didn't migrate.
    pub ready: bool,
    /// The database's identity, from its marker: store it on the tenant's row and return it
    /// from [`Tenant::database_identity`](crate::Tenant::database_identity), so the database is
    /// never mistaken for another made later under the same name. A finder that implements
    /// [`store_database_identity`](crate::resolvers::TenantFinder::store_database_identity) has
    /// already stored it.
    pub identity: Option<String>,
    /// Whether the database came from the pending pool:
    /// [`Tenants::provision_from_pending`](crate::Tenants::provision_from_pending) sets it, and
    /// leaves it `false` when it fell back to ordinary provisioning. Always `false` elsewhere.
    pub from_pool: bool,
}

impl std::fmt::Display for ProvisionReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.from_pool {
            write!(f, "claimed a pending database as {}", self.database)?;
        } else if self.created {
            write!(f, "created database {}", self.database)?;
        } else {
            write!(f, "database {} exists", self.database)?;
        }
        if self.ready {
            if self.migrated.is_empty() {
                f.write_str("; nothing to migrate")
            } else {
                write!(f, "; migrated {}", self.migrated.join(", "))
            }
        } else {
            f.write_str("; not migrated, so not ready")
        }
    }
}

/// What [`Tenants::deprovision`](crate::Tenants::deprovision) did.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct DeprovisionReport {
    /// The tenant database's name.
    pub database: String,
    /// Whether this call dropped it. `false` when it didn't exist.
    pub dropped: bool,
    /// The disks whose tenant directory this call deleted:
    /// [`TenancyConfig::delete_storage_on_deprovision`](crate::TenancyConfig::delete_storage_on_deprovision).
    pub deleted_storage: Vec<String>,
    /// With [per-tenant MySQL users](crate::tenant_users) or
    /// [PostgreSQL roles](crate::postgres_roles): why the tenant's account (or roles) couldn't
    /// be dropped, when the database was. The account and its credentials row are left, and
    /// `tenants:doctor` lists them; deprovisioning again drops them. `None` when there was
    /// nothing to drop or it was dropped.
    pub mysql_user_left: Option<String>,
}

impl std::fmt::Display for DeprovisionReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.dropped {
            write!(f, "dropped database {}", self.database)?;
        } else {
            write!(f, "database {} doesn't exist", self.database)?;
        }
        if !self.deleted_storage.is_empty() {
            write!(
                f,
                "; deleted its files on {}",
                self.deleted_storage.join(", ")
            )?;
        }
        if let Some(reason) = &self.mysql_user_left {
            write!(
                f,
                "; its database account was NOT dropped ({reason}): `tenants:doctor` lists it, \
                 and deprovisioning again drops it"
            )?;
        }
        Ok(())
    }
}

/// What [`Tenants::resume_provisioning`](crate::Tenants::resume_provisioning) does with a
/// database that is already marked ready.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum IfReady {
    /// Fail with [`TenancyError::AlreadyProvisioned`]: the caller expected a tenant whose
    /// provisioning hadn't finished, and a ready database may belong to someone else.
    Refuse,
    /// Run its pending migrations, as `tenants:migrate` does for known tenants.
    Migrate,
}

/// What a provisioning run does with a database that already exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Existing {
    /// Fail with [`TenancyError::DatabaseExists`]: a new tenant never adopts a database.
    Refuse,
    /// Carry on with it, unless it's already ready and `IfReady::Refuse`.
    Continue(IfReady),
}

/// What a provisioning run does.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Steps {
    /// Create the database when it's missing. Without it, a missing database is an error.
    pub(crate) create: bool,
    /// What to do when the database exists.
    pub(crate) existing: Existing,
    /// Run the tenant migrations and mark the tenant ready.
    pub(crate) migrate: bool,
}

/// Fail unless the application is in database-per-tenant mode.
pub(crate) fn require_database_mode(operation: &'static str) -> laravel::Result<()> {
    let mode = with_config(|config| config.mode)?;
    if mode == Mode::Database {
        Ok(())
    } else {
        Err(TenancyError::RequiresDatabaseMode {
            command: operation,
            mode,
        }
        .into_error())
    }
}

/// Whose database a provisioning run may continue, and where the identity of one it creates is
/// stored. The central side is the authority: a tenant that tracks identities stores a new
/// database's identity on its row before the database exists, and an existing database is its
/// own only when its marker carries that identity.
#[derive(Clone)]
struct Owner {
    key: TenantKey,
    database: String,
    stored: StoredIdentity,
    /// Where to store the identity, if anywhere.
    tenants: Option<Tenants>,
}

impl Owner {
    /// Fail with [`TenancyError::DatabaseIdentityMismatch`] unless an existing database with
    /// marker `was` may be used for this tenant. The marker is the tenant's own and is never a
    /// reason to adopt a database:
    ///
    /// - an untracked tenant may use any database with its name, as before identities existed;
    /// - a tenant with an identity stored may use only a database whose marker carries it;
    /// - a tenant with none stored may use no existing database, whatever its marker says (ready,
    ///   `provisioning`, no identity, or no marker). Only `tenants:record-identity` adopts one.
    fn check(&self, was: &Marker) -> laravel::Result<()> {
        let allowed = match &self.stored {
            StoredIdentity::Untracked => true,
            StoredIdentity::NotStored => false,
            StoredIdentity::Stored(stored) => was.identity.as_deref() == Some(stored.as_str()),
        };
        if allowed {
            Ok(())
        } else {
            Err(TenancyError::DatabaseIdentityMismatch {
                key: self.key.to_string(),
                database: self.database.clone(),
                recorded: matches!(self.stored, StoredIdentity::Stored(_)),
            }
            .into_error())
        }
    }

    /// The identity the tenant was loaded with, as its row should still hold it.
    fn expected(&self) -> Option<&str> {
        match &self.stored {
            StoredIdentity::Stored(stored) => Some(stored),
            _ => None,
        }
    }

    /// Store `identity` on a tracked tenant's row, on the central connection, by
    /// compare-and-set: only if the row still holds what the tenant was loaded with. Fails
    /// with [`TenancyError::IdentityConflict`] when another run changed it first.
    async fn store(&self, identity: &str) -> laravel::Result<()> {
        match &self.tenants {
            Some(tenants) if self.stored.is_tracked() => {
                tenants
                    .swap_identity(&self.key, self.expected(), Some(identity.to_owned()))
                    .await
            }
            _ => Ok(()),
        }
    }

    /// Check that a tracked tenant's row still holds `identity`, the one this run stored.
    async fn verify(&self, identity: &str) -> laravel::Result<()> {
        match &self.tenants {
            Some(tenants) if self.stored.is_tracked() => {
                tenants.verify_identity(&self.key, Some(identity)).await
            }
            _ => Ok(()),
        }
    }

    /// Whether this run made the database, which didn't exist just before and does now, when the
    /// server's answer to creating it was lost. The row holds `identity` since before the create,
    /// by compare-and-set, so no other run for this tenant got that far; and a database with a
    /// marker is something else's.
    async fn made(&self, identity: &str) -> bool {
        if self.tenants.is_none()
            || !self.stored.is_tracked()
            || self.verify(identity).await.is_err()
        {
            return false;
        }
        self.unmarked().await
    }

    /// Whether the database is there with no marker to say whose it is.
    async fn unmarked(&self) -> bool {
        let Ok(connection) = crate::connections::pending_connection(&self.database) else {
            return false;
        };
        let found = Box::pin(marker(&connection)).await;
        connection.close().await;
        found.is_ok_and(|found| {
            found.readiness == Readiness::Unprovisioned && found.identity.is_none()
        })
    }

    /// Put back what the row stored before this run, which stored `wrote`: by compare-and-set,
    /// so a row another run has changed since is left alone.
    async fn restore(&self, wrote: &str) -> laravel::Result<()> {
        match &self.tenants {
            Some(tenants) if self.stored.is_tracked() => {
                tenants
                    .restore_identity(&self.key, wrote, self.expected().map(str::to_owned))
                    .await
            }
            _ => Ok(()),
        }
    }
}

/// Fail when tenant `key`, which has an identity stored and nothing under `database` where it says,
/// has a schema of that name where it says it has a database, or the other way round: its
/// `isolation` changed and its data didn't move, so a new one would be served empty and the old one
/// forgotten.
async fn refuse_other_form(key: &TenantKey, database: &str) -> laravel::Result<()> {
    let config = with_config(Clone::clone)?;
    if crate::driver::tenant_driver(&config)? != Driver::Postgres {
        return Ok(());
    }
    let schema = crate::placement::in_schema();
    let found = crate::placement::in_other_form(Box::pin(async {
        AnyDatabaseManager::from_config()?.exists(database).await
    }))
    .await;
    if !matches!(found, Some(Ok(true))) {
        return found.map_or(Ok(()), |found| found.map(|_| ()));
    }
    let (says, has) = if schema {
        ("a schema", "a database")
    } else {
        ("a database", "a schema")
    };
    Err(laravel::Error::msg(format!(
        "tenant `{key}` says it has {says}, and what's there is {has} named {database}: changing \
         `Tenant::isolation` moves nothing. Set it back, or move the data and drop the old one. \
         Nothing was changed"
    )))
}

/// Fail with [`TenancyError::DatabaseIdentityMismatch`] when `database` can be seen not to be the
/// tenant `key`'s, whose row stores `stored`: before its account is granted it. A tenant at the
/// default place with no identity stored yet passes, as one from before identities does.
pub(crate) async fn require_own(
    key: &TenantKey,
    database: &str,
    stored: &StoredIdentity,
) -> laravel::Result<()> {
    let unknown = matches!(stored, StoredIdentity::NotStored) && !crate::placement::is_chosen();
    if !stored.is_tracked() || unknown {
        return Ok(());
    }
    let owner = Owner {
        key: key.clone(),
        database: database.to_owned(),
        stored: stored.clone(),
        tenants: None,
    };
    let connection = crate::connections::pending_connection(database)?;
    let found = Box::pin(marker(&connection)).await;
    connection.close().await;
    owner.check(&found?)
}

/// Create `database` as `steps` say, or check it exists. When this call creates it, returns the
/// identity its marker gets, which for a tenant that tracks identities is stored on the tenant's
/// row **before** the database is created: if storing fails, nothing is created.
///
/// The identity is stored by compare-and-set ([`Owner::store`]): of two runs for one tenant that
/// both find no database, only the first to store its identity goes on to create the database;
/// the other fails with [`TenancyError::IdentityConflict`] having created nothing, and a retry
/// continues the first run's database.
///
/// A database that already exists is refused with [`TenancyError::DatabaseExists`] when
/// `steps.existing` is [`Existing::Refuse`], and otherwise left for [`Owner::check`]. One that
/// something else creates first, after this run stored its identity, is refused for a tracked
/// tenant (and the row put back, as it doesn't carry this run's identity); an untracked tenant
/// continues it.
///
/// When the connection is lost during the create and the database exists afterwards, the server
/// doesn't say who made it. For a tracked tenant it was this run ([`Owner::made`]); for an
/// untracked one it's treated as something else's.
///
/// One an earlier run made and failed on, and couldn't drop, is dropped first ([`drop_failed`]).
///
/// Under `lock`, the database's [drop lock](crate::drop_lock): looked at before the identity is
/// stored, which would make a restore's backup another database's, and held by the session that
/// makes the database.
async fn prepare_database(
    (config, manager, lock): (&crate::TenancyConfig, &AnyDatabaseManager, &mut DropLock),
    database: &str,
    steps: Steps,
    owner: &Owner,
) -> laravel::Result<Option<String>> {
    let exists = || {
        TenancyError::DatabaseExists {
            database: database.to_owned(),
        }
        .into_error()
    };
    if manager.exists(database).await? {
        let gone =
            steps.create && Box::pin(drop_failed((config, manager, lock), database, owner)).await?;
        if !gone {
            return if steps.existing == Existing::Refuse {
                Err(exists())
            } else {
                Ok(None)
            };
        }
    }
    if !steps.create {
        return Err(laravel::Error::msg(format!(
            "the database {database} doesn't exist; create it with `tenants:create-database`"
        )));
    }
    if let Some(tenants) = &owner.tenants {
        Box::pin(crate::placement::require_listed(tenants, &owner.key)).await?;
    }
    if owner.expected().is_some() {
        refuse_other_form(&owner.key, database).await?;
    }
    let identity = new_identity();
    lock.check().await?;
    owner.store(&identity).await?;
    match Box::pin(lock.create_new(config, manager)).await {
        Ok(()) => Ok(Some(identity)),
        Err(error) if crate::database::maybe_created(&error) && owner.made(&identity).await => {
            Ok(Some(identity))
        }
        Err(error) => {
            let _ = owner.restore(&identity).await;
            if crate::database::left_open(&error) {
                return Err(error);
            }
            if manager.exists(database).await.unwrap_or(false) {
                // Created by something else: it doesn't carry this run's identity.
                if steps.existing == Existing::Refuse || owner.stored.is_tracked() {
                    Err(
                        if crate::database::maybe_created(&error) && owner.unmarked().await {
                            exists().context(if owner.stored.is_tracked() {
                                // Without its marker nothing shows it's the tenant's (R8-6).
                                format!(
                                    "{error}. It has no marker to say whose it is, so no command \
                                 continues or drops it: check that it's empty, drop it as the \
                                 server's admin account, and provision the tenant `{}` again",
                                    owner.key
                                )
                            } else {
                                format!(
                                    "{error}. If nothing else did, `tenants:create-database \
                                 --migrate --tenant={}` continues it",
                                    owner.key
                                )
                            })
                        } else {
                            exists()
                        },
                    )
                } else {
                    Ok(None)
                }
            } else {
                Err(error)
            }
        }
    }
}

/// Drop `database` when its marker says that the run that made it failed, and it isn't shown to be
/// something else's: no run continues it, and nothing was ever served from it. Returns whether it's
/// gone.
///
/// The tenant's row has its identity only if that run couldn't take it back. Under the drop lock,
/// so that run isn't dropping it now, and one that lost the lock can't any more.
async fn drop_failed(
    (config, manager, lock): (&crate::TenancyConfig, &AnyDatabaseManager, &mut DropLock),
    database: &str,
    owner: &Owner,
) -> laravel::Result<bool> {
    let connection = crate::connections::pending_connection(database)?;
    let found = Box::pin(marker(&connection)).await;
    connection.close().await;
    // One that can't be read is refused by what comes next, as it always was.
    let Ok(found) = found else {
        return Ok(false);
    };
    let ours = match &owner.stored {
        StoredIdentity::Stored(stored) => found.identity.as_deref() == Some(stored.as_str()),
        StoredIdentity::NotStored | StoredIdentity::Untracked => true,
    };
    if found.readiness != Readiness::Failed || !ours {
        return Ok(false);
    }
    // As for a deprovision: the forced drop ends the sessions of the tenant's login roles, which
    // stay for the database this run makes.
    let roles = if crate::postgres_roles::enabled(config) {
        Box::pin(crate::postgres_roles::before_drop(&owner.key)).await?
    } else {
        None
    };
    let shown = Shown {
        identity: found.identity,
        dropping: true,
    };
    let dropped = Box::pin(lock.drop_database(manager, &shown)).await;
    if let Some(roles) = roles {
        Box::pin(roles.finish(false)).await?;
    }
    dropped.map(|()| true)
}

/// [`prepare_database`] under the database's drop lock, which is returned with a database this run
/// made: until that has its marker, it's nobody else's to see. A restore that has just dropped the
/// tenant's database holds the lock until its own is there, and a `tenants:migrate-fresh` that
/// waits for it never finds a database half made.
async fn prepare_locked(
    config: &crate::TenancyConfig,
    database: &str,
    steps: Steps,
    owner: &Owner,
) -> laravel::Result<(Option<String>, Option<DropLock>)> {
    let manager = AnyDatabaseManager::from_config()?;
    let mut lock = DropLock::take(config, &manager, database).await?;
    let under = (config, &manager, &mut lock);
    match Box::pin(prepare_database(under, database, steps, owner)).await {
        Ok(Some(identity)) => Ok((Some(identity), Some(lock))),
        other => {
            lock.release().await;
            other.map(|fresh| (fresh, None))
        }
    }
}

/// The drop lock a run still has, if it has.
fn taken(making: &Mutex<Option<DropLock>>) -> Option<DropLock> {
    making.lock().unwrap_or_else(PoisonError::into_inner).take()
}

/// The first write of a provisioning run, under the tenant's migration lock: the marker of a
/// database this run created (`fresh`, its identity), or the check that an existing one is the
/// tenant's, then its marker as it stands or `provisioning`. Returns whether the tenant wasn't
/// ready when the run started.
///
/// One this run created also gets `maintenance`, and then its drop lock, `making`, is let go: the
/// migrations, which can take minutes, run under the tenant's own.
async fn write_start(
    connection: &Connection,
    fresh: Option<&str>,
    owner: &Owner,
    refuse_ready: bool,
    database: &str,
    maintenance: Option<&crate::maintenance::Maintenance>,
    making: &Mutex<Option<DropLock>>,
) -> laravel::Result<bool> {
    if let Some(identity) = fresh {
        // This run created the database: its marker gets the identity already stored for the
        // tenant, by compare-and-set, so no other run can have replaced it. Checked again.
        write_new_marker(connection, identity).await?;
        owner.verify(identity).await?;
        if let Some(maintenance) = maintenance {
            crate::maintenance::write(connection, maintenance).await?;
        }
        let lock = taken(making);
        if let Some(lock) = lock {
            lock.release().await;
        }
        return Ok(true);
    }
    let was = marker(connection).await?;
    refuse_pending(&was, database)?;
    owner.check(&was)?;
    if was.readiness == Readiness::Dropping {
        return Err(dropping_refusal(&owner.key, database));
    }
    if was.readiness == Readiness::Failed {
        return Err(failed_refusal(&owner.key, database));
    }
    if refuse_ready && was.readiness == Readiness::Ready {
        return Err(TenancyError::AlreadyProvisioned {
            database: database.to_owned(),
        }
        .into_error());
    }
    if was.readiness == Readiness::Ready {
        // Provisioning never makes a ready tenant unready: a ready tenant without a marker (from
        // before 0.1.0-beta.3) gets one that says `ready`.
        create_table(connection).await?;
        write_finished(connection).await?;
        Ok(false)
    } else {
        mark_provisioning(connection).await?;
        Ok(true)
    }
}

/// Before provisioning or deprovisioning `database`: refused when it's protected, or when
/// per-tenant accounts are on and the central lock table is missing.
pub(crate) async fn may_change(
    config: &crate::TenancyConfig,
    database: &str,
) -> laravel::Result<()> {
    Box::pin(crate::protected::refuse(config, database)).await?;
    crate::tenant_lock::require_table(config).await
}

/// Provision `tenant`: see [`Tenants::provision`](crate::Tenants::provision). Dispatches
/// [`TenantProvisioned`](crate::lifecycle::TenantProvisioned) when the run made the tenant ready.
///
/// The future's type is erased, as [`deprovision`]'s is.
pub(crate) fn provision<'a>(
    tenant: &'a TenantEntry,
    steps: Steps,
    operation: &'static str,
    tenants: Option<&'a Tenants>,
) -> std::pin::Pin<Box<dyn Future<Output = laravel::Result<ProvisionReport>> + Send + 'a>> {
    Box::pin(async move {
        let (report, made_ready) =
            provision_keeping(tenant, steps, operation, tenants, None).await?;
        if made_ready {
            announce_provisioned(tenant, &report).await;
        }
        Ok(report)
    })
}

/// [`provision`] without the event: for a pending database's claim, which dispatches it itself
/// once its report says it came from the pool.
pub(crate) async fn provision_quietly(
    tenant: &TenantEntry,
    steps: Steps,
    operation: &'static str,
    tenants: Option<&Tenants>,
) -> laravel::Result<(ProvisionReport, bool)> {
    provision_keeping(tenant, steps, operation, tenants, None).await
}

/// Dispatch [`TenantProvisioned`](crate::lifecycle::TenantProvisioned) for a run that made
/// `tenant` ready. Called after the run: its locks (the migration lock, and the tenant's own in
/// the central lock table) are released and its server scope is left, so a listener can take
/// them and change the tenant's accounts itself. Never fails the run: see `lifecycle`.
pub(crate) async fn announce_provisioned(tenant: &TenantEntry, report: &ProvisionReport) {
    crate::lifecycle::announce(crate::lifecycle::TenantProvisioned {
        tenant: tenant.key().to_string(),
        database: report.database.clone(),
        server: tenant.database_server().map(str::to_owned),
        created: report.created,
        from_pool: report.from_pool,
        migrated: report
            .migrated
            .iter()
            .map(|name| (*name).to_owned())
            .collect(),
        identity: report.identity.clone(),
    })
    .await;
}

/// [`provision`], writing `maintenance` to a database this run creates before it's migrated or
/// marked ready, so a tenant that was down stays down: `tenants:migrate-fresh`. Also returns
/// whether this run made the tenant ready: it wasn't when the run started, and is now.
pub(crate) async fn provision_keeping(
    tenant: &TenantEntry,
    steps: Steps,
    operation: &'static str,
    tenants: Option<&Tenants>,
    maintenance: Option<crate::maintenance::Maintenance>,
) -> laravel::Result<(ProvisionReport, bool)> {
    require_database_mode(operation)?;
    with_config(|config| require_identity(config, tenant.key(), tenant.database_identity()))??;
    Box::pin(crate::placement::scoped(
        tenant.placement(),
        Box::pin(provision_keeping_in(tenant, steps, tenants, maintenance)),
    ))
    .await?
}

/// [`provision_keeping`] inside the tenant's server.
async fn provision_keeping_in(
    tenant: &TenantEntry,
    steps: Steps,
    tenants: Option<&Tenants>,
    maintenance: Option<crate::maintenance::Maintenance>,
) -> laravel::Result<(ProvisionReport, bool)> {
    let config = with_config(Clone::clone)?;
    let database = crate::driver::database_name(&config, tenant.key())?;
    Box::pin(may_change(&config, &database)).await?;
    let owner = Owner {
        key: tenant.key().clone(),
        database: database.clone(),
        stored: tenant.database_identity().clone(),
        tenants: tenants.cloned(),
    };
    let (fresh, making) = Box::pin(prepare_locked(&config, &database, steps, &owner)).await?;
    let created = fresh.is_some();
    let (fresh_identity, cleanup) = (fresh.clone(), owner.clone());
    let made = match Box::pin(make_accounts(&config, tenant.key(), &database)).await {
        Ok(made) => made,
        // Nothing has connected to a database this run created yet: it goes, with the identity
        // stored for it.
        Err(error) => {
            let Some(identity) = &fresh else {
                return Err(error);
            };
            let failed = (error, making);
            let created = (identity.as_str(), Made::default());
            return Err(discard_created(&cleanup, &database, created, false, failed).await);
        }
    };
    let roles = crate::postgres_roles::enabled(&config);
    let (granted_key, checked) = (tenant.key().clone(), database.clone());
    let migrations = registered_migrations(steps.migrate).await;
    let ran = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&ran);
    let migrate = steps.migrate;
    let refuse_ready = steps.existing == Existing::Continue(IfReady::Refuse) && !created;
    // The registration this run used, the marker once it carries its identity, and whether the
    // tenant wasn't ready when this run started.
    let registration = Arc::new(Mutex::new((None::<u64>, None::<Marker>, false)));
    let noted = Arc::clone(&registration);
    let making = Arc::new(Mutex::new(making));
    let made_now = Arc::clone(&making);
    let result = tenant
        .run_provisioning(Box::pin(async move {
            noted.lock().unwrap_or_else(PoisonError::into_inner).0 =
                crate::tenancy::current_registration();
            let connection = laravel::db::default_connection()?.outside_transaction();
            let mut lock = Lock::acquire(&connection).await?;
            let outcome = async {
                let unready = write_start(
                    &connection,
                    fresh.as_deref(),
                    &owner,
                    refuse_ready,
                    &checked,
                    maintenance.as_ref(),
                    &made_now,
                )
                .await?;
                noted.lock().unwrap_or_else(PoisonError::into_inner).2 = unready;
                let now = marker(&connection).await?;
                noted.lock().unwrap_or_else(PoisonError::into_inner).1 = Some(now);
                Box::pin(migrate_and_grant(
                    migrations.as_deref(),
                    &connection,
                    &mut lock,
                    roles,
                    &granted_key,
                    &recorded,
                ))
                .await?;
                if migrate {
                    write_finished(&connection).await?;
                }
                Ok::<_, laravel::Error>(())
            }
            .await;
            if let (Err(_), Some(identity)) = (&outcome, &fresh) {
                mark_failed(&connection, lock, identity).await;
                return outcome;
            }
            let released = lock.release().await;
            outcome?;
            released
        }))
        .await;

    let registration =
        std::mem::take(&mut *registration.lock().unwrap_or_else(PoisonError::into_inner));
    let migrated = std::mem::take(&mut *ran.lock().unwrap_or_else(PoisonError::into_inner));
    conclude(
        Concluding {
            tenant,
            config: &config,
            database,
            fresh: fresh_identity,
            owner: cleanup,
            created,
            migrate,
            made,
            registration,
            migrated,
            making: taken(&making),
        },
        result,
    )
    .await
}

/// What a provisioning run knows once its body has run: see [`conclude`].
struct Concluding<'a> {
    tenant: &'a TenantEntry,
    config: &'a crate::TenancyConfig,
    database: String,
    /// The identity of the database this run created, if it created one.
    fresh: Option<String>,
    /// Whose database it is, to put the tenant's row back when it's dropped.
    owner: Owner,
    created: bool,
    migrate: bool,
    made: Made,
    /// The registration the run used, the marker once it carried its identity, and whether the
    /// tenant wasn't ready when the run started.
    registration: (Option<u64>, Option<Marker>, bool),
    migrated: Vec<&'static str>,
    /// The database's drop lock, when the run stopped before it let it go.
    making: Option<DropLock>,
}

/// Settle this process's registration after a provisioning run, and report it: with whether it
/// made the tenant ready. A run that failed drops the accounts it made.
async fn conclude(
    run: Concluding<'_>,
    result: laravel::Result<()>,
) -> laravel::Result<(ProvisionReport, bool)> {
    let connections: Arc<TenantConnections> = laravel::resolve::<TenantConnections>().await?.into();
    let (generation, now, unready) = run.registration;
    let (identity, maintenance) = now.map_or((None, None), |now| (now.identity, now.maintenance));
    match result {
        Ok(()) => {
            if let Some(generation) = generation {
                settled(
                    &connections,
                    run.tenant,
                    run.config,
                    generation,
                    run.migrate,
                    identity.as_ref(),
                    maintenance,
                );
            }
            let report = ProvisionReport {
                database: run.database,
                created: run.created,
                migrated: run.migrated,
                ready: run.migrate,
                identity,
                from_pool: false,
            };
            Ok((report, run.migrate && unready))
        }
        Err(error) => {
            if let Some(generation) = generation {
                forget_run(&connections, run.tenant, run.config, generation);
            }
            // A database this run created goes, once its marker shows it's this run's own, with
            // the identity stored for it: a retry starts afresh rather than continuing a
            // database that failed. When the row no longer holds that identity (another run
            // changed it), the database is no tenant's, and the row is left as it is.
            let lost = matches!(
                error.downcast_ref::<TenancyError>(),
                Some(TenancyError::IdentityConflict { .. })
            );
            if let Some(identity) = &run.fresh {
                let created = (identity.as_str(), run.made);
                let failed = (error, run.making);
                Err(discard_created(&run.owner, &run.database, created, lost, failed).await)
            } else {
                Box::pin(drop_accounts(&run.owner, run.made)).await;
                Err(error)
            }
        }
    }
}

/// After a provisioning run that created `database` (with `identity`) failed with `error`: drop
/// the database, then the accounts it `made`, and, unless the row was `lost` to another run, put
/// back what the tenant's row stored before. Returns the error to report: `error`, saying what was
/// undone, or what remains and how to remove it. `making` is the database's drop lock, if the run
/// still has it.
async fn discard_created(
    owner: &Owner,
    database: &str,
    (identity, made): (&str, Made),
    lost: bool,
    (error, making): (laravel::Error, Option<DropLock>),
) -> laravel::Error {
    let key = &owner.key;
    let dropped = match Box::pin(drop_created(key, database, (identity, made), making)).await {
        Ok(Dropped::Yes) => Ok(()),
        // Another run continued it: it's that run's now, and so is the tenant's row.
        Ok(Dropped::TakenOver) => {
            return error.context(format!(
                "provisioning tenant `{key}` failed; the database `{database}` it created was \
                 taken over by another run before it could be dropped, so it and the tenant's \
                 row were left to that run"
            ));
        }
        Ok(Dropped::Unknown(why)) => {
            return error.context(format!(
                "provisioning tenant `{key}` failed, and whether the database `{database}` it \
                 created is still in use couldn't be told ({why}), so it and the tenant's row \
                 were left as they are. Check its `tenant_provisioning` marker: only if no run \
                 is using it, drop it as the admin account with {}, then clear the identity on \
                 the tenant's row",
                drop_statement(database)
            ));
        }
        Err(drop) => Err(drop),
    };
    let restored = if lost || !owner.stored.is_tracked() {
        Ok(())
    } else {
        owner.restore(identity).await
    };
    let untracked = lost || !owner.stored.is_tracked();
    let context = match (dropped, restored) {
        (Ok(()), Ok(())) => format!(
            "provisioning tenant `{key}` failed, and the database `{database}` it created was \
             dropped{}",
            if untracked {
                ""
            } else {
                " and the identity stored for it removed"
            }
        ),
        (Ok(()), Err(restore)) => format!(
            "provisioning tenant `{key}` failed, and the database `{database}` it created was \
             dropped, but the identity stored for it on the tenant's row COULDN'T BE REMOVED \
             ({restore}); nothing serves it, and the next `tenants:create-database \
             --tenant={key}` replaces it"
        ),
        (Err(drop), restored) => format!(
            "provisioning tenant `{key}` failed, and the database `{database}` it created \
             COULDN'T BE DROPPED ({drop}). It remains, closed to PUBLIC, {}.{} Drop it as the admin account with {}",
            match (&restored, untracked) {
                (_, true) => "and no tenant's row stores its identity".to_owned(),
                (Ok(()), false) => "and the tenant's row no longer stores its identity".to_owned(),
                (Err(restore), false) => format!(
                    "and the tenant's row still stores its identity, which couldn't be removed \
                     ({restore}); the next `tenants:create-database --tenant={key}` replaces it"
                ),
            },
            if lost {
                String::new()
            } else {
                format!(
                    " `tenants:create-database --migrate --tenant={key}` drops it and makes it \
                     anew. Or:"
                )
            },
            drop_statement(database)
        ),
    };
    error.context(context)
}

/// The statement that drops `database` by hand, for the tenant driver.
pub(crate) fn drop_statement(database: &str) -> String {
    if matches!(crate::schemas::home(database), Ok(Some(_))) {
        return format!("DROP SCHEMA \"{database}\" CASCADE;");
    }
    match with_config(crate::driver::tenant_driver) {
        Ok(Ok(Driver::MySql)) => format!("DROP DATABASE `{database}`;"),
        Ok(Ok(Driver::Sqlite)) => {
            "`tenants:drop-database` for the tenant, or by removing its database file".to_owned()
        }
        _ => format!("DROP DATABASE \"{database}\" WITH (FORCE);"),
    }
}

/// Drop `database`, which this provisioning run created and gave `identity`, once its marker
/// shows it's this run's: none yet (the run failed before writing one), or one carrying exactly
/// `identity`. A database that no longer exists is fine. With it go the accounts the run `made`;
/// when another run has the database now, it has the accounts too.
async fn drop_created(
    key: &TenantKey,
    database: &str,
    (identity, made): (&str, Made),
    making: Option<DropLock>,
) -> laravel::Result<Dropped> {
    let config = with_config(Clone::clone)?;
    let manager = AnyDatabaseManager::from_config()?;
    let lock = match making {
        Some(mut making) => Box::pin(making.keep(&config, &manager))
            .await
            .map(|()| making),
        None => Box::pin(DropLock::take(&config, &manager, database)).await,
    };
    let mut lock = match lock {
        Ok(lock) => lock,
        Err(error) => return Ok(Dropped::Unknown(error.to_string())),
    };
    let dropped = async {
        // As for a deprovision: the forced drop ends the sessions of the tenant's login roles.
        let roles = if made.roles {
            match Box::pin(crate::postgres_roles::before_drop(key)).await {
                Ok(roles) => roles,
                // Nothing was looked at yet, so nothing says the database is this run's.
                Err(error) => return Ok(Dropped::Unknown(error.to_string())),
            }
        } else {
            None
        };
        let dropped = Box::pin(drop_created_held(&manager, &mut lock, database, identity)).await;
        let gone = matches!(dropped, Ok(Dropped::Yes));
        let accounts = if let Some(roles) = roles {
            Box::pin(roles.finish(gone)).await
        } else if made.user && gone {
            let removed = Box::pin(crate::tenant_users::drop(key, Some(&manager))).await;
            removed.map(drop)
        } else {
            Ok(())
        };
        if let Err(error) = accounts {
            tracing::error!(
                target: "laravel_rust_tenancy",
                tenant = %key,
                "the account a failed provisioning run made wasn't dropped: {error}"
            );
        }
        dropped
    }
    .await;
    lock.release().await;
    dropped
}

/// [`drop_created`], under the database's drop lock.
async fn drop_created_held(
    manager: &AnyDatabaseManager,
    lock: &mut DropLock,
    database: &str,
    identity: &str,
) -> laravel::Result<Dropped> {
    match manager.exists(database).await {
        Ok(false) => return Ok(Dropped::Yes),
        Ok(true) => {}
        Err(error) => return Ok(Dropped::Unknown(error.to_string())),
    }
    // Checked and marked `failed` under the tenant's migration lock, so a run that continues
    // the database (an untracked tenant, or one whose row holds this identity) either finished
    // first, and the database is left to it, or refuses it from now on. Only a database that
    // shows no run (no marker) or this run's `failed` mark is dropped: `provisioning` with
    // this identity may be another run that continued it after this run's mark failed.
    let checked = async {
        let connection = crate::connections::pending_connection(database)?;
        let marked = async {
            let lock = Lock::acquire(&connection).await?;
            let checked = async {
                let found = Box::pin(marker(&connection)).await?;
                let ours = found.identity.as_deref() == Some(identity);
                let verdict = match found.readiness {
                    Readiness::Unprovisioned => None,
                    Readiness::Dropping | Readiness::Failed if ours => None,
                    Readiness::Provisioning if ours => Some(Dropped::Unknown(
                        "its marker still shows a run in progress, which may be another run \
                         that continued it"
                            .to_owned(),
                    )),
                    _ => Some(Dropped::TakenOver),
                };
                if let Some(verdict) = verdict {
                    return Ok(Ok(verdict));
                }
                write_own_failed(&connection, identity).await?;
                // Read again: it changes nothing that another run has written since.
                let now = Box::pin(marker(&connection)).await?;
                let ours = now.readiness.is_going() && now.identity.as_deref() == Some(identity);
                Ok::<_, laravel::Error>(if ours {
                    Err(Shown {
                        identity: now.identity,
                        dropping: true,
                    })
                } else {
                    Ok(Dropped::TakenOver)
                })
            }
            .await;
            let released = lock.release().await;
            let verdict = checked?;
            released.map(|()| verdict)
        }
        .await;
        connection.close().await;
        marked
    }
    .await;
    match checked {
        Ok(Ok(verdict)) => Ok(verdict),
        Err(error) => Ok(Dropped::Unknown(error.to_string())),
        // Marked `failed`: from here no run continues it, and a failed drop is reported as
        // what remains.
        Ok(Err(shown)) => Box::pin(lock.drop_database(manager, &shown))
            .await
            .map(|()| Dropped::Yes),
    }
}

/// What [`drop_created`] did.
enum Dropped {
    Yes,
    /// Another run continued the database (its marker shows that run's progress): left alone.
    TakenOver,
    /// Its marker couldn't be checked, or shows a run that may not be this one: left alone,
    /// with why.
    Unknown(String),
}

/// Which accounts [`make_accounts`] made: a MySQL user, PostgreSQL roles.
#[derive(Clone, Copy, Default)]
struct Made {
    user: bool,
    roles: bool,
}

/// The tenant's own MySQL user, or PostgreSQL roles, before anything connects to its database
/// as the tenant. Each is made only where it's missing.
async fn make_accounts(
    config: &crate::TenancyConfig,
    key: &TenantKey,
    database: &str,
) -> laravel::Result<Made> {
    let user =
        uses_mysql_users(config)? && Box::pin(crate::tenant_users::create(key, database)).await?;
    let roles = crate::postgres_roles::enabled(config)
        && Box::pin(crate::postgres_roles::create(key, database)).await?;
    Ok(Made { user, roles })
}

/// Drop the accounts a run made for a database that isn't the tenant's, such as an orphan, which
/// it was then refused. An account for the tenant's own database stays, though the run failed:
/// another run that continued the database may have finished it, and be served with that account.
async fn drop_accounts(owner: &Owner, made: Made) {
    if !(made.user || made.roles) {
        return;
    }
    let refused = async {
        let connection = crate::connections::pending_connection(&owner.database)?;
        let found = Box::pin(marker(&connection)).await;
        connection.close().await;
        let found = found?;
        if found.readiness == Readiness::Pending {
            return Ok(true);
        }
        // The row may have been given this database's identity since it was read.
        let theirs = match &found.identity {
            Some(identity) if owner.stored.is_tracked() => owner.verify(identity).await.is_ok(),
            _ => false,
        };
        Ok::<_, laravel::Error>(!theirs && owner.check(&found).is_err())
    }
    .await;
    if !refused.unwrap_or(false) {
        return;
    }
    let key = &owner.key;
    if made.user {
        let _ = Box::pin(crate::tenant_users::drop(key, None)).await;
    }
    if made.roles {
        let _ = Box::pin(crate::postgres_roles::drop(key)).await;
    }
}

/// The registered tenant migrations, when the run migrates.
/// Run `migrations`' pending ones on `connection`, if there are any to run, then with
/// per-tenant PostgreSQL roles grant what they made to the tenant's role before it's ready (the
/// marker read-only to it). A run that fails, with roles, takes `EXECUTE` away from what the
/// migrations before the failing one made unless the sweep would grant it, since the sweep that
/// would check them doesn't run.
async fn migrate_and_grant(
    migrations: Option<&TenantMigrations>,
    connection: &Connection,
    lock: &mut Lock,
    roles: bool,
    key: &TenantKey,
    ran: &Mutex<Vec<&'static str>>,
) -> laravel::Result<()> {
    let database = &with_config(|config| crate::driver::database_name(config, key))??;
    let applied = match migrations {
        None => Vec::new(),
        Some(migrations) => match migrations.run_pending(connection, lock, &mut |_| {}).await {
            Ok(applied) => applied,
            Err(error) if roles => {
                return Err(
                    match Box::pin(crate::postgres_roles::deny_after_failure(key, database)).await {
                        Ok(()) => error,
                        Err(denied) => error.context(format!(
                            "and EXECUTE on its routines COULDN'T BE REVOKED from PUBLIC and the \
                             tenant's role ({denied}); run `tenants:db-users --tenant={key}`"
                        )),
                    },
                );
            }
            Err(error) => return Err(error),
        },
    };
    ran.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .extend(applied);
    if roles {
        Box::pin(crate::postgres_roles::grant(key, database)).await?;
    }
    Ok(())
}

async fn registered_migrations(migrate: bool) -> Option<Arc<TenantMigrations>> {
    if migrate {
        laravel::resolve::<TenantMigrations>()
            .await
            .ok()
            .map(Arc::<TenantMigrations>::from)
    } else {
        None
    }
}

/// After a provisioning run that succeeded: [`finished`] when it made the tenant ready;
/// otherwise its admin registration (per-tenant PostgreSQL roles) is forgotten, as no request
/// would use it.
fn settled(
    connections: &TenantConnections,
    tenant: &TenantEntry,
    config: &crate::TenancyConfig,
    generation: u64,
    ready: bool,
    identity: Option<&String>,
    maintenance: Option<crate::maintenance::Maintenance>,
) {
    if ready {
        finished(
            connections,
            tenant,
            config,
            generation,
            identity,
            maintenance,
        );
    } else if crate::postgres_roles::enabled(config) {
        forget_run(connections, tenant, config, generation);
    }
}

/// After a provisioning run that made the tenant ready: this process's registration may serve
/// requests, with the marker's identity and maintenance. An admin registration (per-tenant
/// PostgreSQL roles) never serves requests: it's forgotten, and requests register the tenant's
/// own role.
fn finished(
    connections: &TenantConnections,
    tenant: &TenantEntry,
    config: &crate::TenancyConfig,
    generation: u64,
    identity: Option<&String>,
    maintenance: Option<crate::maintenance::Maintenance>,
) {
    let name = tenant.connection_name();
    let registered = crate::connections::registered_name(
        name,
        config,
        crate::connections::Purpose::Provisioning,
    );
    if registered == name {
        connections.mark_ready(name, generation, identity.cloned(), maintenance);
    } else {
        connections.forget_unready(&registered, generation);
    }
}

/// After a provisioning run that didn't make the tenant ready, or a command that only ran on its
/// database: forget the registration it made, if it never became ready and nothing else uses it,
/// so requests register the tenant afresh.
fn forget_run(
    connections: &TenantConnections,
    tenant: &TenantEntry,
    config: &crate::TenancyConfig,
    generation: u64,
) {
    let registered = crate::connections::registered_name(
        tenant.connection_name(),
        config,
        crate::connections::Purpose::Provisioning,
    );
    connections.forget_unready(&registered, generation);
}

/// Whether tenants get their own MySQL user: the setting is on and tenants are on MySQL.
pub(crate) fn uses_mysql_users(config: &crate::TenancyConfig) -> laravel::Result<bool> {
    Ok(crate::tenant_users::enabled(config)
        && crate::driver::tenant_driver(config)? == Driver::MySql)
}

/// `tenants:mark-ready` for one tenant: mark its existing database ready, with an identity,
/// after checking that every registered tenant migration is recorded as applied. Returns what
/// it did.
pub(crate) async fn mark_existing_ready(tenant: &TenantEntry) -> laravel::Result<String> {
    require_database_mode("tenants:mark-ready")?;
    Box::pin(crate::placement::scoped(
        tenant.placement(),
        Box::pin(mark_existing_ready_in(tenant)),
    ))
    .await?
}

/// [`mark_existing_ready`] inside the tenant's server.
async fn mark_existing_ready_in(tenant: &TenantEntry) -> laravel::Result<String> {
    let config = with_config(Clone::clone)?;
    let database = crate::driver::database_name(&config, tenant.key())?;
    Box::pin(crate::protected::refuse(&config, &database)).await?;
    if !AnyDatabaseManager::from_config()?.exists(&database).await? {
        return Err(laravel::Error::msg(format!(
            "the database {database} doesn't exist"
        )));
    }
    let migrations = laravel::resolve::<TenantMigrations>()
        .await
        .ok()
        .map(Arc::<TenantMigrations>::from);
    let registration = Arc::new(Mutex::new((None::<u64>, None::<Marker>)));
    let noted = Arc::clone(&registration);
    let owner = Owner {
        key: tenant.key().clone(),
        database: database.clone(),
        stored: tenant.database_identity().clone(),
        tenants: None,
    };
    let result = tenant
        .run_provisioning(Box::pin(async move {
            noted.lock().unwrap_or_else(PoisonError::into_inner).0 =
                crate::tenancy::current_registration();
            let connection = laravel::db::default_connection()?.outside_transaction();
            let lock = Lock::acquire(&connection).await?;
            let outcome = async {
                let was = marker(&connection).await?;
                refuse_pending(&was, &owner.database)?;
                owner.check(&was)?;
                if let Some(migrations) = &migrations {
                    let pending: Vec<_> = migrations
                        .status(&connection)
                        .await?
                        .into_iter()
                        .filter(|status| status.batch.is_none() || status.partially_applied)
                        .map(|status| status.name)
                        .collect();
                    if !pending.is_empty() {
                        return Err(laravel::Error::msg(format!(
                            "not marked ready: {} not applied; run `tenants:migrate`",
                            pending.join(", ")
                        )));
                    }
                }
                mark_ready(&connection).await?;
                let now = marker(&connection).await?;
                noted.lock().unwrap_or_else(PoisonError::into_inner).1 = Some(now);
                Ok::<_, laravel::Error>(())
            }
            .await;
            let released = lock.release().await;
            outcome?;
            released
        }))
        .await;
    let connections: Arc<TenantConnections> = laravel::resolve::<TenantConnections>().await?.into();
    let (generation, now) =
        std::mem::take(&mut *registration.lock().unwrap_or_else(PoisonError::into_inner));
    match (result, generation) {
        (Ok(()), Some(generation)) => {
            let (identity, maintenance) =
                now.map_or((None, None), |now| (now.identity, now.maintenance));
            finished(
                &connections,
                tenant,
                &config,
                generation,
                identity.as_ref(),
                maintenance,
            );
            Ok(format!("marked {database} ready"))
        }
        (Ok(()), None) => Ok(format!("marked {database} ready")),
        (Err(error), generation) => {
            if let Some(generation) = generation {
                forget_run(&connections, tenant, &config, generation);
            }
            Err(error)
        }
    }
}

/// Run `work` on `tenant`'s existing database, outside its request checks (it may be not ready
/// or in maintenance), after checking the database is the tenant's own ([`Owner::check`]).
/// Forgets the not-ready registration the run made, so requests register the tenant afresh.
pub(crate) async fn with_tenant_database<F>(
    tenant: &TenantEntry,
    operation: &'static str,
    work: F,
) -> laravel::Result<()>
where
    F: FnOnce(
            Connection,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = laravel::Result<()>> + Send>>
        + Send
        + 'static,
{
    require_database_mode(operation)?;
    Box::pin(crate::placement::scoped(
        tenant.placement(),
        Box::pin(with_tenant_database_in(tenant, work)),
    ))
    .await?
}

/// The maintenance state in `tenant`'s own `database`, for a command about to drop it: also in
/// one whose marker says `dropping` or `failed`, which a drop that failed leaves, so the command can
/// be run again. No tenant scope opens that one, so it's read as the template's account.
pub(crate) async fn maintenance_before_drop(
    tenant: &TenantEntry,
    database: &str,
    operation: &'static str,
) -> laravel::Result<Option<crate::maintenance::Maintenance>> {
    let connection = crate::connections::pending_connection(database)?;
    let read = async {
        if !Box::pin(marker(&connection)).await?.readiness.is_going() {
            return Ok(None);
        }
        let stored = Some(tenant.database_identity());
        Box::pin(check_droppable(tenant.key(), database, stored, operation)).await?;
        crate::maintenance::read(&connection).await.map(Some)
    }
    .await;
    connection.close().await;
    if let Some(maintenance) = read? {
        return Ok(maintenance);
    }
    let found = Arc::new(Mutex::new(None));
    let noted = Arc::clone(&found);
    with_tenant_database(tenant, operation, move |connection| {
        Box::pin(async move {
            let maintenance = crate::maintenance::read(&connection).await?;
            *noted.lock().unwrap_or_else(PoisonError::into_inner) = maintenance;
            Ok(())
        })
    })
    .await?;
    let maintenance = found.lock().unwrap_or_else(PoisonError::into_inner).take();
    Ok(maintenance)
}

/// [`with_tenant_database`] inside the tenant's server.
async fn with_tenant_database_in<F>(tenant: &TenantEntry, work: F) -> laravel::Result<()>
where
    F: FnOnce(
            Connection,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = laravel::Result<()>> + Send>>
        + Send
        + 'static,
{
    let config = with_config(Clone::clone)?;
    let database = crate::driver::database_name(&config, tenant.key())?;
    Box::pin(crate::protected::refuse(&config, &database)).await?;
    if !AnyDatabaseManager::from_config()?.exists(&database).await? {
        return Err(laravel::Error::msg(format!(
            "the database {database} doesn't exist"
        )));
    }
    let owner = Owner {
        key: tenant.key().clone(),
        database,
        stored: tenant.database_identity().clone(),
        tenants: None,
    };
    let registration = Arc::new(Mutex::new(None::<u64>));
    let noted = Arc::clone(&registration);
    let result = tenant
        .run_provisioning(Box::pin(async move {
            *noted.lock().unwrap_or_else(PoisonError::into_inner) =
                crate::tenancy::current_registration();
            let connection = laravel::db::default_connection()?.outside_transaction();
            owner.check(&marker(&connection).await?)?;
            work(connection).await
        }))
        .await;
    let generation = registration
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    if let Some(generation) = generation {
        let connections: Arc<TenantConnections> =
            laravel::resolve::<TenantConnections>().await?.into();
        forget_run(&connections, tenant, &config, generation);
    }
    result
}

/// `tenants:record-identity` for one tenant: the one path that **adopts** an existing database
/// for a tenant with no identity stored, because an operator named the tenant. The database must
/// be ready (its marker says so, or it's a PostgreSQL tenant from before 0.1.0-beta.3 whose
/// migrations are all applied). A marker without an identity gets one first. A tenant with an
/// identity stored is only checked. Returns what it did.
///
/// With `dry_run` it writes nothing, not the marker and not the row, and says what it would do.
pub(crate) async fn record_identity(
    tenant: &TenantEntry,
    tenants: &Tenants,
    dry_run: bool,
) -> laravel::Result<String> {
    require_database_mode("tenants:record-identity")?;
    Box::pin(crate::placement::scoped(
        tenant.placement(),
        Box::pin(record_identity_in(tenant, tenants, dry_run)),
    ))
    .await?
}

/// [`record_identity`] inside the tenant's server.
async fn record_identity_in(
    tenant: &TenantEntry,
    tenants: &Tenants,
    dry_run: bool,
) -> laravel::Result<String> {
    let config = with_config(Clone::clone)?;
    let database = crate::driver::database_name(&config, tenant.key())?;
    let stored = tenant.database_identity().clone();
    let would = |done: &str, planned: &str| {
        if dry_run {
            planned.to_owned()
        } else {
            done.to_owned()
        }
    };
    if !stored.is_tracked() {
        return Ok(would(
            "the tenant doesn't track database identities; nothing recorded",
            "would do nothing: the tenant doesn't track database identities",
        ));
    }
    Box::pin(crate::protected::refuse(&config, &database)).await?;
    if !AnyDatabaseManager::from_config()?.exists(&database).await? {
        return Err(laravel::Error::msg(format!(
            "the database {database} doesn't exist; nothing to record"
        )));
    }
    let found = Arc::new(Mutex::new((None::<u64>, None::<Adoption>)));
    let noted = Arc::clone(&found);
    let owner = Owner {
        key: tenant.key().clone(),
        database: database.clone(),
        stored: stored.clone(),
        tenants: None,
    };
    let named = database.clone();
    let result = tenant
        .run_provisioning(Box::pin(async move {
            noted.lock().unwrap_or_else(PoisonError::into_inner).0 =
                crate::tenancy::current_registration();
            let connection = laravel::db::default_connection()?.outside_transaction();
            let lock = Lock::acquire(&connection).await?;
            let outcome = adoption(&connection, &owner, &stored, &named, dry_run).await;
            let released = lock.release().await;
            let adopted = outcome?;
            released?;
            noted.lock().unwrap_or_else(PoisonError::into_inner).1 = Some(adopted);
            Ok(())
        }))
        .await;
    let (generation, adopted) =
        std::mem::take(&mut *found.lock().unwrap_or_else(PoisonError::into_inner));
    // Not provisioning: drop the not-ready registration the run made, so requests register the
    // tenant afresh with its identity.
    if let Some(generation) = generation {
        let connections: Arc<TenantConnections> =
            laravel::resolve::<TenantConnections>().await?.into();
        forget_run(&connections, tenant, &config, generation);
    }
    result?;
    let adopted = adopted.ok_or_else(|| laravel::Error::msg("the marker wasn't read"))?;
    match adopted {
        Adoption::AlreadyRecorded => Ok(would(
            &format!(
                "{database}'s identity is already recorded, and its marker carries it; nothing changed"
            ),
            &format!(
                "would do nothing: {database}'s identity is already recorded, and its marker carries it"
            ),
        )),
        Adoption::Existing(identity) => {
            if dry_run {
                return Ok(format!(
                    "would record the identity {database}'s marker already carries"
                ));
            }
            tenants
                .swap_identity(tenant.key(), None, Some(identity))
                .await?;
            Ok(format!(
                "recorded the identity {database}'s marker already carried"
            ))
        }
        Adoption::New(reason, None) => Ok(new_identity_message(&database, &reason, true)),
        Adoption::New(reason, Some(identity)) => {
            tenants
                .swap_identity(tenant.key(), None, Some(identity))
                .await?;
            Ok(new_identity_message(&database, &reason, false))
        }
    }
}

/// What `tenants:record-identity` says when `database` is given a new identity.
fn new_identity_message(database: &str, reason: &NewIdentity, dry_run: bool) -> String {
    let why = match reason {
        NewIdentity::MarkerWithout => "its marker is ready but has no identity",
        NewIdentity::NoMarker => {
            "it has no marker, and every tenant migration is recorded as applied"
        }
    };
    let done = if dry_run {
        "would write a new identity to"
    } else {
        "wrote a new identity to"
    };
    let recorded = if dry_run { "record it" } else { "recorded it" };
    format!(
        "{done} {database}'s marker and {recorded}: {why} (expected once, for a database from \
         before 0.1.0-beta.4; at any other time, check the database is this tenant's before \
         adopting it)"
    )
}

/// For `tenants:record-identity`, on the tenant's database under its migration lock: what its
/// marker means for the tenant's row, writing a new identity to the marker unless `dry_run`.
async fn adoption(
    connection: &Connection,
    owner: &Owner,
    stored: &StoredIdentity,
    named: &str,
    dry_run: bool,
) -> laravel::Result<Adoption> {
    let was = marker(connection).await?;
    if *stored != StoredIdentity::NotStored {
        return owner.check(&was).map(|()| Adoption::AlreadyRecorded);
    }
    if was.readiness != Readiness::Ready {
        return Err(laravel::Error::msg(format!(
            "{named} isn't ready, so it isn't adopted. If it's this tenant's own \
             unfinished provisioning, drop it by hand as the server's admin account (a tenant \
             with no identity stored can't show it's its own, so `tenants:drop-database` \
             refuses it) and provision the tenant again"
        )));
    }
    if let Some(identity) = was.identity {
        return Ok(Adoption::Existing(identity));
    }
    // No identity this package could have made. Refuse a marker that carries something else,
    // the empty string included; give one that carries nothing (NULL, or no column) a new one.
    let driver = connection.driver();
    let has_marker = table_exists(connection, driver, marker_table(driver)).await?;
    if has_marker && has_column(connection, "identity").await? {
        let raw = connection
            .query(crate::schemas::sql(
                connection,
                select_marker(driver, Column::Identity),
            ))
            .scalar::<Option<String>>()
            .await?
            .flatten();
        if raw.is_some() {
            return Err(laravel::Error::msg(format!(
                "{named}'s marker carries something that isn't an identity; \
                 inspect it before adopting the database"
            )));
        }
    }
    let reason = if has_marker {
        NewIdentity::MarkerWithout
    } else {
        NewIdentity::NoMarker
    };
    if dry_run {
        return Ok(Adoption::New(reason, None));
    }
    mark_ready(connection).await?;
    let identity = marker(connection).await?.identity.ok_or_else(|| {
        laravel::Error::msg(format!(
            "{named}'s marker has no identity after one was written"
        ))
    })?;
    Ok(Adoption::New(reason, Some(identity)))
}

/// What `tenants:record-identity` found in a tenant's database.
enum Adoption {
    /// The row already stores the identity the marker carries.
    AlreadyRecorded,
    /// The marker carries this identity, and the row stores none.
    Existing(String),
    /// The marker carries none, so the database gets a new one (`None` in a dry run).
    New(NewIdentity, Option<String>),
}

/// Why a database is given a new identity.
enum NewIdentity {
    /// Its marker is ready, with no identity.
    MarkerWithout,
    /// It has no marker (a PostgreSQL database from before markers, fully migrated).
    NoMarker,
}

/// Deprovision the tenant `key` with connection `connection`: see
/// [`Tenants::deprovision`](crate::Tenants::deprovision).
///
/// The future's type is erased: applications spawn it, alone or inside a scheduled deletion, and
/// the compiler follows its type only so far (`recursion_limit`).
pub(crate) fn deprovision<'a>(
    key: &'a TenantKey,
    place: &'a crate::placement::Placement,
    connection: &'a str,
    operation: &'static str,
    tenants: Option<&'a Tenants>,
) -> std::pin::Pin<Box<dyn Future<Output = laravel::Result<DeprovisionReport>> + Send + 'a>> {
    Box::pin(deprovision_now(key, place, connection, operation, tenants))
}

async fn deprovision_now(
    key: &TenantKey,
    place: &crate::placement::Placement,
    connection: &str,
    operation: &'static str,
    tenants: Option<&Tenants>,
) -> laravel::Result<DeprovisionReport> {
    // Refused outside database-per-tenant mode before anything is touched.
    require_database_mode(operation)?;
    // The tenant's workflow runs go next, so a failure stops before anything is dropped, and
    // running it again finishes the job.
    Box::pin(crate::workflows::forget_tenant(
        key,
        &format!("the tenant `{key}` was deprovisioned"),
    ))
    .await?;
    let report = drop_database(key, place, connection, operation, tenants, true).await?;
    // After everything (the tenant's lock released, its server scope left), and never failing
    // the run: see `lifecycle`.
    crate::lifecycle::announce(crate::lifecycle::TenantDeprovisioned {
        tenant: key.to_string(),
        database: report.database.clone(),
        server: place.server().map(str::to_owned),
        dropped: report.dropped,
    })
    .await;
    // The copies of synced rows went with the database. When this fails, running it again does it.
    crate::syncing::forget_gone(key).await?;
    Ok(report)
}

/// Fail with [`TenancyError::DatabaseNotOwned`] unless `database`, which exists on the current
/// server, is shown to be tenant `key`'s, before anything destructive or data-reading is done to
/// it. Its marker is read as the template's account, and:
///
/// - a pending database, or one with no marker, is never a tenant's;
/// - with an identity stored (`stored` is `Stored`), the marker must carry exactly it;
/// - a tracked tenant with none stored owns no existing database (`tenants:record-identity`
///   adopts one first);
/// - an untracked tenant, or an orphan with no row (`stored` is `None`), needs a marker that
///   isn't pending: there's no identity to compare.
///
/// A database a deprovision started dropping (marker `dropping`) is no one's to read, back up or
/// restore over: see [`check_droppable`] for the deprovision run again.
///
/// Returns the identity the marker carries, if any.
pub(crate) async fn check_owned(
    key: &TenantKey,
    database: &str,
    stored: Option<&StoredIdentity>,
    operation: &str,
) -> laravel::Result<Option<String>> {
    owned(key, database, stored, operation, false).await
}

/// [`check_owned`] for a deprovision: also a database whose marker says `dropping`, the state a
/// deprovision that stopped after clearing the identity leaves, so running it again finishes the
/// drop. Its marker must still carry the stored identity when one is stored; with none stored,
/// the `dropping` marker is the proof (only a deprovision writes it, after checking the database
/// was the tenant's). So is `failed`, which only the run that made the database writes.
pub(crate) async fn check_droppable(
    key: &TenantKey,
    database: &str,
    stored: Option<&StoredIdentity>,
    operation: &str,
) -> laravel::Result<Option<String>> {
    owned(key, database, stored, operation, true).await
}

async fn owned(
    key: &TenantKey,
    database: &str,
    stored: Option<&StoredIdentity>,
    operation: &str,
    dropping: bool,
) -> laravel::Result<Option<String>> {
    let connection = crate::connections::pending_connection(database)?;
    let found = Box::pin(marker(&connection)).await;
    connection.close().await;
    let found = found?;
    let status = match found.readiness {
        Readiness::Ready => Some("ready"),
        Readiness::Provisioning => Some("provisioning"),
        Readiness::Pending => Some(PENDING),
        Readiness::Dropping => Some(DROPPING),
        Readiness::Failed => Some(FAILED),
        Readiness::Unprovisioned => None,
    };
    let owned = match found.readiness {
        Readiness::Ready | Readiness::Provisioning => match stored {
            Some(StoredIdentity::Stored(stored)) => {
                found.identity.as_deref() == Some(stored.as_str())
            }
            Some(StoredIdentity::NotStored) => false,
            Some(StoredIdentity::Untracked) | None => true,
        },
        Readiness::Dropping | Readiness::Failed if dropping => match stored {
            Some(StoredIdentity::Stored(stored)) => {
                found.identity.as_deref() == Some(stored.as_str())
            }
            Some(StoredIdentity::NotStored | StoredIdentity::Untracked) | None => true,
        },
        Readiness::Dropping | Readiness::Failed | Readiness::Pending | Readiness::Unprovisioned => {
            false
        }
    };
    if owned {
        return Ok(found.identity);
    }
    Err(TenancyError::DatabaseNotOwned {
        key: key.to_string(),
        database: database.to_owned(),
        operation: operation.to_owned(),
        stored: match stored {
            Some(StoredIdentity::Stored(stored)) => Some(stored.clone()),
            _ => None,
        },
        marker: status.map(str::to_owned),
        found: found.identity,
    }
    .into_error())
}

/// Before a deprovision clears the identity: `database`'s marker says `dropping`, under its
/// migration lock, so requests and provisioning refuse it from now on and a deprovision that
/// stops after the identity is cleared can be run again.
///
/// Only the marker that was checked, which carried `identity`, and only while the database's drop
/// lock is held. After that lock is lost another process may remove the tenant and make it again,
/// and its new database would be refused by everything but a second deprovision.
async fn mark_dropping(
    database: &str,
    identity: Option<&str>,
    drops: &mut DropLock,
) -> laravel::Result<()> {
    let connection = crate::connections::pending_connection(database)?;
    let written = async {
        let lock = Lock::acquire(&connection).await?;
        // Now: it may have waited for the migration lock.
        let written = match drops.check().await {
            Ok(()) => write_dropping(&connection, identity, drops).await,
            lost => lost,
        };
        let released = lock.release().await;
        written?;
        released
    }
    .await;
    connection.close().await;
    written
}

/// Write `dropping` to the marker, made if missing, if it still carries `identity`. A `pending`
/// marker is never changed.
///
/// In a transaction: that isn't sent again on another connection, by when the database may be
/// another's, and it's undone when the marker isn't the one that was checked, or `drops` was lost
/// before it. A restore keeps the identity, so that alone can't tell a database restored since.
async fn write_dropping(
    connection: &Connection,
    identity: Option<&str>,
    drops: &mut DropLock,
) -> laravel::Result<()> {
    // A tenant from before markers, or identities, was checked by what else it has.
    create_table(connection).await?;
    add_column_if_missing(connection, "identity", "VARCHAR(64)").await?;
    let sql = match connection.driver() {
        Driver::Postgres => {
            "INSERT INTO public.tenant_provisioning (id, status) VALUES (1, 'dropping') \
             ON CONFLICT (id) DO UPDATE SET status = 'dropping', updated_at = now() \
             WHERE public.tenant_provisioning.status <> 'pending'"
        }
        Driver::MySql | Driver::MariaDb => {
            "INSERT INTO tenant_provisioning (id, status) VALUES (1, 'dropping') \
             ON DUPLICATE KEY UPDATE \
             updated_at = IF(status = 'pending', updated_at, CURRENT_TIMESTAMP), \
             status = IF(status = 'pending', status, 'dropping')"
        }
        Driver::Sqlite => {
            "INSERT INTO tenant_provisioning (id, status) VALUES (1, 'dropping') \
             ON CONFLICT (id) DO UPDATE SET status = 'dropping', updated_at = CURRENT_TIMESTAMP \
             WHERE tenant_provisioning.status <> 'pending'"
        }
    };
    let mut transaction = connection.begin().await?;
    transaction
        .query(crate::schemas::sql(connection, sql))
        .statement()
        .await?;
    let status = transaction
        .query(crate::schemas::sql(
            connection,
            select_marker(connection.driver(), Column::Status),
        ))
        .scalar::<String>()
        .await?;
    // As the check read it: see `marker`.
    let found = transaction
        .query(crate::schemas::sql(
            connection,
            select_marker(connection.driver(), Column::Identity),
        ))
        .scalar::<Option<String>>()
        .await?
        .flatten()
        .filter(|identity| well_formed(identity));
    let problem = if status.as_deref() != Some(DROPPING) {
        "the database's marker didn't take `dropping`, so nothing was cleared or dropped"
    } else if found.as_deref() != identity {
        "the database isn't the one that was checked any more, so nothing was cleared or dropped"
    } else {
        // Now that the transaction is in the database: nobody replaces that under it.
        let Err(lost) = drops.check().await else {
            return transaction.commit().await;
        };
        transaction.rollback().await?;
        return Err(lost);
    };
    transaction.rollback().await?;
    Err(laravel::Error::msg(problem))
}

/// A database this run created with `identity`, and failed: marked `failed` before its
/// migration `lock` goes, so no other run continues it before [`conclude`] drops it.
///
/// Only while it's this run's. Once the lock was lost another run may have continued it, so it's
/// taken again, which waits for that run, and the marker says whether that one finished it.
async fn mark_failed(connection: &Connection, mut lock: Lock, identity: &str) {
    if lock.check(None).await.is_err() {
        // What's left of it first: the new one would wait for it.
        let _ = lock.release().await;
        lock = match Lock::acquire(connection).await {
            Ok(again) => again,
            Err(_) => return,
        };
    }
    let _ = write_own_failed(connection, identity).await;
    let _ = lock.release().await;
}

/// Write `failed` to the marker of a database this run created with `identity`: a marker that
/// carries `identity` and says `provisioning`, or a new one with it when the run failed before
/// writing any. A marker with another identity, or none, is another run's, and one that says
/// `ready` is a tenant's that another run finished: both are left as they are.
async fn write_own_failed(connection: &Connection, identity: &str) -> laravel::Result<()> {
    create_table(connection).await?;
    let sql = match connection.driver() {
        Driver::Postgres => {
            "INSERT INTO public.tenant_provisioning (id, status, identity) \
             VALUES (1, 'failed', $1) \
             ON CONFLICT (id) DO UPDATE SET status = 'failed', updated_at = now() \
             WHERE public.tenant_provisioning.identity COLLATE \"C\" = excluded.identity \
             AND public.tenant_provisioning.status = 'provisioning'"
        }
        Driver::MySql | Driver::MariaDb => {
            "INSERT INTO tenant_provisioning (id, status, identity) VALUES (1, 'failed', ?) \
             ON DUPLICATE KEY UPDATE \
             updated_at = IF(identity = VALUES(identity) AND status = 'provisioning', \
             CURRENT_TIMESTAMP, updated_at), \
             status = IF(identity = VALUES(identity) AND status = 'provisioning', \
             'failed', status)"
        }
        Driver::Sqlite => {
            "INSERT INTO tenant_provisioning (id, status, identity) VALUES (1, 'failed', ?) \
             ON CONFLICT (id) DO UPDATE SET status = 'failed', updated_at = CURRENT_TIMESTAMP \
             WHERE tenant_provisioning.identity = excluded.identity \
             AND tenant_provisioning.status = 'provisioning'"
        }
    };
    connection
        .query(crate::schemas::sql(connection, sql))
        .bind(identity)
        .statement()
        .await?;
    Ok(())
}

/// [`deprovision`] (where `place` says the database is), deleting the tenant's files on the configured disks only when
/// `purge_files`: `tenants:migrate-fresh` recreates the database and keeps the files.
pub(crate) async fn drop_database(
    key: &TenantKey,
    place: &crate::placement::Placement,
    connection: &str,
    operation: &'static str,
    tenants: Option<&Tenants>,
    purge_files: bool,
) -> laravel::Result<DeprovisionReport> {
    require_database_mode(operation)?;
    Box::pin(crate::placement::scoped(
        place,
        Box::pin(drop_database_in(
            key,
            connection,
            operation,
            tenants,
            purge_files,
        )),
    ))
    .await?
}

/// [`drop_database`] on the tenant's server.
async fn drop_database_in(
    key: &TenantKey,
    connection: &str,
    operation: &str,
    tenants: Option<&Tenants>,
    purge_files: bool,
) -> laravel::Result<DeprovisionReport> {
    let config = with_config(Clone::clone)?;
    let database = crate::driver::database_name(&config, key)?;
    Box::pin(may_change(&config, &database)).await?;

    // A claim of the key from the pending pool and this never interleave: the claim stores an
    // identity, then renames a database to the tenant's name, both under this lock.
    let guard = Box::pin(crate::pending::ClaimGuard::take(&config, key)).await?;
    let dropped = async {
        let manager = AnyDatabaseManager::from_config()?;
        // Held from the check that the database may go until it's gone: see `drop_lock`.
        let mut lock = Box::pin(DropLock::take(&config, &manager, &database)).await?;
        let dropped = Box::pin(drop_guarded(
            key,
            &config,
            (&manager, &mut lock),
            database,
            connection,
            (tenants, purge_files),
            operation,
        ))
        .await;
        lock.release().await;
        dropped
    }
    .await;
    if let Some(guard) = guard {
        guard.release().await;
    }
    dropped
}

/// Before anything is dropped: a database under the tenant's name is shown to be its own, then
/// the stored identity is cleared. Returns what was there to drop.
async fn check_and_clear(
    key: &TenantKey,
    database: &str,
    (config, manager, lock): (&crate::TenancyConfig, &AnyDatabaseManager, &mut DropLock),
    operation: &str,
    tenants: Option<&Tenants>,
) -> laravel::Result<Option<Shown>> {
    // What the row holds now. Before anything is cleared or dropped, a database under the name
    // must be shown to be this tenant's: a row changed to name another server must never reach
    // a database of the same name there.
    let stored = match tenants {
        Some(tenants) => Box::pin(tenants.find(key))
            .await?
            .map(|entry| entry.database_identity().clone()),
        None => None,
    };
    let shown = if manager.exists(database).await? {
        let identity = Box::pin(check_droppable(key, database, stored.as_ref(), operation)).await?;
        // The first change, and only once the database is shown to be the tenant's.
        Box::pin(mark_dropping(database, identity.as_deref(), lock)).await?;
        Some(Shown {
            identity,
            dropping: true,
        })
    } else {
        if matches!(stored, Some(StoredIdentity::Stored(_))) {
            refuse_other_form(key, database).await?;
        }
        None
    };

    // Clear the stored identity before anything is dropped: every process refuses the tenant
    // from its next request, and a database provisioned again under the key is never served on
    // the old identity. If it can't be cleared, nothing is dropped.
    if let (Some(tenants), Some(StoredIdentity::Stored(stored))) = (tenants, &stored) {
        // Without the lock another process may have restored the tenant, with the same identity.
        lock.check().await?;
        // By compare-and-set against what the row held: a concurrent change is refused rather
        // than overwritten, and nothing is dropped. And only if the lock is held after it.
        let cleared = Box::pin(clear_identity(tenants, key, stored, config, lock)).await;
        // Whatever that said: it may have been written, and only its answer lost.
        if lock.check().await.is_err() {
            let drops = (config, manager, lock);
            Box::pin(put_back_if_restored(key, database, stored, drops, tenants)).await?;
        }
        // Again, now that it's committed: a request in between loaded the row as it was.
        crate::resolvers::forget(key);
        cleared?;
    }
    Ok(shown)
}

/// Clear tenant `key`'s `stored` identity, in a transaction that's committed only while the drop
/// `lock` is held.
///
/// A statement on its way when its connection is lost can reach the server after another process
/// has restored the tenant. In a transaction it changes nothing by then: nobody commits it. A commit
/// on its way is of a statement that has run, and holds the row until then: [`put_back_if_restored`]
/// waits for it.
///
/// That's so for a finder that writes through the central connection, as a model does. One that
/// writes through another isn't in the transaction.
async fn clear_identity(
    tenants: &Tenants,
    key: &TenantKey,
    stored: &str,
    config: &crate::TenancyConfig,
    lock: &mut DropLock,
) -> laravel::Result<()> {
    let central = laravel::db::connection(&crate::driver::central_connection_name(config))?;
    central
        .transaction(async |_| {
            Box::pin(tenants.swap_identity(key, Some(stored), None)).await?;
            lock.check().await
        })
        .await
}

/// The drop lock was lost around the statement that cleared tenant `key`'s `stored` identity.
/// It may have been committed after another process restored the tenant: a restored database has the same identity, and isn't `dropping`. So the lock is taken again, and
/// such a tenant gets its identity back, and the deprovision fails.
async fn put_back_if_restored(
    key: &TenantKey,
    database: &str,
    stored: &str,
    (config, manager, lock): (&crate::TenancyConfig, &AnyDatabaseManager, &mut DropLock),
    tenants: &Tenants,
) -> laravel::Result<()> {
    let restored = async {
        lock.keep(config, manager).await?;
        if !manager.exists(database).await? {
            return Ok(false);
        }
        let connection = crate::connections::pending_connection(database)?;
        let found = Box::pin(marker(&connection)).await;
        connection.close().await;
        let found = found?;
        let restored = found.identity.as_deref() == Some(stored) && !found.readiness.is_going();
        if restored {
            let identity = Some(stored.to_owned());
            tenants.swap_identity(key, None, identity).await?;
        }
        Ok::<_, laravel::Error>(restored)
    }
    .await;
    match restored {
        Ok(false) => Ok(()),
        Ok(true) => Err(laravel::Error::msg(format!(
            "another process restored tenant `{key}` after this one had lost its lock on dropping \
             the database `{database}`, so the tenant was left as it is"
        ))),
        Err(error) => Err(laravel::Error::msg(format!(
            "this process lost its lock on dropping the database `{database}`, and couldn't tell \
             whether another one restored tenant `{key}` since ({error}). Nothing was dropped, but \
             the tenant's stored identity may have been cleared. To remove the tenant, run this again; if it \
             was restored, run `tenants:record-identity --tenant={key}`"
        ))),
    }
}

/// Before a removed tenant's files are deleted: its drop lock is held, or held again, and nobody
/// has made the tenant anew since its database was dropped.
async fn still_gone(
    config: &crate::TenancyConfig,
    manager: &AnyDatabaseManager,
    lock: &mut DropLock,
    database: &str,
    (key, tenants): (&TenantKey, Option<&Tenants>),
) -> laravel::Result<()> {
    let gone = async {
        lock.keep(config, manager).await?;
        if manager.exists(database).await? {
            return Ok(false);
        }
        let now = match tenants {
            Some(tenants) => Box::pin(tenants.find(key)).await?,
            None => None,
        };
        Ok::<_, laravel::Error>(!matches!(
            now.as_ref().map(TenantEntry::database_identity),
            Some(StoredIdentity::Stored(_))
        ))
    }
    .await;
    let why = match gone {
        Ok(true) => return Ok(()),
        Ok(false) => "another process has made the tenant again since".to_owned(),
        Err(error) => {
            format!("whether another process has made it again couldn't be told: {error}")
        }
    };
    Err(laravel::Error::msg(format!(
        "tenant `{key}`'s database `{database}` is gone, but its files weren't deleted: {why}"
    )))
}

/// [`drop_database_in`], under the claim lock and the database's drop lock.
async fn drop_guarded(
    key: &TenantKey,
    config: &crate::TenancyConfig,
    (manager, lock): (&AnyDatabaseManager, &mut DropLock),
    database: String,
    connection: &str,
    (tenants, purge_files): (Option<&Tenants>, bool),
    operation: &str,
) -> laravel::Result<DeprovisionReport> {
    let connections: Arc<TenantConnections> = laravel::resolve::<TenantConnections>().await?.into();
    let admin = crate::connections::admin_connection_name(connection);
    // Per-tenant PostgreSQL roles: the admin may end their sessions only while it holds their
    // privileges, granted here under the tenant's lock and gone with the roles. Taken before
    // anything is checked or cleared, so a lock that isn't free leaves everything as it was.
    let roles = if crate::postgres_roles::enabled(config) {
        Box::pin(crate::postgres_roles::before_drop(key)).await?
    } else {
        None
    };
    let checked = Box::pin(check_and_clear(
        key,
        &database,
        (config, manager, lock),
        operation,
        tenants,
    ))
    .await;
    let shown = match checked {
        Ok(shown) => shown,
        Err(error) => {
            if let Some(roles) = roles {
                let _ = Box::pin(roles.finish(false)).await;
            }
            return Err(error);
        }
    };

    // Close this process's pools for the tenant first. A request that registers the connection
    // again before the drop is forgotten again after it, so later requests find the database
    // missing and get `TenantNotReady`.
    connections.forget(connection);
    connections.forget(&admin);
    let dropped = async {
        // What its restores left goes too, first: a removed tenant has no next restore to drop it.
        if purge_files {
            Box::pin(crate::backup::drop_copies(config, key, manager, lock)).await?;
        }
        let Some(shown) = shown else {
            return Ok(false);
        };
        if !manager.exists(&database).await? {
            return Ok(false);
        }
        Box::pin(lock.drop_database(manager, &shown)).await?;
        Ok::<_, laravel::Error>(true)
    }
    .await;
    let dropped = match dropped {
        Ok(dropped) => dropped,
        Err(error) => {
            if let Some(roles) = roles {
                let _ = Box::pin(roles.finish(false)).await;
            }
            return Err(error);
        }
    };
    connections.forget(connection);
    connections.forget(&admin);
    // The account and its grants go whether or not its password still decrypts. A failure here
    // is reported, not returned: the database is gone, and the rest still has to happen.
    let mysql_user_left = if uses_mysql_users(config)? {
        match Box::pin(crate::tenant_users::drop(key, Some(manager))).await {
            Ok(_) => None,
            Err(error) => {
                tracing::error!(
                    target: "laravel_rust_tenancy",
                    tenant = %key,
                    "the tenant's MySQL account wasn't dropped: {error}"
                );
                Some(error.to_string())
            }
        }
    } else if crate::postgres_roles::enabled(config) {
        // After the database: its grants went with it, so the roles can be dropped. And any an
        // earlier removal couldn't drop.
        let finished = async {
            if let Some(roles) = roles {
                roles.finish(true).await?;
            }
            crate::postgres_roles::drop_retired(key).await
        };
        match Box::pin(finished).await {
            Ok(_) => None,
            Err(error) => {
                tracing::error!(
                    target: "laravel_rust_tenancy",
                    tenant = %key,
                    "the tenant's PostgreSQL roles weren't dropped: {error}"
                );
                Some(error.to_string())
            }
        }
    } else {
        None
    };
    let deleted_storage = if purge_files {
        // The files are the tenant's by its key alone, so also those of one made again since.
        Box::pin(still_gone(config, manager, lock, &database, (key, tenants))).await?;
        crate::storage::delete_for_deprovision(key).await?
    } else {
        Vec::new()
    };
    Ok(DeprovisionReport {
        database,
        dropped,
        deleted_storage,
        mysql_user_left,
    })
}

/// A queued job that provisions a tenant, for applications that provision after signup.
///
/// It carries only the tenant's key, runs centrally, loads the tenant with the [`Tenants`]
/// service, and calls [`Tenants::resume_provisioning`](crate::Tenants::resume_provisioning) with
/// [`IfReady::Refuse`]. When the tenant's row is gone it **fails for good**, without retries; any
/// other error is retried as the queue is configured. A retry after a partial failure carries
/// on; a database that is already marked ready (one left behind by an earlier tenant with the
/// key) is refused with [`TenancyError::AlreadyProvisioned`], never adopted.
///
/// ```no_run
/// use laravel_rust_tenancy::provisioning::ProvisionTenant;
/// use laravel_rust_tenancy::TenantKey;
///
/// # async fn signup() -> laravel::Result<()> {
/// let key = TenantKey::parse("acme")?;
/// // After inserting the tenant's row:
/// ProvisionTenant::new(&key).dispatch().await?;
/// # Ok(()) }
/// ```
#[derive(Debug, Clone, laravel::queue::Queueable)]
pub struct ProvisionTenant {
    tenant: String,
}

impl ProvisionTenant {
    /// A job that provisions the tenant `key`.
    #[must_use]
    pub fn new(key: &TenantKey) -> Self {
        Self {
            tenant: key.to_string(),
        }
    }

    /// The tenant's key.
    #[must_use]
    pub fn tenant(&self) -> &str {
        &self.tenant
    }
}

#[job(name = "tenancy.provision_tenant")]
impl ProvisionTenant {
    async fn handle(self, tenants: Inject<Tenants>, attempt: &Attempt) -> laravel::Result<()> {
        // Boxed: provisioning's future is large.
        tenancy::central(Box::pin(async {
            let key = match TenantKey::parse(&self.tenant) {
                Ok(key) => key,
                Err(error) => {
                    attempt.fail(error);
                    return Ok(());
                }
            };
            let Some(tenant) = tenants.find(&key).await? else {
                attempt.fail(
                    TenancyError::TenantNotFound
                        .into_error()
                        .context(format!("tenant `{key}` has no row to provision")),
                );
                return Ok(());
            };
            provision(
                &tenant,
                Steps {
                    create: true,
                    existing: Existing::Continue(IfReady::Refuse),
                    migrate: true,
                },
                "ProvisionTenant",
                Some(&tenants),
            )
            .await
            .map(drop)
        }))
        .await
    }
}

#[cfg(test)]
mod identity_tests {
    #[test]
    fn identities_are_well_formed_and_distinct() {
        let made: std::collections::HashSet<String> =
            (0..1000).map(|_| super::new_identity()).collect();
        assert_eq!(made.len(), 1000);
        assert!(made.iter().all(
            |identity| identity.len() == super::IDENTITY_LENGTH && super::well_formed(identity)
        ));
    }
}
