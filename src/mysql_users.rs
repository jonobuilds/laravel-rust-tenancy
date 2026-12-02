//! A MySQL user per tenant database, behind
//! [`TenancyConfig::mysql_tenant_users`](crate::TenancyConfig::mysql_tenant_users).
//!
//! Without it, every MySQL tenant connection logs in as the template connection's user, which
//! can name any database it was granted; the package's SQL backstop refuses the statements it
//! recognises as reaching another database, but that's a backstop, not a boundary. With it:
//!
//! - provisioning creates a user for the tenant's database, named
//!   [`mysql_tenant_user_prefix`](crate::TenancyConfig::mysql_tenant_user_prefix) plus 12
//!   random letters and digits, with a random 40-character password, and grants it **that
//!   database only**;
//! - the tenant's connection logs in as that user, so the server itself refuses any other
//!   database, the central one included;
//! - deprovisioning drops the user;
//! - `tenants:db-users` creates users for tenants provisioned before the setting was on, and
//!   rotates passwords.
//!
//! # Where the credentials live
//!
//! In the central `tenant_database_users` table ([`migrations`]): the tenant key, the user name,
//! and the password **encrypted** with the application key (`laravel::crypt`, AES-256 with a
//! MAC). Decryption also tries `APP_PREVIOUS_KEYS`, so the application key can be rotated
//! without losing them. A password derived from the application key would need a keyed hash
//! the framework doesn't offer publicly, and would change whenever the key does.
//!
//! The central database therefore holds the means to log in as every tenant's user, as it holds
//! the template user's credentials already: protect it accordingly.

use laravel::db::AnyConnection;
use laravel::db::sqlx::AssertSqlSafe;

use crate::config::with_config;
use crate::{TenancyConfig, TenancyError, TenantKey};

/// Characters of randomness after the user name prefix.
const USER_SUFFIX: usize = 12;
/// The longest user name MySQL accepts.
const MAX_USER: usize = 32;

/// The migration that creates the central `tenant_database_users` table. Register it with
/// `Application::configure().with_migrations(..)` when
/// [`mysql_tenant_users`](crate::TenancyConfig::mysql_tenant_users) is on.
#[must_use]
pub fn migrations() -> laravel::db::Migrations {
    laravel::db::migrations!("src/mysql_users/migrations")
}

/// A tenant's database user, as stored.
#[derive(Clone)]
pub(crate) struct Credentials {
    pub(crate) username: String,
    pub(crate) password: String,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("username", &self.username)
            .finish_non_exhaustive()
    }
}

/// Whether tenant connections use their own MySQL user.
pub(crate) fn enabled(config: &TenancyConfig) -> bool {
    config.mysql_tenant_users && config.mode == crate::Mode::Database
}

/// Fail unless the settings can work: MySQL tenant connections, a valid prefix and host.
pub(crate) fn check_settings(config: &TenancyConfig) -> laravel::Result<()> {
    if !enabled(config) {
        return Ok(());
    }
    let refuse = |reason: String| Err(TenancyError::MySqlTenantUsers { reason }.into_error());
    let prefix = &config.mysql_tenant_user_prefix;
    if prefix.is_empty()
        || prefix.len() + USER_SUFFIX > MAX_USER
        || !prefix
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        return refuse(format!(
            "`mysql_tenant_user_prefix` must be 1 to {} lowercase letters, digits or `_`",
            MAX_USER - USER_SUFFIX
        ));
    }
    let host = &config.mysql_tenant_user_host;
    if host.is_empty()
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'%' | b'_' | b':'))
    {
        return refuse(
            "`mysql_tenant_user_host` must be a host, an address or a pattern such as `%`"
                .to_owned(),
        );
    }
    Ok(())
}

/// The central connection, for the credentials table and the account statements.
fn central() -> laravel::Result<AnyConnection> {
    let name = with_config(crate::driver::central_connection_name)?;
    Ok(laravel::db::connection(&name)?.outside_transaction())
}

/// `key`'s stored credentials, decrypted, or `None` when it has no user.
pub(crate) async fn credentials(key: &TenantKey) -> laravel::Result<Option<Credentials>> {
    let row = central()?
        .query(
            "SELECT tenant_key, username, password FROM tenant_database_users WHERE tenant_key = ?",
        )
        .bind(key.as_str())
        .select_one()
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    // Exactly this key's row, whatever the column's collation.
    if row.try_get::<String>("tenant_key")? != key.as_str() {
        return Err(TenancyError::MySqlTenantUsers {
            reason: format!("the credentials row found for tenant `{key}` has another key"),
        }
        .into_error());
    }
    let username = checked_username(row.try_get("username")?)?;
    let encrypted: String = row.try_get("password")?;
    let password = laravel::crypt::decrypt_string(&encrypted).map_err(|error| {
        TenancyError::MySqlTenantUsers {
            reason: format!("tenant `{key}`'s database password can't be decrypted: {error}"),
        }
        .into_error()
    })?;
    Ok(Some(Credentials { username, password }))
}

/// `key`'s stored user name, without its password: dropping an account needs only the name, and
/// must work when the password can't be decrypted. `None` when it has no row.
async fn username(key: &TenantKey) -> laravel::Result<Option<String>> {
    let row = central()?
        .query("SELECT tenant_key, username FROM tenant_database_users WHERE tenant_key = ?")
        .bind(key.as_str())
        .select_one()
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    if row.try_get::<String>("tenant_key")? != key.as_str() {
        return Err(TenancyError::MySqlTenantUsers {
            reason: format!("the credentials row found for tenant `{key}` has another key"),
        }
        .into_error());
    }
    Ok(Some(checked_username(row.try_get("username")?)?))
}

/// A user name read from the credentials table, before it's put in a statement: only ASCII
/// letters, digits and `_`, as the package makes them, and at most 32 characters.
fn checked_username(username: String) -> laravel::Result<String> {
    if (1..=MAX_USER).contains(&username.len())
        && username
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        Ok(username)
    } else {
        Err(TenancyError::MySqlTenantUsers {
            reason: "a stored MySQL user name isn't one the package makes".to_owned(),
        }
        .into_error())
    }
}

/// Every credentials row's tenant key and user name, for `tenants:doctor`.
pub(crate) async fn listed() -> laravel::Result<Vec<(String, String)>> {
    let rows = central()?
        .query("SELECT tenant_key, username FROM tenant_database_users ORDER BY tenant_key")
        .select()
        .await?;
    rows.iter()
        .map(|row| Ok((row.try_get("tenant_key")?, row.try_get("username")?)))
        .collect()
}

/// `key`'s credentials, failing closed when it has none.
pub(crate) async fn require(key: &TenantKey) -> laravel::Result<Credentials> {
    credentials(key).await?.ok_or_else(|| {
        TenancyError::MySqlTenantUsers {
            reason: format!(
                "tenant `{key}` has no MySQL user; run `tenants:db-users --tenant={key}`"
            ),
        }
        .into_error()
    })
}

/// The account clause for `username` on the configured host: `'name'@'host'`. Both are
/// validated: the name is the prefix and random letters and digits, the host checked by
/// [`check_settings`].
fn account(username: &str, host: &str) -> String {
    format!("'{username}'@'{host}'")
}

/// `database` for a `GRANT … ON`: backtick-quoted, with `_` and `%` escaped so they aren't
/// wildcards. The name is validated ASCII letters, digits, `_` and `-`.
fn grant_target(database: &str) -> String {
    let escaped = database
        .replace('\\', "\\\\")
        .replace('_', "\\_")
        .replace('%', "\\%");
    format!("`{escaped}`.*")
}

/// The shortest generated password accepted: MySQL's default
/// `generated_random_password_length`. A server set lower is refused.
const MIN_GENERATED_PASSWORD: usize = 20;

/// Run `sql`, a `CREATE USER` or `ALTER USER` with `IDENTIFIED BY RANDOM PASSWORD`, and return
/// the password the server generated. The statement's text holds no secret, so query listeners,
/// hooks and logs never see the password: it comes back only in the result row, which they
/// aren't given.
async fn generated_password(admin: &AnyConnection, sql: String) -> laravel::Result<String> {
    let rows = admin.query(AssertSqlSafe(sql)).select().await?;
    let password = rows
        .first()
        .and_then(|row| row.try_get::<String>("generated password").ok())
        .ok_or_else(|| {
            TenancyError::MySqlTenantUsers {
                reason: "the server didn't return the generated password".to_owned(),
            }
            .into_error()
        })?;
    if password.chars().count() < MIN_GENERATED_PASSWORD {
        return Err(TenancyError::MySqlTenantUsers {
            reason: format!(
                "the server generates passwords shorter than {MIN_GENERATED_PASSWORD} characters; \
                 raise `generated_random_password_length`"
            ),
        }
        .into_error());
    }
    Ok(password)
}

/// Create a user for `key`'s `database`, grant it that database only, and store the
/// credentials. Does nothing when `key` already has one.
pub(crate) async fn create(key: &TenantKey, database: &str) -> laravel::Result<bool> {
    let config = with_config(Clone::clone)?;
    check_settings(&config)?;
    if credentials(key).await?.is_some() {
        return Ok(false);
    }
    crate::database::check_database_name(database, laravel::db::Driver::MySql)?;
    let username = format!(
        "{}{}",
        config.mysql_tenant_user_prefix,
        laravel::str::random(USER_SUFFIX).to_ascii_lowercase()
    );
    let account = account(&username, &config.mysql_tenant_user_host);
    let admin = central()?;
    // Letters, digits and the validated host only: no quote can be closed. The server makes the
    // password, so the statement carries none (R5-8).
    let created = generated_password(
        &admin,
        format!("CREATE USER {account} IDENTIFIED BY RANDOM PASSWORD"),
    )
    .await;
    let password = match created {
        Ok(password) => password,
        Err(error) => {
            let _ = admin
                .query(AssertSqlSafe(format!("DROP USER IF EXISTS {account}")))
                .unprepared()
                .await;
            return Err(error);
        }
    };
    let granted = async {
        admin
            .query(AssertSqlSafe(format!(
                "GRANT ALL PRIVILEGES ON {} TO {account}",
                grant_target(database)
            )))
            .unprepared()
            .await?;
        let encrypted = laravel::crypt::encrypt_string(&password)?;
        admin
            .query(
                "INSERT INTO tenant_database_users (tenant_key, username, password, created_at) \
                 VALUES (?, ?, ?, CURRENT_TIMESTAMP)",
            )
            .bind(key.as_str())
            .bind(username.clone())
            .bind(encrypted)
            .statement()
            .await?;
        Ok::<_, laravel::Error>(())
    }
    .await;
    if let Err(error) = granted {
        // Leave nothing half made.
        let _ = admin
            .query(AssertSqlSafe(format!("DROP USER IF EXISTS {account}")))
            .unprepared()
            .await;
        return Err(error);
    }
    Ok(true)
}

/// Drop `key`'s user, if it has one, with its grants, and forget its credentials. Reads only
/// the user name, so a password that can't be decrypted doesn't keep the account.
pub(crate) async fn drop(key: &TenantKey) -> laravel::Result<bool> {
    let config = with_config(Clone::clone)?;
    let Some(username) = username(key).await? else {
        return Ok(false);
    };
    let admin = central()?;
    // `DROP USER` removes the account's privileges with it.
    admin
        .query(AssertSqlSafe(format!(
            "DROP USER IF EXISTS {}",
            account(&username, &config.mysql_tenant_user_host)
        )))
        .unprepared()
        .await?;
    admin
        .query("DELETE FROM tenant_database_users WHERE tenant_key = ?")
        .bind(key.as_str())
        .statement()
        .await?;
    Ok(true)
}

/// Give `key`'s user a new password. The old one keeps working (`RETAIN CURRENT PASSWORD`)
/// until [`discard_old`], so connections other processes open meanwhile still log in.
pub(crate) async fn rotate(key: &TenantKey) -> laravel::Result<()> {
    let config = with_config(Clone::clone)?;
    let credentials = require(key).await?;
    let admin = central()?;
    let password = generated_password(
        &admin,
        format!(
            "ALTER USER {} IDENTIFIED BY RANDOM PASSWORD RETAIN CURRENT PASSWORD",
            account(&credentials.username, &config.mysql_tenant_user_host)
        ),
    )
    .await?;
    let encrypted = laravel::crypt::encrypt_string(&password)?;
    admin
        .query(
            "UPDATE tenant_database_users SET password = ?, rotated_at = CURRENT_TIMESTAMP \
             WHERE tenant_key = ?",
        )
        .bind(encrypted)
        .bind(key.as_str())
        .statement()
        .await?;
    Ok(())
}

/// Stop `key`'s user's previous password working, after a [`rotate`].
pub(crate) async fn discard_old(key: &TenantKey) -> laravel::Result<()> {
    let config = with_config(Clone::clone)?;
    let credentials = require(key).await?;
    central()?
        .query(AssertSqlSafe(format!(
            "ALTER USER {} DISCARD OLD PASSWORD",
            account(&credentials.username, &config.mysql_tenant_user_host)
        )))
        .unprepared()
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::grant_target;

    #[test]
    fn grant_targets_escape_wildcards() {
        assert_eq!(grant_target("tenant_acme"), "`tenant\\_acme`.*");
        assert_eq!(grant_target("tenant-a_b"), "`tenant-a\\_b`.*");
    }
}
