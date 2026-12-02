//! Tenant migrations: a separate migration set that runs in each tenant database.
//!
//! The framework's own migrator isn't public in `laravel-rust` 0.1.4 and runs only the
//! application's single migration set, so the package ships its own. Tenant migrations:
//!
//! - have the framework's signature, `async fn migrate(tx: &mut AnyTransaction<'_>) ->
//!   laravel::Result<()>`;
//! - are registered explicitly with [`TenantMigrations`], never mixed with the application's
//!   central migrations;
//! - run forward only, in name order, each in its own transaction together with its row in the
//!   tenant database's `tenant_migrations` table;
//! - run while holding a per-tenant lock, so concurrent runs against one tenant take turns: a
//!   PostgreSQL advisory lock, a MySQL `GET_LOCK` named after the database, or on SQLite a
//!   `BEGIN IMMEDIATE` transaction on a lock table in a lock file beside the tenant's file.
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
        let lock = lock::Lock::acquire(&connection).await?;
        let result = self.run_pending(&connection, &mut starting).await;
        let released = lock.release().await;

        let ran = result?;
        released?;
        Ok(ran)
    }

    pub(crate) async fn run_pending(
        &self,
        connection: &AnyConnection,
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
    use laravel::db::{AnyConnection, Driver};

    use crate::TenancyError;

    /// The per-tenant lock the migrator holds, on its own connection outside the pool.
    ///
    /// The connection is detached, so a lock that isn't released, for example after a panic, is
    /// released when the connection closes. It never returns to a pool still holding the lock.
    pub(crate) enum Lock {
        /// `pg_advisory_lock`, scoped to the tenant's database.
        #[cfg(feature = "postgres")]
        Postgres(laravel::db::sqlx::PgConnection),
        /// `GET_LOCK`, whose names are server-wide, so the name is derived from the database.
        #[cfg(feature = "mysql")]
        MySql(laravel::db::sqlx::MySqlConnection),
        /// `BEGIN IMMEDIATE` on a lock table in the tenant's lock file.
        #[cfg(feature = "sqlite")]
        Sqlite(laravel::db::sqlx::SqliteConnection),
    }

    /// The MySQL lock name for the connection's database: `GET_LOCK` names are limited to 64
    /// characters and shared by every database on the server.
    #[cfg(feature = "mysql")]
    const MYSQL_LOCK_NAME: &str = "CONCAT('tenancy_migrate:', LEFT(SHA2(DATABASE(), 256), 40))";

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

    #[cfg(feature = "postgres")]
    async fn postgres(connection: &AnyConnection) -> laravel::Result<Lock> {
        use laravel::db::sqlx::{self, Postgres};
        let typed = connection.typed::<Postgres>()?;
        let mut connection = typed.acquire().await?.detach();
        sqlx::query("SELECT pg_advisory_lock($1)")
            .bind(super::LOCK_KEY)
            .execute(&mut connection)
            .await?;
        Ok(Lock::Postgres(connection))
    }

    #[cfg(feature = "mysql")]
    async fn mysql(connection: &AnyConnection) -> laravel::Result<Lock> {
        use laravel::db::sqlx::{self, MySql};
        let typed = connection.typed::<MySql>()?;
        let mut connection = typed.acquire().await?.detach();
        // MySQL's named locks are server-wide: any session can take this one, so the wait is
        // finite. `GET_LOCK` returns 0 when the timeout passes.
        let seconds = crate::config::with_config(|config| config.migration_lock_timeout)
            .unwrap_or(std::time::Duration::from_secs(30))
            .as_secs()
            .max(1);
        let locked: (Option<i64>, Option<String>) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT GET_LOCK({MYSQL_LOCK_NAME}, {seconds}), DATABASE()"
        )))
        .fetch_one(&mut connection)
        .await?;
        match locked {
            (Some(1), _) => Ok(Lock::MySql(connection)),
            (Some(0), database) => {
                let _ = sqlx::Connection::close(connection).await;
                Err(TenancyError::MigrationLockTimeout {
                    database: database.unwrap_or_default(),
                    seconds,
                }
                .into_error())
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
        loop {
            match sqlx::query("BEGIN IMMEDIATE")
                .execute(&mut connection)
                .await
            {
                Ok(_) => break,
                // Another migrator holds it: SQLite already waited its busy timeout. Wait on.
                Err(error) if is_busy(&error) => {
                    tokio::task::yield_now().await;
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
