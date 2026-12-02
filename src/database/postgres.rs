//! Tenant databases on a PostgreSQL server.

use laravel::db::sqlx::AssertSqlSafe;
use laravel::db::{AnyConnection, Driver};

use super::{TenantDatabaseManager, check_database_name, check_prefix};
use crate::config::{check_database_prefix, with_config};
use crate::{TenancyConfig, TenancyError};

/// Creates and drops tenant databases on a PostgreSQL server.
///
/// The manager runs `CREATE DATABASE` and `DROP DATABASE` through an admin connection,
/// which must not be connected to the database being created or dropped. Database names are
/// validated before any SQL is built.
///
/// **When a prefix is set, the manager refuses to create or drop any database whose name
/// doesn't start with it**, before running any SQL. [`from_config`](Self::from_config) sets the
/// prefix to [`TenancyConfig::database_prefix`].
///
/// ```no_run
/// use laravel_rust_tenancy::database::{PostgresDatabaseManager, TenantDatabaseManager};
///
/// # async fn example() -> laravel::Result<()> {
/// let manager = PostgresDatabaseManager::from_config()?;
///
/// manager.create("tenant_acme").await?;
/// assert!(manager.exists("tenant_acme").await?);
///
/// // Refused before any SQL runs: the name is outside the `tenant_` prefix.
/// assert!(manager.drop("postgres").await.is_err());
/// # Ok(()) }
/// ```
#[derive(Debug, Clone)]
pub struct PostgresDatabaseManager {
    admin: AnyConnection,
    prefix: Option<String>,
}

impl PostgresDatabaseManager {
    /// A manager that runs its statements on `admin`, with no prefix restriction.
    ///
    /// # Errors
    ///
    /// Returns [`TenancyError::NotPostgres`] when `admin` isn't a PostgreSQL connection.
    pub fn new(admin: AnyConnection) -> laravel::Result<Self> {
        if admin.driver() != Driver::Postgres {
            return Err(TenancyError::NotPostgres {
                connection: admin.name().to_owned(),
                operation: "`PostgresDatabaseManager`",
            }
            .into_error());
        }

        Ok(Self {
            admin: admin.outside_transaction(),
            prefix: None,
        })
    }

    /// A manager for the application's central connection, restricted to
    /// [`TenancyConfig::database_prefix`].
    ///
    /// # Errors
    ///
    /// Returns an error when the package isn't configured, the central connection isn't
    /// defined or isn't PostgreSQL, or the prefix is empty or invalid.
    ///
    /// # Panics
    ///
    /// Panics outside a Laravel application context.
    pub fn from_config() -> laravel::Result<Self> {
        let (central, prefix) = with_config(|config: &TenancyConfig| {
            (
                crate::driver::central_connection_name(config),
                config.database_prefix.clone(),
            )
        })?;
        let admin = laravel::db::connection(&central)?;
        // `restrict_to_prefix` refuses an empty prefix, so this never runs unrestricted.
        Self::new(admin)?.restrict_to_prefix(prefix)
    }

    /// Refuse to create or drop any database whose name doesn't start with `prefix`.
    ///
    /// # Errors
    ///
    /// Returns [`TenancyError::InvalidDatabasePrefix`] when `prefix` is empty or isn't ASCII
    /// letters, digits and `_`.
    pub fn restrict_to_prefix(mut self, prefix: impl Into<String>) -> laravel::Result<Self> {
        let prefix = prefix.into();
        check_database_prefix(&prefix)?;
        if prefix.is_empty() {
            return Err(TenancyError::InvalidDatabasePrefix { prefix }.into_error());
        }
        self.prefix = Some(prefix);
        Ok(self)
    }

    /// The prefix the manager is restricted to, if any.
    #[must_use]
    pub fn prefix(&self) -> Option<&str> {
        self.prefix.as_deref()
    }

    /// Validate `database` for `action` before any SQL is built.
    /// Every database on the server whose name starts with the prefix, in name order. Empty when
    /// the manager has no prefix.
    pub(crate) async fn prefixed_databases(&self) -> laravel::Result<Vec<String>> {
        let Some(prefix) = &self.prefix else {
            return Ok(Vec::new());
        };
        let rows = self
            .admin
            .query(
                "SELECT datname::text AS name FROM pg_database \
                 WHERE left(datname, length($1)) = $1 ORDER BY datname",
            )
            .bind(prefix.clone())
            .select()
            .await?;
        rows.iter()
            .map(|row| row.try_get::<String>("name"))
            .collect()
    }

    fn check(&self, action: &'static str, database: &str) -> laravel::Result<()> {
        check_database_name(database, Driver::Postgres)?;
        check_prefix(action, database, self.prefix.as_deref())
    }
}

impl TenantDatabaseManager for PostgresDatabaseManager {
    async fn create(&self, database: &str) -> laravel::Result<()> {
        self.check("create", database)?;
        // The name is validated as ASCII letters, digits, `_` and `-`, so quoting it can't be
        // escaped.
        self.admin
            .query(AssertSqlSafe(format!("CREATE DATABASE \"{database}\"")))
            .unprepared()
            .await?;
        Ok(())
    }

    async fn drop(&self, database: &str) -> laravel::Result<()> {
        self.check("drop", database)?;
        self.admin
            .query(AssertSqlSafe(format!(
                "DROP DATABASE \"{database}\" WITH (FORCE)"
            )))
            .unprepared()
            .await?;
        Ok(())
    }

    async fn exists(&self, database: &str) -> laravel::Result<bool> {
        check_database_name(database, Driver::Postgres)?;
        let found = self
            .admin
            .query("SELECT 1 FROM pg_database WHERE datname = $1")
            .bind(database)
            .scalar::<i32>()
            .await?;
        Ok(found.is_some())
    }
}
