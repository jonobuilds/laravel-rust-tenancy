//! Creating and dropping tenant databases.

use std::future::Future;

use crate::TenancyError;

/// Creates, drops and checks tenant databases.
///
/// [`PostgresDatabaseManager`] is the shipped implementation.
pub trait TenantDatabaseManager: Send + Sync + 'static {
    /// Create the database `database`.
    ///
    /// # Errors
    ///
    /// Returns an error when the name is refused or the database can't be created, including
    /// when it already exists.
    fn create(&self, database: &str) -> impl Future<Output = laravel::Result<()>> + Send;

    /// Drop the database `database`.
    ///
    /// # Errors
    ///
    /// Returns an error when the name is refused or the database can't be dropped, including
    /// when it doesn't exist.
    fn drop(&self, database: &str) -> impl Future<Output = laravel::Result<()>> + Send;

    /// Whether the database `database` exists.
    ///
    /// # Errors
    ///
    /// Returns an error when the name is invalid or the server can't be queried.
    fn exists(&self, database: &str) -> impl Future<Output = laravel::Result<bool>> + Send;
}

/// Check that `database` is a name the package may build SQL from: 1 to 63 ASCII letters,
/// digits, `_` or `-`.
pub(crate) fn check_database_name(database: &str) -> laravel::Result<()> {
    let valid = (1..=crate::TenancyConfig::MAX_DATABASE_NAME_LEN).contains(&database.len())
        && database
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
    if valid {
        Ok(())
    } else {
        Err(TenancyError::InvalidDatabaseName {
            name: database.chars().take(64).collect(),
        }
        .into_error())
    }
}

/// Check that `database` starts with `prefix`, when a prefix is set.
pub(crate) fn check_prefix(
    action: &'static str,
    database: &str,
    prefix: Option<&str>,
) -> laravel::Result<()> {
    match prefix {
        Some(prefix) if !database.starts_with(prefix) => Err(TenancyError::OutsidePrefix {
            action,
            database: database.to_owned(),
            prefix: prefix.to_owned(),
        }
        .into_error()),
        _ => Ok(()),
    }
}

#[cfg(feature = "postgres")]
pub use self::postgres::PostgresDatabaseManager;

#[cfg(feature = "postgres")]
mod postgres {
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
    /// use laravel_tenancy::database::{PostgresDatabaseManager, TenantDatabaseManager};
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
        /// [`TenancyConfig::database_prefix`] unless that prefix is empty.
        ///
        /// # Errors
        ///
        /// Returns an error when the package isn't configured, the central connection isn't
        /// defined or isn't PostgreSQL, or the prefix is invalid.
        ///
        /// # Panics
        ///
        /// Panics outside a Laravel application context.
        pub fn from_config() -> laravel::Result<Self> {
            let (central, prefix) = with_config(|config: &TenancyConfig| {
                (
                    config.central_connection.clone(),
                    config.database_prefix.clone(),
                )
            })?;
            let admin = match central {
                Some(name) => laravel::db::connection(&name)?,
                None => laravel::db::connection(&laravel::config().database.default)?,
            };
            let manager = Self::new(admin)?;

            if prefix.is_empty() {
                Ok(manager)
            } else {
                manager.restrict_to_prefix(prefix)
            }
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
        fn check(&self, action: &'static str, database: &str) -> laravel::Result<()> {
            check_database_name(database)?;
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
            check_database_name(database)?;
            let found = self
                .admin
                .query("SELECT 1 FROM pg_database WHERE datname = $1")
                .bind(database)
                .scalar::<i32>()
                .await?;
            Ok(found.is_some())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::check_database_prefix;

    #[test]
    fn names_are_validated() {
        assert!(check_database_name("tenancy_test_acme-1").is_ok());
        for name in ["", "a\"b", "a b", "a;b", "ténant", &"a".repeat(64)] {
            assert!(check_database_name(name).is_err(), "{name:?} passed");
        }
    }

    #[test]
    fn the_prefix_guard_refuses_names_outside_it() {
        let error = check_prefix("drop", "postgres", Some("tenancy_test_")).unwrap_err();
        assert!(matches!(
            error.downcast_ref(),
            Some(TenancyError::OutsidePrefix { action: "drop", .. })
        ));
        assert!(check_prefix("drop", "tenancy_test_a", Some("tenancy_test_")).is_ok());
        assert!(check_prefix("drop", "anything", None).is_ok());
    }

    #[test]
    fn prefixes_are_validated() {
        assert!(check_database_prefix("tenancy_test_").is_ok());
        assert!(check_database_prefix("bad-prefix").is_err());
        assert!(check_database_prefix("bad\"").is_err());
    }
}
