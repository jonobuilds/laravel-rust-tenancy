//! Tenant databases on a MySQL server.

use laravel::db::{Connection, Driver};

use super::{TenantDatabaseManager, check_database_name, check_prefix};
use crate::config::{check_database_prefix, with_config};
use crate::{TenancyConfig, TenancyError};

/// Creates and drops tenant databases on a MySQL server.
///
/// The manager runs `CREATE DATABASE` and `DROP DATABASE` through an admin connection, and
/// checks existence in `information_schema.SCHEMATA`. Database names are validated before any SQL
/// is built: 1 to 64 ASCII letters, digits, `_` or `-`, which MySQL's backtick quoting can't
/// escape from.
///
/// **When a prefix is set, the manager refuses to create or drop any database whose name doesn't
/// start with it**, before running any SQL. [`from_config`](Self::from_config) sets the prefix to
/// [`TenancyConfig::database_prefix`].
///
/// ```no_run
/// use laravel_rust_tenancy::database::{MySqlDatabaseManager, TenantDatabaseManager};
///
/// # async fn example() -> laravel::Result<()> {
/// let manager = MySqlDatabaseManager::from_config()?;
///
/// manager.create("tenant_acme").await?;
/// assert!(manager.exists("tenant_acme").await?);
///
/// // Refused before any SQL runs: the name is outside the `tenant_` prefix.
/// assert!(manager.drop("mysql").await.is_err());
/// # Ok(()) }
/// ```
#[derive(Debug, Clone)]
pub struct MySqlDatabaseManager {
    admin: Connection,
    prefix: Option<String>,
}

impl MySqlDatabaseManager {
    /// A manager that runs its statements on `admin`, with no prefix restriction.
    ///
    /// # Errors
    ///
    /// Returns [`TenancyError::WrongDriver`] when `admin` isn't a MySQL connection. MariaDB is
    /// refused too: the package doesn't support it.
    pub fn new(admin: Connection) -> laravel::Result<Self> {
        if admin.driver() != Driver::MySql {
            return Err(TenancyError::WrongDriver {
                connection: admin.name().to_owned(),
                operation: "`MySqlDatabaseManager`",
                expected: "MySQL",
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
    /// Returns an error when the package isn't configured, the central connection isn't defined
    /// or isn't MySQL, or the prefix is empty or invalid.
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
        // On a registered server, its admin account.
        let admin = match crate::servers::admin_connection()? {
            Some(admin) => admin,
            None => laravel::db::connection(&central)?,
        };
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

    /// The connection its statements run on.
    pub(crate) fn admin(&self) -> &Connection {
        &self.admin
    }

    /// Drop `database`, sent on `session` when there is one.
    pub(crate) async fn drop_on(
        &self,
        session: Option<&Connection>,
        database: &str,
    ) -> laravel::Result<()> {
        self.check("drop", database)?;
        crate::session::drop_database(
            session.unwrap_or(&self.admin),
            database,
            format!("DROP DATABASE `{database}`"),
            self.exists(database),
        )
        .await
    }

    /// Make `database`, sent once, on `session`.
    pub(crate) async fn create_on(
        &self,
        session: &Connection,
        database: &str,
    ) -> laravel::Result<()> {
        self.check("create", database)?;
        crate::session::rows_once(session, format!("CREATE DATABASE `{database}`"))
            .await
            .map(drop)
    }

    /// Whether `database` holds nothing: no table or view, no routine and no event. The marker's
    /// table doesn't count while it has no row, as when a restore stopped between the two.
    pub(crate) async fn is_unused(&self, database: &str) -> laravel::Result<bool> {
        let held = self
            .admin
            .query(
                "SELECT (SELECT COUNT(*) FROM information_schema.TABLES \
                 WHERE TABLE_SCHEMA = ? AND TABLE_NAME <> 'tenant_provisioning') \
                 + (SELECT COUNT(*) FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = ?) \
                 + (SELECT COUNT(*) FROM information_schema.EVENTS WHERE EVENT_SCHEMA = ?)",
            )
            .bind(database)
            .bind(database)
            .bind(database)
            .scalar::<i64>()
            .await?;
        if held != Some(0) {
            return Ok(false);
        }
        let marker = self
            .admin
            .query(
                "SELECT COUNT(*) FROM information_schema.TABLES \
                 WHERE TABLE_SCHEMA = ? AND TABLE_NAME = 'tenant_provisioning'",
            )
            .bind(database)
            .scalar::<i64>()
            .await?;
        if marker == Some(0) {
            return Ok(true);
        }
        // The name is ASCII letters, digits, `_` and `-`, so backtick quoting can't be escaped.
        check_database_name(database, Driver::MySql)?;
        let rows = self
            .admin
            .query(laravel::db::AssertSqlSafe(format!(
                "SELECT COUNT(*) FROM `{database}`.tenant_provisioning"
            )))
            .scalar::<i64>()
            .await?;
        Ok(rows == Some(0))
    }

    /// Whether `database` has a table named `table`.
    pub(crate) async fn has_table(&self, database: &str, table: &str) -> laravel::Result<bool> {
        let found = self
            .admin
            .query(
                "SELECT COUNT(*) FROM information_schema.TABLES \
                 WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ?",
            )
            .bind(database)
            .bind(table)
            .scalar::<i64>()
            .await?;
        Ok(found != Some(0))
    }

    /// Whether `database` holds no table, view, routine or event but the table `table`.
    pub(crate) async fn holds_only(&self, database: &str, table: &str) -> laravel::Result<bool> {
        let others = self
            .admin
            .query(
                "SELECT (SELECT COUNT(*) FROM information_schema.TABLES \
                 WHERE TABLE_SCHEMA = ? AND TABLE_NAME <> ?) \
                 + (SELECT COUNT(*) FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = ?) \
                 + (SELECT COUNT(*) FROM information_schema.EVENTS WHERE EVENT_SCHEMA = ?)",
            )
            .bind(database)
            .bind(table)
            .bind(database)
            .bind(database)
            .scalar::<i64>()
            .await?;
        Ok(others == Some(0))
    }

    /// Drop `database`'s table `table`, whose name no other has ever had: sent again, or late, it
    /// drops nothing else.
    pub(crate) async fn drop_own_table(&self, database: &str, table: &str) -> laravel::Result<()> {
        self.check("drop a table of", database)?;
        self.admin
            .query(laravel::db::AssertSqlSafe(format!(
                "DROP TABLE IF EXISTS `{database}`.`{table}`"
            )))
            .statement()
            .await?;
        Ok(())
    }

    /// The prefix the manager is restricted to, if any.
    #[must_use]
    pub fn prefix(&self) -> Option<&str> {
        self.prefix.as_deref()
    }

    /// The bytes `database`'s tables and indexes take, as `information_schema.TABLES` estimates
    /// them, or `None` when it doesn't exist. The server caches the estimate for
    /// `information_schema_stats_expiry` seconds (a day by default).
    pub(crate) async fn size(&self, database: &str) -> laravel::Result<Option<u64>> {
        if !self.exists(database).await? {
            return Ok(None);
        }
        let size = self
            .admin
            .query(
                "SELECT CAST(COALESCE(SUM(DATA_LENGTH + INDEX_LENGTH), 0) AS SIGNED) \
                 FROM information_schema.TABLES WHERE TABLE_SCHEMA = ?",
            )
            .bind(database)
            .scalar::<i64>()
            .await?;
        Ok(Some(
            size.map_or(0, |size| u64::try_from(size).unwrap_or(0)),
        ))
    }

    /// Every database the central user can see whose name starts with the prefix (compared
    /// without regard to case, as MySQL may store names), in name order. Empty when the manager
    /// has no prefix.
    pub(crate) async fn prefixed_databases(&self) -> laravel::Result<Vec<String>> {
        let Some(prefix) = &self.prefix else {
            return Ok(Vec::new());
        };
        let rows = self
            .admin
            .query(
                "SELECT SCHEMA_NAME AS name FROM information_schema.SCHEMATA \
                 WHERE LOWER(LEFT(SCHEMA_NAME, CHAR_LENGTH(?))) = LOWER(?) ORDER BY SCHEMA_NAME",
            )
            .bind(prefix.clone())
            .bind(prefix.clone())
            .select()
            .await?;
        rows.iter()
            .map(|row| row.try_get::<String>("name"))
            .collect()
    }

    fn check(&self, action: &'static str, database: &str) -> laravel::Result<()> {
        check_database_name(database, Driver::MySql)?;
        check_prefix(action, database, self.prefix.as_deref())
    }
}

impl TenantDatabaseManager for MySqlDatabaseManager {
    async fn create(&self, database: &str) -> laravel::Result<()> {
        self.check("create", database)?;
        // The name is ASCII letters, digits, `_` and `-`, so backtick quoting can't be escaped.
        let (made, again) =
            crate::session::send(&self.admin, format!("CREATE DATABASE `{database}`")).await;
        match made {
            // 1007: it exists, but whether the first try made it can't be told.
            Err(error) if again && crate::session::mysql_errno(&error) == Some(1007) => {
                Err(super::maybe_created_error(database))
            }
            made => made,
        }
    }

    async fn drop(&self, database: &str) -> laravel::Result<()> {
        self.drop_on(None, database).await
    }

    async fn exists(&self, database: &str) -> laravel::Result<bool> {
        check_database_name(database, Driver::MySql)?;
        let found = self
            .admin
            .query("SELECT COUNT(*) FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = ?")
            .bind(database)
            .scalar::<i64>()
            .await?;
        Ok(found.unwrap_or(0) > 0)
    }
}
