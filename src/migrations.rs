//! Tenant migrations: a separate migration set that runs in each tenant database.
//!
//! The framework's own migrator isn't public in `laravel-rust` 0.2.0 and runs only the
//! application's single migration set, so the package ships its own. Tenant migrations:
//!
//! - have the framework's signature, `async fn migrate(tx: &mut AnyTransaction<'_>) ->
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
//! use laravel::db::AnyTransaction;
//! use laravel_rust_tenancy::migrations::TenantMigrations;
//! use laravel_rust_tenancy::tenant_migration;
//!
//! mod create_projects {
//!     use laravel::db::AnyTransaction;
//!
//!     pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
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

use laravel::db::{AnyConnection, AnyTransaction, Driver};

use crate::TenancyError;

/// The future a tenant migration step returns.
pub type MigrationFuture<'a> = Pin<Box<dyn Future<Output = laravel::Result<()>> + Send + 'a>>;

/// A tenant migration step. Build one from an `async fn migrate` with [`tenant_migration!`](crate::tenant_migration).
pub type MigrationFn = for<'a, 'b> fn(&'a mut AnyTransaction<'b>) -> MigrationFuture<'a>;

#[doc(hidden)]
pub type __Transaction<'b> = AnyTransaction<'b>;

/// Turn an `async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()>` into a
/// [`MigrationFn`] for [`TenantMigrations::add`].
///
/// ```
/// use laravel::db::AnyTransaction;
/// use laravel_rust_tenancy::migrations::MigrationFn;
/// use laravel_rust_tenancy::tenant_migration;
///
/// async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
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
    pub async fn migrate(&self, connection: &AnyConnection) -> laravel::Result<Vec<&'static str>> {
        self.migrate_with(connection, |_| {}).await
    }

    /// [`migrate`](Self::migrate), calling `starting` with each migration's name before it runs.
    ///
    /// # Errors
    ///
    /// As [`migrate`](Self::migrate).
    pub async fn migrate_with(
        &self,
        connection: &AnyConnection,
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

    /// Run the pending migrations under `lock`, which is checked before each one and after the
    /// last: a run whose lock was lost (its session ended, by `idle_session_timeout` or an
    /// administrator, say) stops there and says so, since another run may then be running too.
    pub(crate) async fn run_pending(
        &self,
        connection: &AnyConnection,
        lock: &mut lock::Lock,
        starting: &mut (impl FnMut(&str) + Send),
    ) -> laravel::Result<Vec<&'static str>> {
        let dialect = Dialect::of(connection.driver())?;
        connection.query(dialect.create_table()).statement().await?;

        let recorded = recorded(connection, dialect).await?;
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
                Dialect::MySql => run_recorded(connection, name, step, batch).await,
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
    pub async fn status(
        &self,
        connection: &AnyConnection,
    ) -> laravel::Result<Vec<MigrationStatus>> {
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
    pub async fn unknown(&self, connection: &AnyConnection) -> laravel::Result<BTreeSet<String>> {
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
    connection: &AnyConnection,
    name: &'static str,
    step: MigrationFn,
    batch: i32,
) -> laravel::Result<()> {
    connection
        .query("INSERT INTO tenant_migrations (migration, batch, status) VALUES (?, ?, 'running')")
        .bind(name)
        .bind(batch)
        .statement()
        .await?;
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
            // Best effort: the row already says `running`, which is reported the same way.
            let _ = connection
                .query("UPDATE tenant_migrations SET status = 'failed' WHERE migration = ?")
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

async fn table_exists(connection: &AnyConnection, dialect: Dialect) -> laravel::Result<bool> {
    Ok(connection
        .query(dialect.table_exists())
        .scalar::<i64>()
        .await?
        .unwrap_or(0)
        > 0)
}

/// The recorded migrations: applied ones with their batches, and on MySQL, ones that started
/// and didn't finish.
async fn recorded(connection: &AnyConnection, dialect: Dialect) -> laravel::Result<Recorded> {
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
    #[cfg(feature = "sqlite")]
    use std::time::Instant;

    use laravel::db::{AnyConnection, Driver};

    use crate::TenancyError;

    /// The table the migrator locks in a PostgreSQL tenant database when tenants have their own
    /// roles. Every privilege on it is revoked from everyone but its owner, the admin account,
    /// so a tenant's role can't lock it in any mode.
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

    /// The per-tenant lock the migrator holds, on its own connection outside the pool.
    ///
    /// The connection is detached, so a lock that isn't released, for example after a panic, is
    /// released when the connection closes. It never returns to a pool still holding the lock.
    /// Every wait ends at [`migration_lock_timeout`](crate::TenancyConfig::migration_lock_timeout)
    /// with [`TenancyError::MigrationLockTimeout`], naming the session that held it.
    pub(crate) enum Lock {
        /// `pg_advisory_lock`, scoped to the tenant's database: without per-tenant roles, where
        /// tenant connections log in as the admin account anyway.
        #[cfg(feature = "postgres")]
        Postgres(laravel::db::sqlx::PgConnection),
        /// With per-tenant roles: [`POSTGRES_TABLE`] locked `IN EXCLUSIVE MODE`, in a
        /// transaction. An advisory lock can be taken by any role that connects.
        #[cfg(feature = "postgres")]
        PostgresTable(laravel::db::sqlx::PgConnection),
        /// `GET_LOCK`, whose names are server-wide, so the name is derived from the database:
        /// without per-tenant users, where every tenant connection is the same account.
        #[cfg(feature = "mysql")]
        MySql(laravel::db::sqlx::MySqlConnection),
        /// With per-tenant MySQL users: a central row, which no tenant user can lock.
        #[cfg(feature = "mysql")]
        Central(crate::tenant_lock::CentralLock),
        /// `BEGIN IMMEDIATE` on a lock table in the tenant's lock file.
        #[cfg(feature = "sqlite")]
        Sqlite(laravel::db::sqlx::SqliteConnection),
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
        pub(crate) async fn acquire(connection: &AnyConnection) -> laravel::Result<Self> {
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

        /// Fail unless the lock is still held: its session is alive, and on PostgreSQL with
        /// per-tenant roles its transaction too. `next` is the migration about to run, or `None`
        /// after the last.
        #[cfg_attr(
            not(any(feature = "postgres", feature = "mysql")),
            allow(
                clippy::unused_async,
                clippy::unused_async_trait_impl,
                reason = "SQLite's lock lasts as long as its connection, which nothing else ends"
            )
        )]
        pub(crate) async fn check(&mut self, next: Option<&str>) -> laravel::Result<()> {
            #[cfg(any(feature = "postgres", feature = "mysql"))]
            use laravel::db::sqlx;
            let held: Result<(), String> = match self {
                #[cfg(feature = "postgres")]
                Self::Postgres(connection) => sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_locks WHERE locktype = 'advisory' \
                     AND pid = pg_catalog.pg_backend_pid() AND granted \
                     AND database = (SELECT oid FROM pg_catalog.pg_database \
                       WHERE datname = current_database()) \
                     AND ((classid::bigint << 32) | objid::bigint) = $1)",
                )
                .bind(super::LOCK_KEY)
                .persistent(false)
                .fetch_one(connection)
                .await
                .map_err(|error| error.to_string())
                .and_then(|held| held.then_some(()).ok_or_else(|| "it isn't held".to_owned())),
                #[cfg(feature = "postgres")]
                Self::PostgresTable(connection) => sqlx::query("SELECT 1")
                    .persistent(false)
                    .execute(connection)
                    .await
                    .map(drop)
                    .map_err(|error| error.to_string()),
                #[cfg(feature = "mysql")]
                Self::MySql(connection) => {
                    sqlx::query_scalar::<_, Option<i64>>(sqlx::AssertSqlSafe(format!(
                        "SELECT IS_USED_LOCK({MYSQL_LOCK_NAME}) = CONNECTION_ID()"
                    )))
                    .fetch_one(connection)
                    .await
                    .map_err(|error| error.to_string())
                    .and_then(|held| {
                        (held == Some(1))
                            .then_some(())
                            .ok_or_else(|| "it isn't held".to_owned())
                    })
                }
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
            use laravel::db::sqlx::{self, Connection as _};
            match self {
                #[cfg(feature = "postgres")]
                Self::Postgres(mut connection) => {
                    let unlocked = sqlx::query("SELECT pg_advisory_unlock($1)")
                        .bind(super::LOCK_KEY)
                        .execute(&mut connection)
                        .await;
                    // Closing ends the session, which releases the lock even if unlocking failed.
                    let closed = connection.close().await;
                    unlocked?;
                    closed?;
                }
                #[cfg(feature = "postgres")]
                Self::PostgresTable(mut connection) => {
                    let ended = sqlx::raw_sql("ROLLBACK").execute(&mut connection).await;
                    // Closing ends the transaction, and the lock, even if the rollback failed.
                    let closed = connection.close().await;
                    ended?;
                    closed?;
                }
                #[cfg(feature = "mysql")]
                Self::MySql(mut connection) => {
                    let unlocked = sqlx::query(sqlx::AssertSqlSafe(format!(
                        "SELECT RELEASE_LOCK({MYSQL_LOCK_NAME})"
                    )))
                    .execute(&mut connection)
                    .await;
                    let closed = connection.close().await;
                    unlocked?;
                    closed?;
                }
                #[cfg(feature = "mysql")]
                Self::Central(lock) => lock.release().await,
                #[cfg(feature = "sqlite")]
                Self::Sqlite(mut connection) => {
                    let rolled_back = sqlx::query("ROLLBACK").execute(&mut connection).await;
                    // Closing releases the file lock even if the rollback failed.
                    let closed = connection.close().await;
                    rolled_back?;
                    closed?;
                }
            }
            Ok(())
        }
    }

    /// Whether `error` is PostgreSQL's `lock_timeout` (55P03, `lock_not_available`).
    #[cfg(feature = "postgres")]
    fn is_lock_timeout(error: &laravel::db::sqlx::Error) -> bool {
        error
            .as_database_error()
            .and_then(laravel::db::sqlx::error::DatabaseError::code)
            .is_some_and(|code| code == "55P03")
    }

    #[cfg(feature = "postgres")]
    async fn postgres(connection: &AnyConnection) -> laravel::Result<Lock> {
        use laravel::db::sqlx::{self, Connection as _, Postgres};
        let roles = crate::config::with_config(crate::postgres_roles::enabled).unwrap_or(false);
        let typed = connection.typed::<Postgres>()?;
        let mut held = typed.acquire().await?.detach();
        let (pid, database): (i32, String) =
            sqlx::query_as("SELECT pg_catalog.pg_backend_pid(), current_database()::text")
                .persistent(false)
                .fetch_one(&mut held)
                .await?;
        if roles && let Err(error) = postgres_table(&mut held).await {
            let _ = held.close().await;
            return Err(error);
        }
        let timeout = crate::tenant_lock::timeout();
        let wait = format!("{}", timeout.as_millis().max(1));
        let lock = async {
            if roles {
                sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                    "BEGIN; SET LOCAL lock_timeout = {wait}; \
                     SET LOCAL idle_in_transaction_session_timeout = 0; \
                     LOCK TABLE {POSTGRES_TABLE} IN EXCLUSIVE MODE"
                )))
                .execute(&mut held)
                .await
                .map(drop)
            } else {
                sqlx::raw_sql(sqlx::AssertSqlSafe(format!("SET lock_timeout = {wait}")))
                    .execute(&mut held)
                    .await?;
                // The session sits idle while the migrations run on another; PostgreSQL 14 and
                // later would end it after `idle_session_timeout`. Older servers lack the
                // setting, and end no idle session.
                let _ = sqlx::raw_sql("SET idle_session_timeout = 0")
                    .execute(&mut held)
                    .await;
                sqlx::query("SELECT pg_advisory_lock($1)")
                    .bind(super::LOCK_KEY)
                    .execute(&mut held)
                    .await?;
                sqlx::raw_sql("SET lock_timeout = 0")
                    .execute(&mut held)
                    .await
                    .map(drop)
            }
        };
        let (locked, blocking) = crate::tenant_lock::naming(lock, timeout, || async {
            match typed.acquire().await {
                Ok(mut probe) => crate::tenant_lock::postgres_blockers(&mut probe, pid).await,
                Err(error) => format!("{} ({error})", crate::tenant_lock::UNNAMED),
            }
        })
        .await;
        match locked {
            Ok(()) if roles => Ok(Lock::PostgresTable(held)),
            Ok(()) => Ok(Lock::Postgres(held)),
            Err(error) => {
                let _ = held.close().await;
                if is_lock_timeout(&error) {
                    Err(timed_out(
                        &database,
                        timeout,
                        &blocking.unwrap_or_else(|| crate::tenant_lock::UNNAMED.to_owned()),
                    ))
                } else {
                    Err(error.into())
                }
            }
        }
    }

    /// Make [`POSTGRES_TABLE`] if it's missing, closed to everyone but the admin account in the
    /// transaction that makes it. Another migrator making it at the same moment is fine.
    #[cfg(feature = "postgres")]
    async fn postgres_table(held: &mut laravel::db::sqlx::PgConnection) -> laravel::Result<()> {
        use laravel::db::sqlx::{self, Row as _};
        let exists: bool =
            sqlx::query("SELECT to_regclass('public.tenant_migration_lock') IS NOT NULL")
                .persistent(false)
                .fetch_one(&mut *held)
                .await?
                .try_get(0)?;
        if exists {
            return Ok(());
        }
        let made = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "BEGIN; \
             CREATE TABLE IF NOT EXISTS {POSTGRES_TABLE} (id integer PRIMARY KEY CHECK (id = 1)); \
             {POSTGRES_TABLE_CLOSED}; \
             COMMIT"
        )))
        .execute(&mut *held)
        .await;
        match made {
            Ok(_) => Ok(()),
            Err(error) => {
                let _ = sqlx::raw_sql("ROLLBACK").execute(&mut *held).await;
                // 23505 or 42P07: another migrator made it first.
                let raced = error
                    .as_database_error()
                    .and_then(sqlx::error::DatabaseError::code)
                    .is_some_and(|code| code == "23505" || code == "42P07");
                if raced { Ok(()) } else { Err(error.into()) }
            }
        }
    }

    #[cfg(feature = "mysql")]
    async fn mysql(connection: &AnyConnection) -> laravel::Result<Lock> {
        use laravel::db::sqlx::{self, MySql};
        let users = crate::config::with_config(crate::provisioning::uses_mysql_users)??;
        let typed = connection.typed::<MySql>()?;
        if users {
            // `GET_LOCK` names are open to every account on the server, tenant users included:
            // with per-tenant users the lock is a central row instead.
            let database: Option<String> = sqlx::query_scalar("SELECT DATABASE()")
                .persistent(false)
                .fetch_one(&mut *typed.acquire().await?)
                .await?;
            let database = database.unwrap_or_default();
            return crate::tenant_lock::acquire(crate::tenant_lock::migrate(&database))
                .await
                .map(Lock::Central)
                .map_err(|error| {
                    error.into_error(|blocking, waited| timed_out(&database, waited, blocking))
                });
        }
        let mut connection = typed.acquire().await?.detach();
        // MySQL's named locks are server-wide: any session can take this one, so the wait is
        // finite. `GET_LOCK` returns 0 when the timeout passes.
        let seconds = crate::tenant_lock::timeout().as_secs().max(1);
        let locked: (Option<i64>, Option<String>) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT GET_LOCK({MYSQL_LOCK_NAME}, {seconds}), DATABASE()"
        )))
        .fetch_one(&mut connection)
        .await?;
        match locked {
            (Some(1), _) => Ok(Lock::MySql(connection)),
            (Some(0), database) => {
                let holder: Option<u64> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                    "SELECT IS_USED_LOCK({MYSQL_LOCK_NAME})"
                )))
                .fetch_one(&mut connection)
                .await
                .ok()
                .flatten();
                let _ = sqlx::Connection::close(connection).await;
                Err(timed_out(
                    &database.unwrap_or_default(),
                    Duration::from_secs(seconds),
                    &holder.map_or_else(
                        || crate::tenant_lock::UNNAMED.to_owned(),
                        |id| format!("session {id}"),
                    ),
                ))
            }
            _ => Err(laravel::Error::msg(
                "MySQL refused the tenant migration lock (`GET_LOCK` didn't return 1)",
            )),
        }
    }

    /// The SQLite lock: a `BEGIN IMMEDIATE` transaction that has written to a lock table, held
    /// on a connection to `{database}.sqlite-lock` beside the tenant's file.
    ///
    /// The lock can't live in the tenant's own file: SQLite allows one writer per file, so a
    /// transaction held there would block the migrations' own writes from the pool. A second
    /// file has its own writer lock. The path is checked like the tenant file's.
    #[cfg(feature = "sqlite")]
    async fn sqlite(connection: &AnyConnection) -> laravel::Result<Lock> {
        use laravel::db::sqlx::sqlite::{SqliteConnectOptions, SqliteConnection};
        use laravel::db::sqlx::{self, Connection as _};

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

        let options = SqliteConnectOptions::new()
            .filename(&lock_file)
            .create_if_missing(true);
        let mut connection = SqliteConnection::connect_with(&options).await?;
        // The file may have been swapped between the check and the open.
        sqlite::checked_file(&directory, &format!("{file_name}{}", sqlite::LOCK_SUFFIX))?;
        let timeout = crate::tenant_lock::timeout();
        let deadline = Instant::now() + timeout;
        loop {
            match sqlx::query("BEGIN IMMEDIATE")
                .execute(&mut connection)
                .await
            {
                Ok(_) => break,
                // Another migrator holds it: SQLite already waited its busy timeout. Wait on,
                // until the deadline.
                Err(error) if is_busy(&error) => {
                    if Instant::now() >= deadline {
                        let _ = connection.close().await;
                        return Err(timed_out(
                            file_name,
                            timeout,
                            &format!(
                                "another connection writing to {} (SQLite doesn't say which)",
                                lock_file.display()
                            ),
                        ));
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(error) => return Err(error.into()),
            }
        }
        // Write, so the transaction holds the file's writer lock until it ends.
        let locked = async {
            sqlx::query(
                "CREATE TABLE IF NOT EXISTS tenant_migration_lock (id INTEGER PRIMARY KEY CHECK (id = 1), acquired_at TEXT NOT NULL)",
            )
            .execute(&mut connection)
            .await?;
            sqlx::query(
                "INSERT OR REPLACE INTO tenant_migration_lock (id, acquired_at) VALUES (1, CURRENT_TIMESTAMP)",
            )
            .execute(&mut connection)
            .await
        }
        .await;
        if let Err(error) = locked {
            let _ = connection.close().await;
            return Err(error.into());
        }
        Ok(Lock::Sqlite(connection))
    }

    #[cfg(feature = "sqlite")]
    fn is_busy(error: &laravel::db::sqlx::Error) -> bool {
        error
            .as_database_error()
            .and_then(laravel::db::sqlx::error::DatabaseError::code)
            .and_then(|code| code.parse::<u32>().ok())
            .is_some_and(|code| matches!(code & 0xff, 5 | 6))
    }
}
