//! Creating and dropping tenant databases, on PostgreSQL, MySQL or SQLite.
//!
//! [`AnyDatabaseManager::from_config`] picks the manager for the template connection's driver,
//! restricted to [`TenancyConfig::database_prefix`](crate::TenancyConfig::database_prefix). The
//! package's console commands, [`Tenants::provision`](crate::Tenants::provision) and the testing
//! helpers all use it.

use std::future::Future;

use laravel::db::Driver;

use crate::TenancyError;

/// Creates, drops and checks tenant databases.
///
/// The shipped implementations are [`PostgresDatabaseManager`], [`MySqlDatabaseManager`] and
/// [`SqliteDatabaseManager`], each behind its driver's feature, and [`AnyDatabaseManager`], which
/// holds whichever one the application's template connection needs.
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

/// Check that `database` is a name the package may build SQL or a file name from: 1 to the
/// driver's limit of ASCII letters, digits, `_` or `-`. No quote, separator, `.` or space can get
/// through, so quoting the name can't be escaped and it can't leave a directory.
pub(crate) fn check_database_name(database: &str, driver: Driver) -> laravel::Result<()> {
    let valid = (1..=crate::driver::max_database_name_len(driver)).contains(&database.len())
        && database
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
    if valid {
        Ok(())
    } else {
        Err(TenancyError::InvalidDatabaseName {
            name: database.chars().take(128).collect(),
        }
        .into_error())
    }
}

/// Check, for the pending pool's manager, that `from` is a pending database (it starts with
/// `pending`) and `to` a tenant database (it starts with `prefix`), both valid names: the only
/// rename the package makes.
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
pub(crate) fn check_pending_rename(
    from: &str,
    to: &str,
    prefix: Option<&str>,
    pending: Option<&str>,
    driver: Driver,
) -> laravel::Result<()> {
    check_database_name(from, driver)?;
    check_database_name(to, driver)?;
    let Some(pending) = pending else {
        return Err(laravel::Error::msg(
            "only the pending pool's manager renames databases",
        ));
    };
    check_prefix("rename", from, Some(pending))?;
    check_prefix("rename into", to, prefix)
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

#[cfg(feature = "mysql")]
mod mysql;
#[cfg(feature = "postgres")]
mod postgres;

#[cfg(feature = "postgres")]
pub(crate) use postgres::grant_if_role_exists;

/// Whether `error` is a new PostgreSQL database that couldn't be closed to `PUBLIC` nor dropped
/// again, which callers report as it is.
pub(crate) fn left_open(error: &laravel::Error) -> bool {
    #[cfg(feature = "postgres")]
    {
        postgres::left_open(error)
    }
    #[cfg(not(feature = "postgres"))]
    {
        let _ = error;
        false
    }
}

/// A database that `create` may have made: the connection was lost while it was created, and it
/// exists now. On PostgreSQL it's closed to `PUBLIC`, as a new one is.
#[cfg(any(feature = "postgres", feature = "mysql"))]
#[derive(Debug)]
struct MaybeCreated(String);

#[cfg(any(feature = "postgres", feature = "mysql"))]
impl std::fmt::Display for MaybeCreated {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the connection was lost while the database `{}` was created, and it exists now: \
             whether this call made it can't be told",
            self.0
        )
    }
}

#[cfg(any(feature = "postgres", feature = "mysql"))]
impl std::error::Error for MaybeCreated {}

#[cfg(any(feature = "postgres", feature = "mysql"))]
fn maybe_created_error(database: &str) -> laravel::Error {
    laravel::Error::new(500, MaybeCreated(database.to_owned()))
}

/// Whether `error` is from a `create` that may have made the database: the caller may know who
/// else could have.
pub(crate) fn maybe_created(error: &laravel::Error) -> bool {
    #[cfg(any(feature = "postgres", feature = "mysql"))]
    {
        error.downcast_ref::<MaybeCreated>().is_some()
    }
    #[cfg(not(any(feature = "postgres", feature = "mysql")))]
    {
        let _ = error;
        false
    }
}

#[cfg(feature = "sqlite")]
pub(crate) mod sqlite;

#[cfg(feature = "mysql")]
pub use self::mysql::MySqlDatabaseManager;
#[cfg(feature = "postgres")]
pub use self::postgres::PostgresDatabaseManager;
#[cfg(feature = "sqlite")]
pub use self::sqlite::SqliteDatabaseManager;

#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
pub use self::any::AnyDatabaseManager;

#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
mod any {
    use laravel::db::Driver;

    use super::TenantDatabaseManager;
    use crate::TenancyError;
    use crate::config::with_config;

    /// The tenant database manager for the application's tenant driver: the template
    /// connection's. Build it with [`from_config`](Self::from_config).
    ///
    /// ```no_run
    /// use laravel_rust_tenancy::database::{AnyDatabaseManager, TenantDatabaseManager};
    ///
    /// # async fn example() -> laravel::Result<()> {
    /// let manager = AnyDatabaseManager::from_config()?;
    ///
    /// if !manager.exists("tenant_acme").await? {
    ///     manager.create("tenant_acme").await?;
    /// }
    /// # Ok(()) }
    /// ```
    #[derive(Debug, Clone)]
    #[non_exhaustive]
    pub enum AnyDatabaseManager {
        /// A PostgreSQL server.
        #[cfg(feature = "postgres")]
        Postgres(super::PostgresDatabaseManager),
        /// A MySQL server.
        #[cfg(feature = "mysql")]
        MySql(super::MySqlDatabaseManager),
        /// SQLite files in a directory.
        #[cfg(feature = "sqlite")]
        Sqlite(super::SqliteDatabaseManager),
    }

    impl AnyDatabaseManager {
        /// The manager for the template connection's driver, restricted to
        /// [`TenancyConfig::database_prefix`](crate::TenancyConfig::database_prefix). PostgreSQL
        /// and MySQL run their statements on the central connection; SQLite works in
        /// [`TenancyConfig::sqlite_directory`](crate::TenancyConfig::sqlite_directory).
        ///
        /// # Errors
        ///
        /// Returns an error when the package isn't configured, the template connection isn't
        /// defined, its driver isn't enabled in this build, or the driver's manager can't be
        /// built from the configuration.
        ///
        /// # Panics
        ///
        /// Panics outside a Laravel application context.
        pub fn from_config() -> laravel::Result<Self> {
            let config = with_config(Clone::clone)?;
            let driver = crate::driver::tenant_driver(&config)?;
            match driver {
                #[cfg(feature = "postgres")]
                Driver::Postgres => Ok(Self::Postgres(
                    super::PostgresDatabaseManager::from_config()?,
                )),
                #[cfg(feature = "mysql")]
                Driver::MySql => Ok(Self::MySql(super::MySqlDatabaseManager::from_config()?)),
                #[cfg(feature = "sqlite")]
                Driver::Sqlite => Ok(Self::Sqlite(super::SqliteDatabaseManager::from_config()?)),
                other => Err(TenancyError::DriverNotEnabled {
                    connection: config.template_connection.clone(),
                    driver: other.to_string(),
                    feature: crate::driver::feature(other),
                }
                .into_error()),
            }
        }

        /// The driver the manager is for.
        #[must_use]
        pub const fn driver(&self) -> Driver {
            match self {
                #[cfg(feature = "postgres")]
                Self::Postgres(_) => Driver::Postgres,
                #[cfg(feature = "mysql")]
                Self::MySql(_) => Driver::MySql,
                #[cfg(feature = "sqlite")]
                Self::Sqlite(_) => Driver::Sqlite,
            }
        }

        /// The bytes the database `database` takes, or `None` when it doesn't exist: on
        /// PostgreSQL `pg_database_size`; on MySQL its tables' and indexes' sizes as
        /// `information_schema.TABLES` estimates them, which the server caches for
        /// `information_schema_stats_expiry` (a day by default); on SQLite its file and
        /// write-ahead log.
        ///
        /// # Errors
        ///
        /// Returns an error when the name is invalid or the server or file can't be read.
        #[cfg_attr(
            not(any(feature = "postgres", feature = "mysql")),
            allow(
                clippy::unused_async,
                clippy::unused_async_trait_impl,
                reason = "SQLite reads file sizes without waiting"
            )
        )]
        pub async fn size(&self, database: &str) -> laravel::Result<Option<u64>> {
            match self {
                #[cfg(feature = "postgres")]
                Self::Postgres(manager) => manager.size(database).await,
                #[cfg(feature = "mysql")]
                Self::MySql(manager) => manager.size(database).await,
                #[cfg(feature = "sqlite")]
                Self::Sqlite(manager) => manager.size(database),
            }
        }

        /// Every database under the manager's prefix: on PostgreSQL and MySQL those the central
        /// user can see on the server, on SQLite the files in the directory.
        #[cfg_attr(
            not(any(feature = "postgres", feature = "mysql")),
            allow(
                clippy::unused_async,
                clippy::unused_async_trait_impl,
                reason = "SQLite lists files without waiting"
            )
        )]
        pub(crate) async fn prefixed_databases(&self) -> laravel::Result<Vec<String>> {
            match self {
                #[cfg(feature = "postgres")]
                Self::Postgres(manager) => manager.prefixed_databases().await,
                #[cfg(feature = "mysql")]
                Self::MySql(manager) => manager.prefixed_databases().await,
                #[cfg(feature = "sqlite")]
                Self::Sqlite(manager) => manager.prefixed_databases(),
            }
        }

        /// [`from_config`](Self::from_config), also allowed to create and drop databases under
        /// [`pending_database_prefix`](crate::TenancyConfig::pending_database_prefix), and to
        /// rename one into the tenant prefix: the pending pool's own manager.
        pub(crate) fn for_pending() -> laravel::Result<Self> {
            let pending = with_config(|config| config.pending_database_prefix.clone())?;
            Ok(match Self::from_config()? {
                #[cfg(feature = "postgres")]
                Self::Postgres(manager) => Self::Postgres(manager.allow_pending_prefix(&pending)?),
                #[cfg(feature = "mysql")]
                Self::MySql(manager) => Self::MySql(manager.allow_pending_prefix(&pending)?),
                #[cfg(feature = "sqlite")]
                Self::Sqlite(manager) => Self::Sqlite(manager.allow_pending_prefix(&pending)?),
            })
        }

        /// Fail unless the pending database `name` holds only what a claim can move to another
        /// name. Only MySQL moves tables: PostgreSQL and SQLite rename the database itself.
        #[allow(
            clippy::unused_async,
            clippy::unused_async_trait_impl,
            reason = "only MySQL asks the server"
        )]
        pub(crate) async fn check_movable(&self, name: &str) -> laravel::Result<()> {
            match self {
                #[cfg(feature = "mysql")]
                Self::MySql(manager) => manager.check_movable(name).await,
                #[allow(unreachable_patterns, reason = "a build with only some drivers")]
                _ => {
                    let _ = name;
                    Ok(())
                }
            }
        }

        /// Whether `name` is the empty half of a MySQL claim that stopped: a database without a
        /// table. Never on PostgreSQL or SQLite, whose rename leaves no database behind.
        #[allow(
            clippy::unused_async,
            clippy::unused_async_trait_impl,
            reason = "only MySQL asks the server"
        )]
        pub(crate) async fn is_hollow(&self, name: &str) -> laravel::Result<bool> {
            match self {
                #[cfg(feature = "mysql")]
                Self::MySql(manager) => manager.is_hollow(name).await,
                #[allow(unreachable_patterns, reason = "a build with only some drivers")]
                _ => {
                    let _ = name;
                    Ok(false)
                }
            }
        }

        /// Rename the pending database `from` to the tenant database `to`: see
        /// [`for_pending`](Self::for_pending).
        pub(crate) async fn rename_pending(&self, from: &str, to: &str) -> laravel::Result<()> {
            match self {
                #[cfg(feature = "postgres")]
                Self::Postgres(manager) => manager.rename_pending(from, to).await,
                #[cfg(feature = "sqlite")]
                Self::Sqlite(manager) => manager.rename_pending(from, to).await,
                #[cfg(feature = "mysql")]
                Self::MySql(manager) => manager.rename_pending(from, to).await,
            }
        }

        /// Every database under the pending prefix: see [`for_pending`](Self::for_pending).
        #[cfg_attr(
            not(any(feature = "postgres", feature = "mysql")),
            allow(
                clippy::unused_async,
                clippy::unused_async_trait_impl,
                reason = "SQLite lists files without waiting"
            )
        )]
        pub(crate) async fn pending_databases(&self) -> laravel::Result<Vec<String>> {
            match self {
                #[cfg(feature = "postgres")]
                Self::Postgres(manager) => manager.pending_databases().await,
                #[cfg(feature = "sqlite")]
                Self::Sqlite(manager) => manager.pending_databases(),
                #[cfg(feature = "mysql")]
                Self::MySql(manager) => manager.pending_databases().await,
            }
        }

        /// Whether a claim stopped half-way through renaming the pending database `from` to
        /// `to`: one SQLite file under both names. Never on PostgreSQL, whose rename is one
        /// statement; on MySQL see [`is_hollow`](Self::is_hollow).
        #[cfg_attr(
            not(feature = "sqlite"),
            allow(clippy::unnecessary_wraps, reason = "fallible on SQLite only")
        )]
        pub(crate) fn half_renamed(&self, from: &str, to: &str) -> laravel::Result<bool> {
            match self {
                #[cfg(feature = "sqlite")]
                Self::Sqlite(manager) => manager.half_renamed(from, to),
                #[allow(unreachable_patterns, reason = "a build with only some drivers")]
                _ => {
                    let _ = (from, to);
                    Ok(false)
                }
            }
        }

        /// Finish a rename [`half_renamed`](Self::half_renamed) found: `true` when it was.
        #[cfg_attr(
            not(feature = "sqlite"),
            allow(clippy::unnecessary_wraps, reason = "fallible on SQLite only")
        )]
        pub(crate) fn finish_rename(&self, from: &str, to: &str) -> laravel::Result<bool> {
            match self {
                #[cfg(feature = "sqlite")]
                Self::Sqlite(manager) => manager.finish_rename(from, to),
                #[allow(unreachable_patterns, reason = "a build with only some drivers")]
                _ => {
                    let _ = (from, to);
                    Ok(false)
                }
            }
        }

        /// Drop `database` in one attempt, sent on `session` when there is one: for
        /// [`DropLock`](crate::drop_lock::DropLock), whose session it may be.
        pub(crate) async fn drop_on(
            &self,
            session: Option<&laravel::db::Connection>,
            database: &str,
        ) -> laravel::Result<()> {
            match self {
                #[cfg(feature = "postgres")]
                Self::Postgres(manager) => manager.drop_on(session, database).await,
                #[cfg(feature = "mysql")]
                Self::MySql(manager) => manager.drop_on(session, database).await,
                #[cfg(feature = "sqlite")]
                Self::Sqlite(manager) => {
                    let _ = session;
                    manager.drop(database).await
                }
            }
        }

        /// Make `database`, sent once, on `session`: for
        /// [`DropLock`](crate::drop_lock::DropLock), whose session it is.
        #[cfg(any(feature = "postgres", feature = "mysql"))]
        pub(crate) async fn create_on(
            &self,
            session: &laravel::db::Connection,
            database: &str,
        ) -> laravel::Result<()> {
            match self {
                #[cfg(feature = "postgres")]
                Self::Postgres(manager) => manager.create_on(session, database).await,
                #[cfg(feature = "mysql")]
                Self::MySql(manager) => manager.create_on(session, database).await,
                #[cfg(feature = "sqlite")]
                Self::Sqlite(manager) => {
                    let _ = session;
                    manager.create(database).await
                }
            }
        }

        /// The error for `database`, which exists after the reply to creating it was lost: see
        /// [`maybe_created`]. On PostgreSQL it's closed first.
        #[cfg(any(feature = "postgres", feature = "mysql"))]
        #[cfg_attr(
            not(feature = "postgres"),
            allow(
                clippy::unused_async,
                clippy::unused_async_trait_impl,
                reason = "only PostgreSQL has something to close"
            )
        )]
        pub(crate) async fn maybe_made(&self, database: &str) -> laravel::Error {
            match self {
                #[cfg(feature = "postgres")]
                Self::Postgres(manager) => manager.maybe_made(database).await,
                #[allow(unreachable_patterns, reason = "a build with only some drivers")]
                _ => super::maybe_created_error(database),
            }
        }

        /// The waits between attempts at a drop that failed because the database
        /// [is in use](Self::is_in_use).
        pub(crate) const fn drop_backoff(&self) -> &'static [std::time::Duration] {
            match self {
                #[cfg(feature = "postgres")]
                Self::Postgres(_) => &super::postgres::DROP_BACKOFF,
                #[allow(unreachable_patterns, reason = "a build with only some drivers")]
                _ => &[],
            }
        }

        /// Whether `error` is the server refusing a drop because another session is connected.
        pub(crate) fn is_in_use(&self, error: &laravel::Error) -> bool {
            match self {
                #[cfg(feature = "postgres")]
                Self::Postgres(_) => super::postgres::is_in_use(error),
                #[allow(unreachable_patterns, reason = "a build with only some drivers")]
                _ => {
                    let _ = error;
                    false
                }
            }
        }

        /// The prefix the manager is restricted to, if any.
        #[must_use]
        pub fn prefix(&self) -> Option<&str> {
            match self {
                #[cfg(feature = "postgres")]
                Self::Postgres(manager) => manager.prefix(),
                #[cfg(feature = "mysql")]
                Self::MySql(manager) => manager.prefix(),
                #[cfg(feature = "sqlite")]
                Self::Sqlite(manager) => manager.prefix(),
            }
        }
    }

    impl TenantDatabaseManager for AnyDatabaseManager {
        async fn create(&self, database: &str) -> laravel::Result<()> {
            match self {
                #[cfg(feature = "postgres")]
                Self::Postgres(manager) => manager.create(database).await,
                #[cfg(feature = "mysql")]
                Self::MySql(manager) => manager.create(database).await,
                #[cfg(feature = "sqlite")]
                Self::Sqlite(manager) => manager.create(database).await,
            }
        }

        async fn drop(&self, database: &str) -> laravel::Result<()> {
            match self {
                #[cfg(feature = "postgres")]
                Self::Postgres(manager) => manager.drop(database).await,
                #[cfg(feature = "mysql")]
                Self::MySql(manager) => manager.drop(database).await,
                #[cfg(feature = "sqlite")]
                Self::Sqlite(manager) => manager.drop(database).await,
            }
        }

        async fn exists(&self, database: &str) -> laravel::Result<bool> {
            match self {
                #[cfg(feature = "postgres")]
                Self::Postgres(manager) => manager.exists(database).await,
                #[cfg(feature = "mysql")]
                Self::MySql(manager) => manager.exists(database).await,
                #[cfg(feature = "sqlite")]
                Self::Sqlite(manager) => manager.exists(database).await,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::check_database_prefix;

    #[test]
    fn names_are_validated() {
        for driver in [Driver::Postgres, Driver::MySql, Driver::Sqlite] {
            assert!(check_database_name("tenancy_test_acme-1", driver).is_ok());
            for name in [
                "",
                "a\"b",
                "a`b",
                "a b",
                "a;b",
                "a/b",
                "..",
                "a.b",
                "a\\b",
                "ténant",
                &"a".repeat(129),
            ] {
                assert!(
                    check_database_name(name, driver).is_err(),
                    "{name:?} passed"
                );
            }
        }
        assert!(check_database_name(&"a".repeat(64), Driver::Postgres).is_err());
        assert!(check_database_name(&"a".repeat(64), Driver::MySql).is_ok());
        assert!(check_database_name(&"a".repeat(65), Driver::MySql).is_err());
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
