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
//! - run while holding a PostgreSQL advisory lock in the tenant database, so concurrent runs
//!   against one tenant take turns.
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

use laravel::db::{AnyConnection, AnyTransaction};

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

/// The advisory lock key the migrator holds in a tenant database. Advisory locks are scoped to
/// their database, so each tenant has its own lock.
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
    /// The batch it ran in, or `None` while it's pending.
    pub batch: Option<i64>,
}

impl MigrationStatus {
    /// Whether the migration hasn't run yet.
    ///
    /// ```
    /// use laravel_rust_tenancy::migrations::MigrationStatus;
    ///
    /// assert!(MigrationStatus { name: "a", batch: None }.is_pending());
    /// ```
    #[must_use]
    pub const fn is_pending(&self) -> bool {
        self.batch.is_none()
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
    /// Returns an error when `connection` isn't PostgreSQL, the lock or the `tenant_migrations`
    /// table can't be used, or a migration fails. A failed migration is rolled back with its
    /// record. Migrations before it stay applied, and later ones don't run.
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
        let lock = lock::AdvisoryLock::acquire(&connection).await?;
        let result = self.run_pending(&connection, &mut starting).await;
        let released = lock.release().await;

        let ran = result?;
        released?;
        Ok(ran)
    }

    async fn run_pending(
        &self,
        connection: &AnyConnection,
        starting: &mut (impl FnMut(&str) + Send),
    ) -> laravel::Result<Vec<&'static str>> {
        connection
            .query(
                "CREATE TABLE IF NOT EXISTS tenant_migrations (\
                 id BIGSERIAL PRIMARY KEY, \
                 migration VARCHAR(255) NOT NULL UNIQUE, \
                 batch INTEGER NOT NULL, \
                 migrated_at TIMESTAMPTZ NOT NULL DEFAULT now())",
            )
            .statement()
            .await?;

        let ran = ran(connection).await?;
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
            connection
                .transaction(async |tx| {
                    step(tx).await?;
                    tx.query("INSERT INTO tenant_migrations (migration, batch) VALUES ($1, $2)")
                        .bind(name)
                        .bind(batch)
                        .statement()
                        .await?;
                    Ok(())
                })
                .await
                .map_err(|error| error.context(format!("tenant migration `{name}` failed")))?;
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
        let exists = connection
            .query("SELECT to_regclass('tenant_migrations') IS NOT NULL")
            .scalar::<bool>()
            .await?
            .unwrap_or(false);
        let ran = if exists {
            ran(&connection).await?
        } else {
            BTreeMap::new()
        };

        Ok(self
            .migrations
            .keys()
            .map(|&name| MigrationStatus {
                name,
                batch: ran.get(name).copied(),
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
        Ok(ran(&connection)
            .await?
            .into_keys()
            .filter(|name| !self.migrations.contains_key(name.as_str()))
            .collect())
    }
}

/// The recorded migrations and their batches.
async fn ran(connection: &AnyConnection) -> laravel::Result<BTreeMap<String, i64>> {
    let rows = connection
        .query("SELECT migration, batch FROM tenant_migrations ORDER BY batch, migration")
        .select()
        .await?;

    rows.iter()
        .map(|row| {
            let name: String = row.try_get("migration")?;
            let batch: i32 = row.try_get("batch")?;
            Ok((name, i64::from(batch)))
        })
        .collect()
}

mod lock {
    use laravel::db::AnyConnection;
    use laravel::db::sqlx::{self, Connection as _, PgConnection, Postgres};

    use super::LOCK_KEY;
    use crate::TenancyError;

    /// A session-level advisory lock held on its own connection, outside the pool.
    ///
    /// The connection is detached from the pool, so a lock that isn't released, for example
    /// after a panic, is released when the connection is dropped and closes. It never returns to
    /// the pool still holding the lock.
    pub(super) struct AdvisoryLock {
        connection: PgConnection,
    }

    impl AdvisoryLock {
        pub(super) async fn acquire(connection: &AnyConnection) -> laravel::Result<Self> {
            let typed = connection.typed::<Postgres>().map_err(|_| {
                TenancyError::NotPostgres {
                    connection: connection.name().to_owned(),
                    operation: "the tenant migrator",
                }
                .into_error()
            })?;
            let mut connection = typed.acquire().await?.detach();
            sqlx::query("SELECT pg_advisory_lock($1)")
                .bind(LOCK_KEY)
                .execute(&mut connection)
                .await?;

            Ok(Self { connection })
        }

        pub(super) async fn release(mut self) -> laravel::Result<()> {
            let unlocked = sqlx::query("SELECT pg_advisory_unlock($1)")
                .bind(LOCK_KEY)
                .execute(&mut self.connection)
                .await;
            // Closing ends the session, which releases the lock even if unlocking failed.
            let closed = self.connection.close().await;
            unlocked?;
            closed?;
            Ok(())
        }
    }
}
