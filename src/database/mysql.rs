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
    /// The pending pool's prefix, allowed as a second prefix only on the manager the pool uses.
    pending_prefix: Option<String>,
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
            pending_prefix: None,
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
        if let Some(pending) = &self.pending_prefix
            && database.starts_with(pending.as_str())
        {
            return Ok(());
        }
        check_prefix(action, database, self.prefix.as_deref())
    }

    /// Also allow creating and dropping databases under `pending`, the pending pool's prefix:
    /// for the pool's own manager, never the one requests and commands use.
    pub(crate) fn allow_pending_prefix(mut self, pending: &str) -> laravel::Result<Self> {
        check_database_prefix(pending)?;
        if pending.is_empty() {
            return Err(TenancyError::InvalidDatabasePrefix {
                prefix: pending.to_owned(),
            }
            .into_error());
        }
        self.pending_prefix = Some(pending.to_owned());
        Ok(self)
    }

    /// Every database on the server under the pending prefix, in name order. Empty when the
    /// manager has none.
    pub(crate) async fn pending_databases(&self) -> laravel::Result<Vec<String>> {
        let Some(pending) = &self.pending_prefix else {
            return Ok(Vec::new());
        };
        let rows = self
            .admin
            .query(
                "SELECT SCHEMA_NAME AS name FROM information_schema.SCHEMATA \
                 WHERE LOWER(LEFT(SCHEMA_NAME, CHAR_LENGTH(?))) = LOWER(?) ORDER BY SCHEMA_NAME",
            )
            .bind(pending.clone())
            .bind(pending.clone())
            .select()
            .await?;
        rows.iter()
            .map(|row| row.try_get::<String>("name"))
            .collect()
    }

    /// Fail unless everything in `database` can move to another: MySQL moves tables, with their
    /// indexes and foreign keys, and nothing else.
    pub(crate) async fn check_movable(&self, database: &str) -> laravel::Result<()> {
        check_database_name(database, Driver::MySql)?;
        let fixed = self
            .admin
            .query(
                "SELECT CONCAT('view ', TABLE_NAME) AS item FROM information_schema.VIEWS \
                 WHERE TABLE_SCHEMA = ? \
                 UNION ALL SELECT CONCAT('trigger ', TRIGGER_NAME) \
                 FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = ? \
                 UNION ALL SELECT CONCAT(LOWER(ROUTINE_TYPE), ' ', ROUTINE_NAME) \
                 FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = ? \
                 UNION ALL SELECT CONCAT('event ', EVENT_NAME) \
                 FROM information_schema.EVENTS WHERE EVENT_SCHEMA = ?",
            )
            .bind(database)
            .bind(database)
            .bind(database)
            .bind(database)
            .select()
            .await?;
        let Some(first) = fixed.first() else {
            return Ok(());
        };
        Err(TenancyError::PendingDatabases {
            reason: format!(
                "on MySQL a pending database becomes a tenant's by moving its tables, and MySQL \
                 can't move the {} that the tenant migrations made. Make it in a migration for \
                 tenants outside the pool, or set `pending_pool_size` to 0",
                first.try_get::<String>("item")?
            ),
        }
        .into_error())
    }

    /// `database`'s tables, without views, in name order.
    async fn tables(&self, database: &str) -> laravel::Result<Vec<String>> {
        self.admin
            .query(
                "SELECT TABLE_NAME AS name FROM information_schema.TABLES \
                 WHERE TABLE_SCHEMA = ? AND TABLE_TYPE = 'BASE TABLE' ORDER BY TABLE_NAME",
            )
            .bind(database)
            .select()
            .await?
            .iter()
            .map(|row| row.try_get::<String>("name"))
            .collect()
    }

    /// Whether `database` exists and has no table: what a claim leaves of a pending database once
    /// its tables have moved, or of a tenant's before they have.
    pub(crate) async fn is_hollow(&self, database: &str) -> laravel::Result<bool> {
        Ok(self.exists(database).await? && self.tables(database).await?.is_empty())
    }

    /// Give the pending database `from` the tenant database's name `to`. MySQL can't rename a
    /// database, so this makes `to`, with `from`'s character set, moves every table in **one**
    /// `RENAME TABLE`, which MySQL does wholly or not at all, and drops `from`, now empty. Fails
    /// with [`TenancyError::DatabaseExists`] when `to` exists.
    pub(crate) async fn rename_pending(&self, from: &str, to: &str) -> laravel::Result<()> {
        super::check_pending_rename(
            from,
            to,
            self.prefix.as_deref(),
            self.pending_prefix.as_deref(),
            Driver::MySql,
        )?;
        self.check_movable(from).await?;
        let defaults = self
            .admin
            .query(
                "SELECT DEFAULT_CHARACTER_SET_NAME AS charset, DEFAULT_COLLATION_NAME AS coll \
                 FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = ?",
            )
            .bind(from)
            .select()
            .await?;
        let Some(defaults) = defaults.first() else {
            return Err(laravel::Error::msg(format!(
                "the pending database {from} doesn't exist"
            )));
        };
        let (charset, collation) = (
            defaults.try_get::<String>("charset")?,
            defaults.try_get::<String>("coll")?,
        );
        // Looked at first, so that one there after a lost reply is this claim's.
        if self.exists(to).await? {
            return Err(TenancyError::DatabaseExists {
                database: to.to_owned(),
            }
            .into_error());
        }
        let create = format!("CREATE DATABASE `{to}` CHARACTER SET {charset} COLLATE {collation}");
        match crate::session::rows_once(&self.admin, create).await {
            Ok(_) => {}
            Err(error) if crate::session::mysql_errno(&error) == Some(1007) => {
                return Err(TenancyError::DatabaseExists {
                    database: to.to_owned(),
                }
                .into_error());
            }
            // The tenant's claim lock is held, so nothing else made it meanwhile.
            Err(error) if laravel::db::is_lost_connection(&error) && self.is_hollow(to).await? => {}
            Err(error) => return Err(error),
        }
        // Names come from the server, and a table's may hold a backtick.
        let moves = self
            .tables(from)
            .await?
            .iter()
            .map(|table| {
                let table = table.replace('`', "``");
                format!("`{from}`.`{table}` TO `{to}`.`{table}`")
            })
            .collect::<Vec<_>>();
        if !moves.is_empty() {
            let renamed = crate::session::rows_once(
                &self.admin,
                format!("RENAME TABLE {}", moves.join(", ")),
            )
            .await;
            // A lost reply isn't a failure: all of them moved, or none did.
            if let Err(error) = renamed
                && !(laravel::db::is_lost_connection(&error) && self.is_hollow(from).await?)
            {
                let left = match self.is_hollow(to).await {
                    Ok(true) => self.drop(to).await.err(),
                    Ok(false) => None,
                    Err(left) => Some(left),
                };
                return Err(match left {
                    None => error,
                    Some(left) => error.context(format!(
                        "the empty database `{to}` COULDN'T BE DROPPED after this ({left}). Drop \
                         it: nothing uses it, and the tenant can't be provisioned until it's gone"
                    )),
                });
            }
        }
        if let Err(error) = self.drop(from).await {
            tracing::warn!(
                target: "laravel_rust_tenancy",
                "the pending database {from} was claimed as {to}, and is empty, but couldn't be \
                 dropped ({error}): drop it by hand"
            );
        }
        Ok(())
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
