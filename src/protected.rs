//! The central and template databases, which are never a tenant's.
//!
//! A tenant database is refused when it is the central connection's or the template
//! connection's database. Names alone aren't enough where the server or the file system folds
//! case (MySQL with `lower_case_table_names` 1 or 2, SQLite on a case-insensitive file system),
//! so the comparison is:
//!
//! - PostgreSQL: byte for byte, as PostgreSQL compares quoted names.
//! - MySQL: without regard to ASCII case, against the configured names and the name the central
//!   connection's server reports (`DATABASE()`), and again against the spelling the server itself
//!   stores for the tenant's database (`SCHEMA_NAME` from `information_schema`), which matches
//!   with the server's own case rule.
//! - SQLite: without regard to ASCII case, and by device and inode: an existing tenant file that
//!   is the central or template file, whatever path or symlink reaches that file, is refused.
//!
//! Refusing too much is the safe side: a tenant key that differs from the central database only
//! in case can't be provisioned.

use laravel::db::Driver;

use crate::TenancyConfig;

/// Whether `a` and `b` name the same database on `driver`.
pub(crate) fn same_name(driver: Driver, a: &str, b: &str) -> bool {
    match driver {
        Driver::Postgres => a == b,
        _ => a.eq_ignore_ascii_case(b),
    }
}

/// The central and template connections' database names, as their configuration gives them.
fn configured(config: &TenancyConfig) -> Vec<String> {
    [
        crate::connections::central_database(config),
        crate::connections::database_of(&config.template_connection),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// Whether `database` is the central or the template connection's database, by name on any
/// driver, and with `ask`, on MySQL and SQLite by what the server or the file system says.
/// Registration asks only when
/// [`verify_tenant_database`](crate::TenancyConfig::verify_tenant_database) is on; provisioning
/// and dropping always ask.
///
/// # Errors
///
/// Returns an error when the server can't be asked, or an SQLite path can't be checked.
#[cfg_attr(
    not(feature = "mysql"),
    allow(clippy::unused_async, reason = "only MySQL asks the server")
)]
pub(crate) async fn is_protected(
    config: &TenancyConfig,
    database: &str,
    ask: bool,
) -> laravel::Result<bool> {
    // A schema in the central database isn't that database, whatever it's called.
    if crate::placement::schema_home(config, database)?.is_some() {
        return Ok(false);
    }
    let driver = crate::driver::tenant_driver(config)?;
    let names = configured(config);
    if names.iter().any(|name| same_name(driver, name, database)) {
        return Ok(true);
    }
    // A registered server never holds the central or template database: its fingerprint differs
    // from theirs. Only the names are compared there.
    if !ask || crate::servers::current().is_some() {
        return Ok(false);
    }
    match driver {
        #[cfg(feature = "mysql")]
        Driver::MySql | Driver::MariaDb => mysql::is_protected(config, database, names).await,
        #[cfg(feature = "sqlite")]
        Driver::Sqlite => sqlite::is_protected(config, database),
        _ => Ok(false),
    }
}

/// Fail with [`TenancyError::ProtectedDatabase`](crate::TenancyError::ProtectedDatabase) when
/// `database` is the central or template database.
///
/// # Errors
///
/// As described, or when [`is_protected`] fails.
pub(crate) async fn refuse(config: &TenancyConfig, database: &str) -> laravel::Result<()> {
    central_known(config)?;
    if is_protected(config, database, true).await? {
        return Err(crate::TenancyError::ProtectedDatabase {
            database: database.to_owned(),
        }
        .into_error());
    }
    Ok(())
}

/// On MySQL, fail unless the central connection names its database. A MySQL connection with no
/// database has none to protect, so the package can't tell the schema the application keeps its
/// central tables in (by qualified name) from a tenant's: creating, migrating or dropping a
/// tenant database is refused until the URL names one. Entering a tenant isn't affected.
///
/// # Errors
///
/// [`TenancyError::CentralDatabaseUnknown`](crate::TenancyError::CentralDatabaseUnknown).
pub(crate) fn central_known(config: &TenancyConfig) -> laravel::Result<()> {
    let driver = crate::driver::tenant_driver(config)?;
    if matches!(driver, Driver::MySql | Driver::MariaDb)
        && crate::connections::central_database(config).is_none()
    {
        return Err(crate::TenancyError::CentralDatabaseUnknown {
            connection: crate::driver::central_connection_name(config),
        }
        .into_error());
    }
    Ok(())
}

#[cfg(feature = "mysql")]
mod mysql {
    use crate::TenancyConfig;

    /// Ask the server: the central connection's own database, and the spelling the server
    /// stores for `database` (found with the server's own case rule).
    pub(super) async fn is_protected(
        config: &TenancyConfig,
        database: &str,
        mut names: Vec<String>,
    ) -> laravel::Result<bool> {
        let central = laravel::db::connection(&crate::driver::central_connection_name(config))?
            .outside_transaction();
        // REVIEW-4 suspicion 6: a MariaDB server behind a `mysql://` URL.
        crate::driver::refuse_mariadb_server(&central).await?;
        if let Some(current) = central
            .query("SELECT DATABASE() AS name")
            .scalar::<String>()
            .await?
        {
            names.push(current);
        }
        let stored: Vec<String> = central
            .query(
                "SELECT SCHEMA_NAME AS name FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = ?",
            )
            .bind(database)
            .select()
            .await?
            .iter()
            .filter_map(|row| row.try_get::<String>("name").ok())
            .collect();
        Ok(stored
            .iter()
            .chain(std::iter::once(&database.to_owned()))
            .any(|spelling| names.iter().any(|name| name.eq_ignore_ascii_case(spelling))))
    }
}

#[cfg(feature = "sqlite")]
mod sqlite {
    use std::path::Path;

    use crate::TenancyConfig;
    use crate::database::sqlite::{canonical_directory, checked_file, file_name, identity};

    /// Whether the tenant's existing file is the central or template file.
    pub(super) fn is_protected(config: &TenancyConfig, database: &str) -> laravel::Result<bool> {
        let Some(directory) = config.sqlite_directory.as_deref() else {
            return Ok(false);
        };
        let directory = canonical_directory(directory)?;
        let path = checked_file(&directory, &file_name(database, ""))?;
        let Some(tenant) = identity(&path) else {
            return Ok(false);
        };
        let connections = [
            crate::driver::central_connection_name(config),
            config.template_connection.clone(),
        ];
        Ok(connections.iter().any(|connection| {
            crate::connections::sqlite_path_of(connection)
                .as_deref()
                .and_then(|path: &Path| identity(path))
                .as_ref()
                == Some(&tenant)
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_fold_case_except_on_postgres() {
        assert!(!same_name(Driver::Postgres, "app_A", "app_a"));
        assert!(same_name(Driver::Postgres, "app_a", "app_a"));
        assert!(same_name(Driver::MySql, "app_A", "app_a"));
        assert!(same_name(Driver::Sqlite, "APP_a", "app_A"));
        assert!(!same_name(Driver::MySql, "app_a", "app_b"));
    }
}
