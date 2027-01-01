//! The database driver behind tenant connections, and the rules that depend on it.
//!
//! In database-per-tenant mode the tenant driver is the template connection's driver, and the
//! central connection must use the same one: the package refuses to boot with mixed drivers.

use laravel::db::{DatabaseManager, Driver};

use crate::{Mode, TenancyConfig, TenancyError};

/// Whether this build of the package supports `driver`. MariaDB is never supported: it shares
/// MySQL's driver but not its SQL (it has its own executable comments, for one), and the package
/// isn't tested against it.
pub(crate) const fn enabled(driver: Driver) -> bool {
    match driver {
        Driver::Postgres => cfg!(feature = "postgres"),
        Driver::MySql => cfg!(feature = "mysql"),
        Driver::Sqlite => cfg!(feature = "sqlite"),
        Driver::MariaDb => false,
    }
}

/// The package feature that enables `driver`.
pub(crate) const fn feature(driver: Driver) -> &'static str {
    match driver {
        Driver::Postgres => "postgres",
        Driver::MySql | Driver::MariaDb => "mysql",
        Driver::Sqlite => "sqlite",
    }
}

/// The longest tenant database name each driver allows. PostgreSQL truncates identifiers at 63
/// bytes and MySQL refuses database names over 64 characters (names here are ASCII, so bytes and
/// characters agree). An SQLite database is a file, `{name}.sqlite`, whose name must leave room
/// for the `-journal`, `-wal`, `-shm` and lock-file suffixes within the usual 255-byte limit.
pub(crate) const fn max_database_name_len(driver: Driver) -> usize {
    match driver {
        Driver::Postgres => 63,
        Driver::MySql | Driver::MariaDb => 64,
        Driver::Sqlite => 128,
    }
}

/// The central connection's name: `central_connection`, or the application's default.
pub(crate) fn central_connection_name(config: &TenancyConfig) -> String {
    config
        .central_connection
        .clone()
        .unwrap_or_else(|| laravel::config().database.default.clone())
}

/// The driver tenant databases use: the template connection's.
pub(crate) fn tenant_driver(config: &TenancyConfig) -> laravel::Result<Driver> {
    Ok(laravel::db::manager()
        .connection(&config.template_connection)?
        .driver())
}

/// The name of `key`'s database, the tenant's own inside its
/// [placement scope](crate::placement), checked against the tenant driver's limit. Falls back to
/// PostgreSQL's limit, the strictest, when the template connection isn't defined.
pub(crate) fn database_name(
    config: &TenancyConfig,
    key: &crate::TenantKey,
) -> laravel::Result<String> {
    let driver = tenant_driver(config);
    let limit = max_database_name_len(driver.as_ref().copied().unwrap_or(Driver::Postgres));
    if let Some(name) = crate::placement::chosen_name(config, key, limit)? {
        return Ok(name);
    }
    match driver {
        Ok(driver) => config.database_name_for(key, driver),
        Err(_) => config.database_name(key),
    }
}

/// Fail unless the package supports `driver` for `connection`.
fn require_enabled(connection: &str, driver: Driver) -> laravel::Result<()> {
    if driver == Driver::MariaDb {
        return Err(TenancyError::UnsupportedDriver {
            connection: connection.to_owned(),
            driver: driver.to_string(),
        }
        .into_error());
    }
    if enabled(driver) {
        Ok(())
    } else {
        Err(TenancyError::DriverNotEnabled {
            connection: connection.to_owned(),
            driver: driver.to_string(),
            feature: feature(driver),
        }
        .into_error())
    }
}

/// The boot check for drivers.
///
/// - The central connection's driver must be one the package supports and was built with.
/// - In database-per-tenant mode, the template connection (when defined) must use the same
///   driver as the central connection, and an SQLite template needs a valid
///   [`sqlite_directory`](TenancyConfig::sqlite_directory).
pub(crate) fn check_drivers(
    manager: &DatabaseManager,
    central: &str,
    config: &TenancyConfig,
) -> laravel::Result<()> {
    let Ok(central_connection) = manager.connection(central) else {
        // An undefined central connection fails on first use, as before.
        return Ok(());
    };
    let central_driver = central_connection.driver();
    require_enabled(central, central_driver)?;
    let users = |reason: String| Err(TenancyError::MySqlTenantUsers { reason }.into_error());
    if config.mode != Mode::Database {
        if config.accounts_switched_on() || !config.sql_backstop {
            return users(
                "`tenant_database_users` (`mysql_tenant_users`) and `sql_backstop` apply to \
                 database-per-tenant mode only"
                    .to_owned(),
            );
        }
        return Ok(());
    }

    let Ok(template) = manager.connection(&config.template_connection) else {
        return Ok(());
    };
    let tenant_driver = template.driver();
    require_enabled(&config.template_connection, tenant_driver)?;
    if tenant_driver != central_driver {
        return Err(TenancyError::MixedDrivers {
            central: central_driver.to_string(),
            tenant: tenant_driver.to_string(),
        }
        .into_error());
    }
    #[cfg(feature = "sqlite")]
    if tenant_driver == Driver::Sqlite {
        crate::database::sqlite::check_template(manager, config)?;
    }
    check_login_suffix(manager, config, tenant_driver)?;
    crate::schemas::check_settings(config)?;
    #[allow(deprecated)]
    let mysql_only_switch = config.mysql_tenant_users;
    if mysql_only_switch && tenant_driver != Driver::MySql {
        return users(format!(
            "`mysql_tenant_users` needs MySQL tenant connections; they use {tenant_driver}. \
             `tenant_database_users` covers PostgreSQL too"
        ));
    }
    let accounts = config.accounts_switched_on();
    match tenant_driver {
        Driver::MySql => crate::tenant_users::check_settings(config)?,
        Driver::Postgres if accounts => crate::postgres_roles::check_settings(config)?,
        Driver::Sqlite if accounts => {
            return users(
                "`tenant_database_users` needs MySQL or PostgreSQL tenant connections; SQLite \
                 has no accounts"
                    .to_owned(),
            );
        }
        _ => {}
    }
    if !config.sql_backstop && (!accounts || tenant_driver != Driver::MySql) {
        return users(
            "`sql_backstop` can be turned off only with `tenant_database_users` (or `mysql_tenant_users`) on MySQL, where the server refuses other databases itself"
                .to_owned(),
        );
    }
    Ok(())
}

/// At boot: [`TenancyConfig::postgres_login_suffix`] is one that can be added to a role's name, and
/// the template connection's user has it, so the central role and the tenants' take one route.
fn check_login_suffix(
    manager: &DatabaseManager,
    config: &TenancyConfig,
    driver: Driver,
) -> laravel::Result<()> {
    let suffix = config.postgres_login_suffix.as_str();
    if suffix.is_empty() {
        return Ok(());
    }
    let refuse = |reason: &str| {
        Err(TenancyError::UnsupportedTemplate {
            connection: config.template_connection.clone(),
            reason: reason.to_owned(),
        }
        .into_error())
    };
    if driver != Driver::Postgres || !config.tenant_database_users {
        return refuse(
            "`postgres_login_suffix` needs PostgreSQL tenants with `tenant_database_users` on",
        );
    }
    if suffix.len() > 64
        || !suffix
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    {
        return refuse("`postgres_login_suffix` must be up to 64 letters, digits, `.`, `_` or `-`");
    }
    #[cfg(feature = "postgres")]
    {
        let user = manager
            .configuration(&config.template_connection)
            .ok()
            .and_then(|template| crate::connections::postgres_options(&template.source))
            .map_or_else(String::new, |options| options.username);
        if !user.ends_with(suffix) || user.len() == suffix.len() {
            return refuse(
                "its user name doesn't end with `postgres_login_suffix`, so tenants would be \
                 routed somewhere else",
            );
        }
    }
    let _ = manager;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_follow_each_server() {
        assert_eq!(max_database_name_len(Driver::Postgres), 63);
        assert_eq!(max_database_name_len(Driver::MySql), 64);
        assert!(!enabled(Driver::MariaDb));
    }
}

/// Whether a MySQL-protocol server's `VERSION()` is MariaDB's. The framework decides MySQL or
/// MariaDB from the connection's configuration (`mysql://` or `mariadb://`), not from the server,
/// so a MariaDB server behind a `mysql://` URL is only found by asking it.
#[cfg_attr(not(feature = "mysql"), allow(dead_code))]
pub(crate) fn is_mariadb_version(version: &str) -> bool {
    version.to_ascii_lowercase().contains("mariadb")
}

/// Fail when `connection`, a MySQL connection, reaches a MariaDB server.
///
/// # Errors
///
/// [`TenancyError::UnsupportedDriver`], or the query's error.
#[cfg(feature = "mysql")]
pub(crate) async fn refuse_mariadb_server(
    connection: &laravel::db::Connection,
) -> laravel::Result<()> {
    let version = connection
        .query("SELECT VERSION()")
        .scalar::<String>()
        .await?
        .unwrap_or_default();
    if is_mariadb_version(&version) {
        return Err(TenancyError::UnsupportedDriver {
            connection: connection.name().to_owned(),
            driver: format!("MariaDB ({version})"),
        }
        .into_error());
    }
    Ok(())
}

#[cfg(test)]
mod mariadb_tests {
    #[test]
    fn mariadb_is_told_from_its_version() {
        assert!(super::is_mariadb_version("10.11.6-MariaDB-0+deb12u1"));
        assert!(super::is_mariadb_version("11.4.2-MariaDB"));
        assert!(!super::is_mariadb_version("9.7.4"));
        assert!(!super::is_mariadb_version("8.4.3"));
    }
}

/// What the role tenant connections log in as may do beyond its tenant's database, on
/// PostgreSQL in database-per-tenant mode: whether it's a superuser, has `CREATEDB` or
/// `CREATEROLE`, or owns the central database (directly or through a role it's a member of).
/// `None` when it can do none of these, or the template isn't PostgreSQL; an error when the
/// server can't be asked.
///
/// With `tenant_database_users` on, tenants log in as roles of their own and the template's role
/// is the admin account, which needs `CREATEDB` and `CREATEROLE`: then only a superuser is
/// warned about, since the admin account owns what tenant migrations create.
///
/// The package refuses the statements these rights allow on a tenant connection, but as text: a
/// `DO` block or a function runs them unseen. See the PostgreSQL database page, "Running without a
/// role per tenant".
#[cfg(feature = "postgres")]
pub(crate) async fn postgres_role_warning(
    config: &TenancyConfig,
) -> laravel::Result<Option<String>> {
    let template = laravel::db::connection(&config.template_connection)?;
    if template.driver() != Driver::Postgres || config.mode != Mode::Database {
        return Ok(None);
    }
    let central = crate::connections::database_of(&central_connection_name(config));
    let found = template
        .query(
            "SELECT current_user::text || '|' || concat_ws(',', \
             CASE WHEN rolsuper THEN 'superuser' END, \
             CASE WHEN rolcreatedb THEN 'createdb' END, \
             CASE WHEN rolcreaterole THEN 'createrole' END, \
             CASE WHEN EXISTS (SELECT 1 FROM pg_database d WHERE d.datname = $1::text \
             AND pg_has_role(current_user, d.datdba, 'MEMBER')) THEN 'owner' END) \
             FROM pg_roles WHERE rolname = current_user",
        )
        .bind(central.clone().unwrap_or_default())
        .scalar::<String>()
        .await?
        .unwrap_or_default();
    let (role, rights) = found.split_once('|').unwrap_or((found.as_str(), ""));
    // With per-tenant roles, tenant connections don't log in as the template's role: it's the
    // admin account, and only a superuser is a risk beyond what it needs.
    if config.tenant_database_users {
        return Ok(rights
            .split(',')
            .any(|right| right == "superuser")
            .then(|| {
                format!(
                    "the template connection's role `{role}` is a superuser. With \
                 `tenant_database_users` on it is the admin account, which owns what tenant \
                 migrations create: a `SECURITY DEFINER` routine or a view a migration makes \
                 runs with superuser rights, and it owns every built-in routine. Give the \
                 template connection a role with `CREATEDB` and `CREATEROLE` only. See \
                 \"Giving each tenant its own role\" on the PostgreSQL database page of the \
                 documentation."
                )
            }));
    }
    let risks: Vec<String> = rights
        .split(',')
        .filter_map(|right| {
            Some(match right {
                "superuser" => "is a superuser, so a tenant connection can do anything on the server".to_owned(),
                "createdb" => "has CREATEDB, so with the ownership of the tenant databases it gets by creating them, a tenant connection can create, alter and drop databases, other tenants' included".to_owned(),
                "createrole" => "has CREATEROLE, so a tenant connection can create roles and change other roles".to_owned(),
                "owner" => format!(
                    "owns the central database `{}`, so a tenant connection can alter, rename or drop it",
                    central.as_deref().unwrap_or_default()
                ),
                _ => return None,
            })
        })
        .collect();
    if risks.is_empty() {
        return Ok(None);
    }
    Ok(Some(format!(
        "tenant connections on PostgreSQL log in as role `{role}`, which {}. The package refuses \
         these statements on tenant connections, but as text, not as a boundary: SQL run inside \
         a `DO` block or a function isn't seen. To fix it, turn on `tenant_database_users` \
         (PostgreSQL 16 or later): each tenant connection then logs in as a role of its own, \
         granted its own database only, and the server refuses these statements itself. Until \
         then, have the central database owned by another role. See \"Giving each tenant its \
         own role\" and \"Running without a role per tenant\" on the PostgreSQL database page \
         of the documentation.",
        risks.join("; it ")
    )))
}
