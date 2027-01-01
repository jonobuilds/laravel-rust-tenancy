//! Tenant migrations: a separate migration set that runs in each tenant database.
//!
//! The framework's own migrator isn't public in `laravel-rust` 0.2.0 and runs only the
//! application's single migration set, so the package ships its own. Tenant migrations:
//!
//! - have the framework's signature, `async fn migrate(tx: &mut Transaction<'_>) ->
//!   laravel::Result<()>`;
//! - are registered explicitly with [`TenantMigrations`], never mixed with the application's
//!   central migrations;
//! - run forward only, in name order, each in its own transaction together with its row in the
//!   tenant database's `tenant_migrations` table;
//! - run while holding a per-tenant lock, so concurrent runs against one tenant take turns. On
//!   PostgreSQL it's an advisory lock, or with a role per tenant
//!   ([`tenant_database_users`](crate::TenancyConfig::tenant_database_users)) the
//!   `tenant_migration_lock` table in the tenant's database. On MySQL it's a `GET_LOCK` named
//!   after the database, and on SQLite a `BEGIN IMMEDIATE` transaction on a lock table in a lock
//!   file beside the tenant's file.
//!
//! # MySQL can't roll back schema changes
//!
//! MySQL commits implicitly around `CREATE`, `ALTER` and `DROP`, so a migration that fails after
//! its first schema change leaves that change applied. On MySQL the migrator records a
//! migration as `running` before it starts and `applied` only when it finishes. A migration that
//! failed stays recorded as not applied, and [`TenantMigrations::status`] reports it as
//! [partially applied](MigrationStatus::partially_applied), never as pending or clean. Later runs
//! refuse to go past it with [`TenancyError::PartiallyApplied`]
//! until someone repairs the schema and deletes its row from `tenant_migrations`. On PostgreSQL
//! and SQLite a failed migration rolls back with its record, and the next run retries it.
//!
//! ```
//! use laravel::db::Transaction;
//! use laravel_rust_tenancy::migrations::TenantMigrations;
//! use laravel_rust_tenancy::tenant_migration;
//!
//! mod create_projects {
//!     use laravel::db::Transaction;
//!
//!     pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
//!         tx.query("CREATE TABLE projects (id BIGSERIAL PRIMARY KEY, name TEXT NOT NULL)")
//!             .statement()
//!             .await?;
//!         Ok(())
//!     }
//! }
//!
//! let migrations = TenantMigrations::new()
//!     .add("2026_12_01_000001_create_projects", tenant_migration!(create_projects::migrate));
//!
//! assert_eq!(migrations.names(), ["2026_12_01_000001_create_projects"]);
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::future::Future;
use std::pin::Pin;

use laravel::db::{Connection, Driver, Transaction};

use crate::TenancyError;

/// The future a tenant migration step returns.
pub type MigrationFuture<'a> = Pin<Box<dyn Future<Output = laravel::Result<()>> + Send + 'a>>;

/// A tenant migration step. Build one from an `async fn migrate` with [`tenant_migration!`](crate::tenant_migration).
pub type MigrationFn = for<'a, 'b> fn(&'a mut Transaction<'b>) -> MigrationFuture<'a>;

#[doc(hidden)]
pub type __Transaction<'b> = Transaction<'b>;

/// Turn an `async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()>` into a
/// [`MigrationFn`] for [`TenantMigrations::add`].
///
/// ```
/// use laravel::db::Transaction;
/// use laravel_rust_tenancy::migrations::MigrationFn;
/// use laravel_rust_tenancy::tenant_migration;
///
/// async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
///     Ok(())
/// }
///
/// let step: MigrationFn = tenant_migration!(migrate);
/// ```
#[macro_export]
macro_rules! tenant_migration {
    ($migrate:path) => {{
        fn step<'a, 'b>(
            tx: &'a mut $crate::migrations::__Transaction<'b>,
        ) -> $crate::migrations::MigrationFuture<'a> {
            ::std::boxed::Box::pin($migrate(tx))
        }
        step as $crate::migrations::MigrationFn
    }};
}

/// The table in each tenant database that records which tenant migrations have run.
pub const TABLE: &str = "tenant_migrations";

/// The PostgreSQL advisory lock key the migrator holds in a tenant database. Advisory locks are
/// scoped to their database, so each tenant has its own lock.
pub const LOCK_KEY: i64 = 0x6c61_7261_7465_6e74;

/// The tenant migration set, registered explicitly by name.
///
/// Migrations run in name order, so name them like framework migrations:
/// `2026_12_01_000001_create_projects`.
#[derive(Clone, Default)]
pub struct TenantMigrations {
    migrations: BTreeMap<&'static str, MigrationFn>,
    schema: Option<crate::schema_dump::SchemaDump>,
}

impl fmt::Debug for TenantMigrations {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.migrations.keys()).finish()
    }
}

/// A registered migration and whether it has run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationStatus {
    /// The migration's name.
    pub name: &'static str,
    /// The batch it ran in, or `None` while it's pending or partially applied.
    pub batch: Option<i64>,
    /// Whether it started and didn't finish on a database that can't roll back schema changes
    /// (MySQL), so some of its changes may be applied. Always `false` on PostgreSQL and SQLite.
    pub partially_applied: bool,
}

impl MigrationStatus {
    /// Whether the migration hasn't run yet. A partially applied migration isn't pending.
    ///
    /// ```
    /// use laravel_rust_tenancy::migrations::MigrationStatus;
    ///
    /// let status = MigrationStatus { name: "a", batch: None, partially_applied: false };
    /// assert!(status.is_pending());
    /// ```
    #[must_use]
    pub const fn is_pending(&self) -> bool {
        self.batch.is_none() && !self.partially_applied
    }
}

impl TenantMigrations {
    /// An empty set.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add the migration `name`.
    ///
    /// # Panics
    ///
    /// Panics when `name` is empty or already registered.
    #[must_use]
    #[track_caller]
    pub fn add(mut self, name: &'static str, step: MigrationFn) -> Self {
        assert!(!name.is_empty(), "a tenant migration needs a name");
        assert!(
            self.migrations.insert(name, step).is_none(),
            "tenant migration `{name}` is registered twice"
        );
        self
    }

    /// Start new tenants from `dump`, a file [`tenants:schema-dump`](crate::schema_dump) wrote,
    /// instead of from the first migration: pass the file with `include_str!`.
    ///
    /// A database that no tenant migration has run on loads it, records the migrations it holds,
    /// and then runs the ones it doesn't. Every other database is migrated as always. Migrations
    /// that the dump holds can be taken out of the application once every tenant has them.
    ///
    /// ```
    /// use laravel_rust_tenancy::migrations::TenantMigrations;
    ///
    /// # let dump = "";
    /// // let dump = include_str!("../database/schema/tenant-schema.sql");
    /// let migrations = TenantMigrations::new().with_schema_dump(dump);
    /// ```
    #[must_use]
    pub fn with_schema_dump(mut self, dump: impl Into<std::borrow::Cow<'static, str>>) -> Self {
        self.schema = Some(crate::schema_dump::SchemaDump::new(dump.into()));
        self
    }

    /// The registered names, in the order they run.
    #[must_use]
    pub fn names(&self) -> Vec<&'static str> {
        self.migrations.keys().copied().collect()
    }

    /// Run the pending migrations on `connection` and return the names that ran.
    ///
    /// # Errors
    ///
    /// Returns an error when `connection`'s driver isn't one the package supports, the lock or the
    /// `tenant_migrations` table can't be used, or a migration fails. On PostgreSQL and SQLite a
    /// failed migration is rolled back with its record; on MySQL it's recorded as partially
    /// applied (see the [module documentation](self)). Migrations before it stay applied, and
    /// later ones don't run. [`TenancyError::PartiallyApplied`]
    /// when an earlier run left a migration partially applied.
    pub async fn migrate(&self, connection: &Connection) -> laravel::Result<Vec<&'static str>> {
        self.migrate_with(connection, |_| {}).await
    }

    /// [`migrate`](Self::migrate), calling `starting` with each migration's name before it runs.
    ///
    /// # Errors
    ///
    /// As [`migrate`](Self::migrate).
    pub async fn migrate_with(
        &self,
        connection: &Connection,
        mut starting: impl FnMut(&str) + Send,
    ) -> laravel::Result<Vec<&'static str>> {
        let connection = connection.clone().outside_transaction();
        let mut lock = lock::Lock::acquire(&connection).await?;
        let result = self
            .run_pending(&connection, &mut lock, &mut starting)
            .await;
        let released = lock.release().await;

        let ran = result?;
        released?;
        Ok(ran)
    }

    /// Whether the migrations run in the place of `dump`: for a tenant with a schema, since a dump
    /// names `public` throughout. They can only when all of those the dump holds are still here.
    fn replaces_dump(
        &self,
        connection: &Connection,
        dump: &crate::schema_dump::SchemaDump,
    ) -> laravel::Result<bool> {
        if crate::schemas::of(connection.configuration()).is_none() {
            return Ok(false);
        }
        let names = self.names();
        match dump
            .migrations()?
            .iter()
            .find(|name| !names.contains(&name.as_str()))
        {
            None => Ok(true),
            Some(missing) => Err(laravel::Error::msg(format!(
                "a tenant schema dump can't be loaded into a tenant's schema, only into a database, \
                 and the migration `{missing}` it stands for isn't registered any more: keep the \
                 migrations a dump holds while tenants have schemas"
            ))),
        }
    }

    /// Run the pending migrations under `lock`, which is checked before each one and after the
    /// last: a run whose lock was lost (its session ended, by `idle_session_timeout` or an
    /// administrator, say) stops there and says so, since another run may then be running too.
    pub(crate) async fn run_pending(
        &self,
        connection: &Connection,
        lock: &mut lock::Lock,
        starting: &mut (impl FnMut(&str) + Send),
    ) -> laravel::Result<Vec<&'static str>> {
        let dialect = Dialect::of(connection.driver())?;
        connection.query(dialect.create_table()).statement().await?;

        let mut recorded = recorded(connection, dialect).await?;
        if let Some(dump) = &self.schema
            && recorded.applied.is_empty()
            && recorded.partial.is_empty()
            && !self.replaces_dump(connection, dump)?
        {
            lock.check(None).await?;
            starting(crate::schema_dump::RECORD);
            dump.load(connection).await?;
            recorded = self::recorded(connection, dialect).await?;
        }
        if let Some(partial) = recorded.partial.iter().next() {
            return Err(TenancyError::PartiallyApplied {
                migration: partial.clone(),
            }
            .into_error());
        }
        let ran = recorded.applied;
        let batch = ran.values().copied().max().unwrap_or(0) + 1;
        let batch = i32::try_from(batch)
            .map_err(|_| laravel::Error::msg("tenant migration batch overflow"))?;

        let mut applied = Vec::new();
        for (&name, &step) in self
            .migrations
            .iter()
            .filter(|(name, _)| !ran.contains_key(**name))
        {
            lock.check(Some(name)).await?;
            starting(name);
            let result = match dialect {
                Dialect::MySql => run_recorded(connection, lock, name, step, batch).await,
                Dialect::Postgres | Dialect::Sqlite => {
                    let insert = dialect.insert();
                    connection
                        .transaction(async |tx| {
                            step(tx).await?;
                            tx.query(insert).bind(name).bind(batch).statement().await?;
                            Ok(())
                        })
                        .await
                }
            };
            result.map_err(|error| error.context(format!("tenant migration `{name}` failed")))?;
            applied.push(name);
        }
        if !applied.is_empty() {
            lock.check(None).await?;
        }

        Ok(applied)
    }

    /// Each registered migration and the batch it ran in, without taking the lock.
    ///
    /// # Errors
    ///
    /// Returns an error when the `tenant_migrations` table can't be read.
    pub async fn status(&self, connection: &Connection) -> laravel::Result<Vec<MigrationStatus>> {
        let connection = connection.clone().outside_transaction();
        let dialect = Dialect::of(connection.driver())?;
        let recorded = if table_exists(&connection, dialect).await? {
            recorded(&connection, dialect).await?
        } else {
            Recorded::default()
        };

        Ok(self
            .migrations
            .keys()
            .map(|&name| MigrationStatus {
                name,
                batch: recorded.applied.get(name).copied(),
                partially_applied: recorded.partial.contains(name),
            })
            .collect())
    }

    /// Recorded migrations that aren't registered, such as ones removed from the code.
    ///
    /// # Errors
    ///
    /// Returns an error when the `tenant_migrations` table can't be read.
    pub async fn unknown(&self, connection: &Connection) -> laravel::Result<BTreeSet<String>> {
        let connection = connection.clone().outside_transaction();
        let dialect = Dialect::of(connection.driver())?;
        let recorded = recorded(&connection, dialect).await?;
        Ok(recorded
            .applied
            .into_keys()
            .chain(recorded.partial)
            .filter(|name| !self.migrations.contains_key(name.as_str()))
            .collect())
    }
}

/// On MySQL, run `step` with its record written first as `running`, and marked `applied` only
/// when it finishes. MySQL commits implicitly around schema changes, so the transaction can't
/// undo a half-done migration; the `running` row is what says so afterwards.
async fn run_recorded(
    connection: &Connection,
    lock: &mut lock::Lock,
    name: &'static str,
    step: MigrationFn,
    batch: i32,
) -> laravel::Result<()> {
    let started = connection
        .query("INSERT INTO tenant_migrations (migration, batch, status) VALUES (?, ?, 'running')")
        .bind(name)
        .bind(batch)
        .statement()
        .await;
    if let Err(error) = started {
        // The framework repeats an insert whose reply was lost, and the second finds the first's
        // row. Only the lock's holder writes one, it was held just before, and a lost lock is
        // never taken again: while it's held, a row in this batch is this run's own, and `step`
        // hasn't started.
        let own = laravel::db::is_unique_violation(&error)
            && connection
                .query(
                    "SELECT COUNT(*) FROM tenant_migrations \
                     WHERE migration = ? AND batch = ? AND status = 'running'",
                )
                .bind(name)
                .bind(batch)
                .scalar::<i64>()
                .await?
                == Some(1);
        if !own {
            return Err(error);
        }
        lock.check(Some(name)).await?;
    }
    let result = connection
        .transaction(async |tx| {
            step(tx).await?;
            tx.query("UPDATE tenant_migrations SET status = 'applied' WHERE migration = ?")
                .bind(name)
                .statement()
                .await?;
            Ok(())
        })
        .await;
    match result {
        Ok(()) => Ok(()),
        Err(error) => {
            // Best effort: the row already says `running`, which is reported the same way. One
            // that says `applied` was committed, with only the commit's reply lost.
            let _ = connection
                .query(
                    "UPDATE tenant_migrations SET status = 'failed' \
                     WHERE migration = ? AND status = 'running'",
                )
                .bind(name)
                .statement()
                .await;
            Err(error.context(
                TenancyError::PartiallyApplied {
                    migration: name.to_owned(),
                }
                .to_string(),
            ))
        }
    }
}

/// What the `tenant_migrations` table says.
#[derive(Debug, Default)]
struct Recorded {
    /// Applied migrations and their batches.
    applied: BTreeMap<String, i64>,
    /// MySQL migrations that started and didn't finish.
    partial: BTreeSet<String>,
}

/// The SQL each driver needs for the bookkeeping table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dialect {
    Postgres,
    MySql,
    Sqlite,
}

impl Dialect {
    fn of(driver: Driver) -> laravel::Result<Self> {
        match driver {
            Driver::Postgres => Ok(Self::Postgres),
            Driver::MySql => Ok(Self::MySql),
            Driver::Sqlite => Ok(Self::Sqlite),
            Driver::MariaDb => Err(TenancyError::UnsupportedDriver {
                connection: "tenant".to_owned(),
                driver: driver.to_string(),
            }
            .into_error()),
        }
    }

    const fn create_table(self) -> &'static str {
        match self {
            Self::Postgres => {
                "CREATE TABLE IF NOT EXISTS tenant_migrations (\
                 id BIGSERIAL PRIMARY KEY, \
                 migration VARCHAR(255) NOT NULL UNIQUE, \
                 batch INTEGER NOT NULL, \
                 migrated_at TIMESTAMPTZ NOT NULL DEFAULT now())"
            }
            Self::MySql => {
                "CREATE TABLE IF NOT EXISTS tenant_migrations (\
                 id BIGINT UNSIGNED AUTO_INCREMENT PRIMARY KEY, \
                 migration VARCHAR(255) NOT NULL UNIQUE, \
                 batch INT NOT NULL, \
                 status VARCHAR(16) NOT NULL DEFAULT 'applied', \
                 migrated_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP)"
            }
            Self::Sqlite => {
                "CREATE TABLE IF NOT EXISTS tenant_migrations (\
                 id INTEGER PRIMARY KEY AUTOINCREMENT, \
                 migration VARCHAR(255) NOT NULL UNIQUE, \
                 batch INTEGER NOT NULL, \
                 migrated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP)"
            }
        }
    }

    const fn insert(self) -> &'static str {
        match self {
            Self::Postgres => "INSERT INTO tenant_migrations (migration, batch) VALUES ($1, $2)",
            Self::MySql | Self::Sqlite => {
                "INSERT INTO tenant_migrations (migration, batch) VALUES (?, ?)"
            }
        }
    }

    const fn select(self) -> &'static str {
        match self {
            Self::Postgres | Self::Sqlite => {
                "SELECT migration, CAST(batch AS BIGINT) AS batch, 'applied' AS status \
                 FROM tenant_migrations ORDER BY batch, migration"
            }
            Self::MySql => {
                "SELECT migration, CAST(batch AS SIGNED) AS batch, status \
                 FROM tenant_migrations ORDER BY batch, migration"
            }
        }
    }

    const fn table_exists(self) -> &'static str {
        match self {
            Self::Postgres => {
                "SELECT CAST(COUNT(*) AS BIGINT) FROM pg_catalog.pg_class \
                 WHERE oid = to_regclass('tenant_migrations')"
            }
            Self::MySql => {
                "SELECT COUNT(*) FROM information_schema.TABLES \
                 WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = 'tenant_migrations'"
            }
            Self::Sqlite => {
                "SELECT COUNT(*) FROM sqlite_master \
                 WHERE type = 'table' AND name = 'tenant_migrations'"
            }
        }
    }
}

async fn table_exists(connection: &Connection, dialect: Dialect) -> laravel::Result<bool> {
    Ok(connection
        .query(dialect.table_exists())
        .scalar::<i64>()
        .await?
        .unwrap_or(0)
        > 0)
}

/// The recorded migrations: applied ones with their batches, and on MySQL, ones that started
/// and didn't finish.
async fn recorded(connection: &Connection, dialect: Dialect) -> laravel::Result<Recorded> {
    let rows = connection.query(dialect.select()).select().await?;

    let mut recorded = Recorded::default();
    for row in &rows {
        let name: String = row.try_get("migration")?;
        let batch: i64 = row.try_get("batch")?;
        let status: String = row.try_get("status")?;
        if status == "applied" {
            recorded.applied.insert(name, batch);
        } else {
            recorded.partial.insert(name);
        }
    }
    Ok(recorded)
}

pub(crate) mod lock {
    use std::time::Duration;
    #[cfg(any(feature = "mysql", feature = "sqlite"))]
    use std::time::Instant;

    #[cfg(feature = "postgres")]
    use laravel::db::Transaction;
    use laravel::db::{Connection, Driver};

    use crate::TenancyError;

    /// The table the migrator locks in a PostgreSQL tenant database when tenants have their own
    /// roles. Every privilege on it is revoked from everyone but its owner, the admin account,
    /// so a tenant's role can't lock it in any mode.
    #[cfg(feature = "postgres")]
    pub(crate) const POSTGRES_TABLE: &str = "public.tenant_migration_lock";

    /// Revokes every privilege on [`POSTGRES_TABLE`] from everyone but its owner, whatever
    /// default privileges granted when it was made. Run as its owner, in the transaction that
    /// makes it, and again after every grant sweep.
    pub(crate) const POSTGRES_TABLE_CLOSED: &str = "REVOKE ALL ON TABLE public.tenant_migration_lock FROM PUBLIC; \
         DO $tenancy$ DECLARE grantee oid; BEGIN \
         FOR grantee IN SELECT DISTINCT a.grantee FROM pg_catalog.pg_class c, \
         pg_catalog.aclexplode(c.relacl) a \
         WHERE c.oid = 'public.tenant_migration_lock'::regclass AND a.grantee <> c.relowner LOOP \
         EXECUTE format('REVOKE ALL ON TABLE public.tenant_migration_lock FROM %s', \
         CASE WHEN grantee = 0 THEN 'PUBLIC' ELSE quote_ident(pg_catalog.pg_get_userbyid(grantee)) END); \
         END LOOP; END $tenancy$";

    /// The per-tenant lock the migrator holds, on a session of its own outside the application's
    /// pools (see [`session`](crate::session)).
    ///
    /// The session is the package's own, so a lock that isn't released, for example after a
    /// panic, is released when its connection closes. It never returns to a pool still holding
    /// the lock. Every wait ends at
    /// [`migration_lock_timeout`](crate::TenancyConfig::migration_lock_timeout) with
    /// [`TenancyError::MigrationLockTimeout`], naming the session that held it.
    ///
    /// [`check`](Lock::check), before each migration, fails unless the lock is still held by
    /// the session that took it: a session lock is looked up for the session the query ran on,
    /// so if the connection was lost and the pool opened another, the check fails; a lock in a
    /// transaction fails with its transaction, which never moves to another session.
    pub(crate) enum Lock {
        /// `pg_advisory_lock`, scoped to the tenant's database: without per-tenant roles, where
        /// tenant connections log in as the admin account anyway.
        #[cfg(feature = "postgres")]
        Postgres(Connection),
        /// With per-tenant roles: [`POSTGRES_TABLE`] locked `IN EXCLUSIVE MODE`, in a
        /// transaction. An advisory lock can be taken by any role that connects.
        #[cfg(feature = "postgres")]
        PostgresTable(Connection, Box<Transaction<'static>>),
        /// `GET_LOCK`, whose names are server-wide, so the name is derived from the database:
        /// without per-tenant users, where every tenant connection is the same account.
        #[cfg(feature = "mysql")]
        MySql(Connection),
        /// With per-tenant MySQL users: a central row, which no tenant user can lock.
        #[cfg(feature = "mysql")]
        Central(crate::tenant_lock::CentralLock),
        /// A transaction that has written a lock table in a lock file beside the tenant's file.
        #[cfg(feature = "sqlite")]
        Sqlite(crate::session::SqliteFileLock),
    }

    /// The MySQL lock name for the connection's database: `GET_LOCK` names are limited to 64
    /// characters and shared by every database on the server.
    #[cfg(feature = "mysql")]
    const MYSQL_LOCK_NAME: &str = "CONCAT('tenancy_migrate:', LEFT(SHA2(DATABASE(), 256), 40))";

    fn timed_out(database: &str, waited: Duration, blocking: &str) -> laravel::Error {
        TenancyError::MigrationLockTimeout {
            database: database.to_owned(),
            seconds: waited.as_secs(),
            blocking: blocking.to_owned(),
        }
        .into_error()
    }

    impl Lock {
        pub(crate) async fn acquire(connection: &Connection) -> laravel::Result<Self> {
            match connection.driver() {
                #[cfg(feature = "postgres")]
                Driver::Postgres => postgres(connection).await,
                #[cfg(feature = "mysql")]
                Driver::MySql => mysql(connection).await,
                #[cfg(feature = "sqlite")]
                Driver::Sqlite => sqlite(connection).await,
                other => Err(TenancyError::DriverNotEnabled {
                    connection: connection.name().to_owned(),
                    driver: other.to_string(),
                    feature: crate::driver::feature(other),
                }
                .into_error()),
            }
        }

        /// Fail unless the lock is still held: by the session that took it, and on PostgreSQL
        /// with per-tenant roles in its transaction. `next` is the migration about to run, or
        /// `None` after the last.
        #[cfg_attr(
            not(any(feature = "postgres", feature = "mysql")),
            allow(
                clippy::unused_async,
                clippy::unused_async_trait_impl,
                reason = "SQLite's lock lasts as long as its connection, which nothing else ends"
            )
        )]
        pub(crate) async fn check(&mut self, next: Option<&str>) -> laravel::Result<()> {
            let held: Result<(), String> = match self {
                #[cfg(feature = "postgres")]
                Self::Postgres(connection) => postgres_held(connection, lock_key(connection)).await,
                #[cfg(feature = "postgres")]
                Self::PostgresTable(_, transaction) => transaction
                    .query("SELECT 1")
                    .select_one()
                    .await
                    .map(drop)
                    .map_err(|error| crate::session::message(&error)),
                #[cfg(feature = "mysql")]
                Self::MySql(connection) => mysql_held(connection, MYSQL_LOCK_NAME).await,
                #[cfg(feature = "mysql")]
                Self::Central(lock) => lock.check().await.map_err(|error| error.to_string()),
                #[cfg(feature = "sqlite")]
                Self::Sqlite(_) => Ok(()),
            };
            held.map_err(|why| {
                laravel::Error::msg(match next {
                    Some(name) => format!(
                        "the tenant migration lock was lost before `{name}` ({why}), so another \
                         run may be migrating this tenant too; this run stopped, and `{name}` \
                         and the migrations after it didn't run"
                    ),
                    None => format!(
                        "the tenant migration lock was lost while the last migration ran \
                         ({why}); its changes are committed, but another run may have been \
                         migrating this tenant at the same time"
                    ),
                })
            })
        }

        pub(crate) async fn release(self) -> laravel::Result<()> {
            match self {
                #[cfg(feature = "postgres")]
                Self::Postgres(connection) => {
                    let unlocked = connection
                        .query("SELECT pg_advisory_unlock($1::bigint)")
                        .bind(lock_key(&connection))
                        .scalar::<bool>()
                        .await;
                    // Closing ends the session, which releases the lock even if unlocking failed.
                    connection.close().await;
                    unlocked?;
                }
                #[cfg(feature = "postgres")]
                Self::PostgresTable(connection, transaction) => {
                    // Closing ends the transaction, and the lock, even if the rollback failed. So
                    // a rollback whose reply was lost doesn't fail a run that has finished.
                    let _ = transaction.rollback().await;
                    connection.close().await;
                }
                #[cfg(feature = "mysql")]
                Self::MySql(connection) => {
                    // NULL when nothing holds it: the reply was lost, and the framework asked
                    // again after the session that held it ended.
                    let unlocked = connection
                        .query(laravel::db::AssertSqlSafe(format!(
                            "SELECT RELEASE_LOCK({MYSQL_LOCK_NAME})"
                        )))
                        .scalar::<Option<i64>>()
                        .await;
                    connection.close().await;
                    unlocked?;
                }
                #[cfg(feature = "mysql")]
                Self::Central(lock) => lock.release().await,
                #[cfg(feature = "sqlite")]
                Self::Sqlite(lock) => lock.release().await?,
            }
            Ok(())
        }
    }

    /// The advisory lock's key for the tenant `connection` reaches. PostgreSQL keeps these locks
    /// apart by database, so tenants with schemas in one database each have a key of their own.
    #[cfg(feature = "postgres")]
    fn lock_key(connection: &Connection) -> i64 {
        crate::schemas::of(connection.configuration()).map_or(super::LOCK_KEY, |schema| {
            // FNV-1a: two schemas with one key would only wait for each other.
            let hash = schema
                .bytes()
                .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
                    (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
                });
            super::LOCK_KEY ^ hash.cast_signed()
        })
    }

    /// `Ok` while `connection`'s session holds the advisory lock `key`, or why it doesn't.
    #[cfg(feature = "postgres")]
    pub(crate) async fn postgres_held(connection: &Connection, key: i64) -> Result<(), String> {
        let held = connection
            .query(
                "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_locks WHERE locktype = 'advisory' \
                 AND pid = pg_catalog.pg_backend_pid() AND granted \
                 AND database = (SELECT oid FROM pg_catalog.pg_database \
                   WHERE datname = current_database()) \
                 AND ((classid::bigint << 32) | objid::bigint) = $1::bigint)",
            )
            .bind(key)
            .scalar::<bool>()
            .await
            .map_err(|error| crate::session::message(&error))?;
        (held == Some(true))
            .then_some(())
            .ok_or_else(|| "it isn't held".to_owned())
    }

    /// `Ok` while `connection`'s session holds the lock `name` (an SQL expression), or why it
    /// doesn't.
    #[cfg(feature = "mysql")]
    pub(crate) async fn mysql_held(connection: &Connection, name: &str) -> Result<(), String> {
        let held = connection
            .query(laravel::db::AssertSqlSafe(format!(
                "SELECT IS_USED_LOCK({name}) = CONNECTION_ID()"
            )))
            .scalar::<i64>()
            .await
            .map_err(|error| crate::session::message(&error))?;
        (held == Some(1))
            .then_some(())
            .ok_or_else(|| "it isn't held".to_owned())
    }

    /// Why a session lock wasn't taken in time.
    #[cfg(any(feature = "postgres", feature = "mysql"))]
    pub(crate) struct Busy {
        /// The database the session is in.
        pub(crate) database: String,
        /// The session holding the lock, as far as the server said.
        pub(crate) blocking: String,
        /// How long it waited.
        pub(crate) waited: Duration,
    }

    /// Whether `error` is PostgreSQL's `lock_timeout` (55P03, `lock_not_available`).
    #[cfg(feature = "postgres")]
    fn is_lock_timeout(error: &laravel::Error) -> bool {
        crate::session::code(error) == Some("55P03")
    }

    /// A session of the lock's own to the database `connection` reaches.
    #[cfg(any(feature = "postgres", feature = "mysql"))]
    fn session_for(connection: &Connection) -> laravel::Result<Connection> {
        crate::session::dedicated(connection.configuration().clone())
    }

    #[cfg(feature = "postgres")]
    async fn postgres(connection: &Connection) -> laravel::Result<Lock> {
        let roles = crate::config::with_config(crate::postgres_roles::enabled).unwrap_or(false);
        let held = session_for(connection)?;
        if roles && let Err(error) = postgres_table(&held).await {
            held.close().await;
            return Err(error);
        }
        let key = (!roles).then(|| lock_key(&held));
        match postgres_take(&held, key).await {
            Ok(Ok(Some(transaction))) => Ok(Lock::PostgresTable(held, Box::new(transaction))),
            Ok(Ok(None)) => Ok(Lock::Postgres(held)),
            Ok(Err(busy)) => {
                held.close().await;
                Err(timed_out(&busy.database, busy.waited, &busy.blocking))
            }
            Err(error) => {
                held.close().await;
                Err(error)
            }
        }
    }

    /// Take a lock on the session `held`, waiting at most the configured time: the advisory lock
    /// `key`, which the session then holds, or without one [`POSTGRES_TABLE`], which the
    /// returned transaction holds.
    #[cfg(feature = "postgres")]
    pub(crate) async fn postgres_take(
        held: &Connection,
        key: Option<i64>,
    ) -> laravel::Result<Result<Option<Transaction<'static>>, Busy>> {
        let timeout = crate::tenant_lock::timeout();
        let started = std::time::Instant::now();
        let mut lost = false;
        loop {
            // What's left of the wait, when a session was lost part-way through it.
            let left = timeout.saturating_sub(started.elapsed());
            let mut database = String::new();
            let (locked, blocking) = postgres_wait(held, key, left, &mut database).await;
            return match locked {
                Ok(transaction) => Ok(Ok(transaction)),
                // The lock, if it was granted, went with its session.
                Err(error) if laravel::db::is_lost_connection(&error) && !lost => {
                    lost = true;
                    held.disconnect();
                    continue;
                }
                Err(error) if is_lock_timeout(&error) => Ok(Err(Busy {
                    database,
                    blocking: blocking.unwrap_or_else(|| crate::tenant_lock::UNNAMED.to_owned()),
                    waited: timeout,
                })),
                Err(error) => Err(error),
            };
        }
    }

    /// Wait up to `timeout` for the lock on the session `held`: `None` when the session itself
    /// holds the advisory lock `key`, or without a key the transaction that holds the table. Also
    /// returns the sessions that were in the way, if it waited long enough to ask, and sets
    /// `database` to the database's name.
    ///
    /// Everything runs in one transaction, which stays on one session and which the framework
    /// never repeats. Outside one, a wait whose connection was lost would be sent again on a new
    /// session, without its `lock_timeout`, and never end.
    #[cfg(feature = "postgres")]
    async fn postgres_wait(
        held: &Connection,
        key: Option<i64>,
        timeout: Duration,
        database: &mut String,
    ) -> (
        laravel::Result<Option<Transaction<'static>>>,
        Option<String>,
    ) {
        let begun = async {
            let mut transaction = held.begin().await?;
            let found = transaction
                .query(
                    "SELECT pg_catalog.pg_backend_pid()::text || '|' || current_database()::text",
                )
                .scalar::<String>()
                .await?
                .unwrap_or_default();
            Ok::<_, laravel::Error>((transaction, found))
        }
        .await;
        let (mut transaction, found) = match begun {
            Ok(begun) => begun,
            Err(error) => return (Err(error), None),
        };
        let (pid, name) = found.split_once('|').unwrap_or(("0", ""));
        let pid: i32 = pid.parse().unwrap_or_default();
        name.clone_into(database);

        let wait = timeout.as_millis().max(1);
        let lock = async {
            let locked = if let Some(key) = key {
                // `pg_advisory_lock` holds for the session, past the commit; `lock_timeout` goes
                // with the transaction. The session then sits idle while the migrations run on
                // another; PostgreSQL 14 and later would end it after `idle_session_timeout`.
                // Older servers lack the setting, and end no idle session.
                transaction
                    .query(laravel::db::AssertSqlSafe(format!(
                        "SET LOCAL lock_timeout = {wait}; \
                         SELECT set_config('idle_session_timeout', '0', false) \
                         WHERE EXISTS (SELECT 1 FROM pg_catalog.pg_settings \
                         WHERE name = 'idle_session_timeout'); \
                         SELECT pg_advisory_lock({key})"
                    )))
                    .unprepared()
                    .await
            } else {
                transaction
                    .query(laravel::db::AssertSqlSafe(format!(
                        "SET LOCAL lock_timeout = {wait}; \
                         SET LOCAL idle_in_transaction_session_timeout = 0; \
                         LOCK TABLE {} IN EXCLUSIVE MODE",
                        crate::schemas::sql(held, POSTGRES_TABLE).0
                    )))
                    .unprepared()
                    .await
            };
            match locked {
                Ok(_) if key.is_none() => Ok(Some(transaction)),
                Ok(_) => transaction.commit().await.map(|()| None),
                Err(error) => {
                    let _ = transaction.rollback().await;
                    Err(error)
                }
            }
        };
        crate::tenant_lock::naming(lock, timeout, || async {
            match crate::tenant_lock::probe(held) {
                Ok(probe) => {
                    let blocking = crate::tenant_lock::postgres_blockers(&probe, pid).await;
                    probe.close().await;
                    blocking
                }
                Err(error) => format!("{} ({error})", crate::tenant_lock::UNNAMED),
            }
        })
        .await
    }

    /// Make [`POSTGRES_TABLE`] if it's missing, closed to everyone but the admin account in the
    /// transaction that makes it. Another migrator making it at the same moment is fine.
    #[cfg(feature = "postgres")]
    async fn postgres_table(held: &Connection) -> laravel::Result<()> {
        let exists = held
            .query(crate::schemas::sql(
                held,
                "SELECT to_regclass('public.tenant_migration_lock') IS NOT NULL",
            ))
            .scalar::<bool>()
            .await?;
        if exists == Some(true) {
            return Ok(());
        }
        let mut transaction = held.begin().await?;
        let made = transaction
            .query(crate::schemas::sql(
                held,
                &format!(
                    "CREATE TABLE IF NOT EXISTS {POSTGRES_TABLE} (id integer PRIMARY KEY CHECK (id = 1)); \
                     {POSTGRES_TABLE_CLOSED}"
                ),
            ))
            .unprepared()
            .await;
        let made = match made {
            Ok(_) => transaction.commit().await,
            Err(error) => {
                let _ = transaction.rollback().await;
                Err(error)
            }
        };
        match made {
            Ok(()) => Ok(()),
            // A unique violation (on the catalog) or 42P07 (`duplicate_table`): another migrator
            // made it first.
            Err(error)
                if laravel::db::is_unique_violation(&error)
                    || crate::session::code(&error) == Some("42P07") =>
            {
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    #[cfg(feature = "mysql")]
    async fn mysql(connection: &Connection) -> laravel::Result<Lock> {
        let users = crate::config::with_config(crate::provisioning::uses_mysql_users)??;
        if users {
            // `GET_LOCK` names are open to every account on the server, tenant users included:
            // with per-tenant users the lock is a central row instead.
            let database = connection
                .query("SELECT DATABASE()")
                .scalar::<String>()
                .await?
                .unwrap_or_default();
            return crate::tenant_lock::acquire(crate::tenant_lock::migrate(&database))
                .await
                .map(Lock::Central)
                .map_err(|error| {
                    error.into_error(|blocking, waited| timed_out(&database, waited, blocking))
                });
        }
        let held = session_for(connection)?;
        match mysql_take(&held, MYSQL_LOCK_NAME).await {
            Ok(Ok(())) => Ok(Lock::MySql(held)),
            Ok(Err(busy)) => {
                held.close().await;
                Err(timed_out(&busy.database, busy.waited, &busy.blocking))
            }
            Err(error) => {
                held.close().await;
                Err(error)
            }
        }
    }

    /// Take the lock `name` (an SQL expression) for the session `held`, waiting at most the
    /// configured time.
    #[cfg(feature = "mysql")]
    pub(crate) async fn mysql_take(
        held: &Connection,
        name: &str,
    ) -> laravel::Result<Result<(), Busy>> {
        // MySQL's named locks are server-wide: any session can take this one, so the wait is
        // finite. `GET_LOCK` returns 0 when the timeout passes.
        let seconds = crate::tenant_lock::timeout().as_secs().max(1);
        let started = Instant::now();
        let wait = |seconds: u64| {
            crate::session::rows_once(
                held,
                format!("SELECT GET_LOCK({name}, {seconds}) AS locked, DATABASE() AS name"),
            )
        };
        let mut locked = wait(seconds).await;
        if let Err(error) = &locked
            && laravel::db::is_lost_connection(error)
        {
            // The lock, if it was granted, went with its session. Wait for what's left.
            held.disconnect();
            locked = wait(seconds.saturating_sub(started.elapsed().as_secs())).await;
        }
        let row = locked?.into_iter().next().ok_or_else(|| {
            laravel::Error::msg("MySQL refused the lock (`GET_LOCK` returned no row)")
        })?;
        match row.try_get::<Option<i64>>("locked")? {
            Some(1) => Ok(Ok(())),
            Some(0) => {
                let holder = held
                    .query(laravel::db::AssertSqlSafe(format!(
                        "SELECT IS_USED_LOCK({name})"
                    )))
                    .scalar::<i64>()
                    .await
                    .ok()
                    .flatten();
                Ok(Err(Busy {
                    database: row.try_get::<Option<String>>("name")?.unwrap_or_default(),
                    blocking: holder.map_or_else(
                        || crate::tenant_lock::UNNAMED.to_owned(),
                        |id| format!("session {id}"),
                    ),
                    waited: Duration::from_secs(seconds),
                }))
            }
            _ => Err(laravel::Error::msg(
                "MySQL refused the lock (`GET_LOCK` didn't return 1)",
            )),
        }
    }

    /// The SQLite lock: a transaction that has written to a lock table, held on a connection to
    /// `{database}.sqlite-lock` beside the tenant's file.
    ///
    /// The lock can't live in the tenant's own file: SQLite allows one writer per file, so a
    /// transaction held there would block the migrations' own writes from the pool. A second
    /// file has its own writer lock. The path is checked like the tenant file's.
    #[cfg(feature = "sqlite")]
    async fn sqlite(connection: &Connection) -> laravel::Result<Lock> {
        use crate::database::sqlite;

        let main: Option<String> = connection
            .query(sqlite::MAIN_FILE_SQL)
            .scalar::<String>()
            .await?;
        let main = main.filter(|file| !file.is_empty()).ok_or_else(|| {
            laravel::Error::msg("in-memory SQLite databases can't be migrated as tenants")
        })?;
        let main = std::path::Path::new(&main);
        let (Some(directory), Some(file_name)) = (
            main.parent(),
            main.file_name().and_then(|name| name.to_str()),
        ) else {
            return Err(laravel::Error::msg(
                "the SQLite tenant file has no directory",
            ));
        };
        let directory = sqlite::canonical_directory(directory)?;
        let lock_file =
            sqlite::checked_file(&directory, &format!("{file_name}{}", sqlite::LOCK_SUFFIX))?;
        let timeout = crate::tenant_lock::timeout();
        let deadline = Instant::now() + timeout;
        let lock = crate::session::SqliteFileLock::acquire(
            &lock_file,
            &[
                "CREATE TABLE IF NOT EXISTS tenant_migration_lock (id INTEGER PRIMARY KEY CHECK (id = 1), acquired_at TEXT NOT NULL)",
                "INSERT OR REPLACE INTO tenant_migration_lock (id, acquired_at) VALUES (1, CURRENT_TIMESTAMP)",
            ],
            deadline,
        )
        .await?;
        let Some(lock) = lock else {
            return Err(timed_out(
                file_name,
                timeout,
                &format!(
                    "another connection writing to {} (SQLite doesn't say which)",
                    lock_file.display()
                ),
            ));
        };
        // The file may have been swapped between the check and the open.
        if let Err(error) =
            sqlite::checked_file(&directory, &format!("{file_name}{}", sqlite::LOCK_SUFFIX))
        {
            let _ = lock.release().await;
            return Err(error);
        }
        Ok(Lock::Sqlite(lock))
    }
}
