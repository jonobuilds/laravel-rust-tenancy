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
#[cfg(feature = "mysql")]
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
#[cfg(feature = "mysql")]
const MIN_GENERATED_PASSWORD: usize = 20;

/// The central connection's account statements (`CREATE USER`, `ALTER USER`, `DROP USER`,
/// `GRANT`), on a connection of their own, sent as text.
///
/// They're never prepared: MySQL 8.4 and 9.7 mishandle `ALTER USER … IDENTIFIED BY RANDOM PASSWORD
/// RETAIN CURRENT PASSWORD` executed again from one prepared statement (V5-2: the third
/// execution returns a password the account doesn't accept, the fourth leaves it with an empty
/// one), and a prepared statement the driver caches is executed again whenever the same text
/// runs on the same connection. Sent as text, each one is parsed afresh. The connection is a
/// native one detached from the pool, so query listeners and hooks aren't given the statements,
/// and the generated password comes back only in the result row, which nothing logs.
#[cfg(feature = "mysql")]
struct Admin(laravel::db::sqlx::MySqlConnection);

#[cfg(feature = "mysql")]
impl Admin {
    async fn open() -> laravel::Result<Self> {
        let central = central()?;
        let typed = central.typed::<laravel::db::sqlx::MySql>()?;
        Ok(Self(typed.acquire().await?.detach()))
    }

    /// Run `sql` as text.
    async fn run(&mut self, sql: String) -> laravel::Result<()> {
        laravel::db::sqlx::raw_sql(AssertSqlSafe(sql))
            .execute(&mut self.0)
            .await?;
        Ok(())
    }

    /// Run `sql`, a `CREATE USER` or `ALTER USER` with `IDENTIFIED BY RANDOM PASSWORD`, as text,
    /// and return the password the server generated. The statement's text holds no secret.
    async fn generated(&mut self, sql: String) -> laravel::Result<String> {
        use laravel::db::sqlx::Row as _;
        let rows = laravel::db::sqlx::raw_sql(AssertSqlSafe(sql))
            .fetch_all(&mut self.0)
            .await?;
        let password = rows
            .first()
            .and_then(|row| row.try_get::<String, _>("generated password").ok())
            .ok_or_else(|| refusal("the server didn't return the generated password"))?;
        if password.chars().count() < MIN_GENERATED_PASSWORD {
            return Err(refusal(&format!(
                "the server generates passwords shorter than {MIN_GENERATED_PASSWORD} characters; \
                 raise `generated_random_password_length`"
            )));
        }
        Ok(password)
    }

    /// Make `password` `account`'s password again, after a rotation whose new password couldn't
    /// be stored. The password never appears in a statement's text: it's bound to a session
    /// variable, and the server quotes it into an `ALTER USER` it prepares, executes once and
    /// deallocates. Nothing prepared here is executed twice, and bindings aren't logged.
    async fn restore(&mut self, account: &str, password: &str) -> laravel::Result<()> {
        use laravel::db::sqlx;
        // `QUOTE` escapes with backslashes, which this session must read as escapes.
        self.run(
            "SET SESSION sql_mode = REPLACE(@@SESSION.sql_mode, 'NO_BACKSLASH_ESCAPES', '')"
                .to_owned(),
        )
        .await?;
        sqlx::query("SET @tenancy_password = ?")
            .bind(password)
            .persistent(false)
            .execute(&mut self.0)
            .await?;
        // The account clause is quoted, inside a string literal here: double its quotes.
        let quoted = account.replace('\'', "''");
        let restored = self
            .run(format!(
                "SET @tenancy_statement = CONCAT('ALTER USER {quoted} IDENTIFIED BY ', \
                 QUOTE(@tenancy_password)); \
                 PREPARE tenancy_restore FROM @tenancy_statement; \
                 EXECUTE tenancy_restore; \
                 DEALLOCATE PREPARE tenancy_restore"
            ))
            .await;
        let _ = self
            .run("SET @tenancy_password = NULL, @tenancy_statement = NULL".to_owned())
            .await;
        restored
    }

    async fn close(self) {
        let _ = laravel::db::sqlx::Connection::close(self.0).await;
    }
}

/// Without the `mysql` feature no tenant connection is MySQL, so nothing calls for an account.
#[cfg(not(feature = "mysql"))]
struct Admin;

#[cfg(not(feature = "mysql"))]
#[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
impl Admin {
    async fn open() -> laravel::Result<Self> {
        Err(refusal("the package was built without the `mysql` feature"))
    }
    async fn run(&mut self, _sql: String) -> laravel::Result<()> {
        Ok(())
    }
    async fn generated(&mut self, _sql: String) -> laravel::Result<String> {
        Err(refusal("the package was built without the `mysql` feature"))
    }
    async fn restore(&mut self, _account: &str, _password: &str) -> laravel::Result<()> {
        Ok(())
    }
    async fn close(self) {}
}

fn refusal(reason: &str) -> laravel::Error {
    TenancyError::MySqlTenantUsers {
        reason: reason.to_owned(),
    }
    .into_error()
}

/// Log in to `database` as `username` with `password` on a new connection of its own, outside
/// every pool, and close it. `Err` holds the server's reason, which names the user but never the
/// password.
#[cfg(feature = "mysql")]
async fn logs_in(database: &str, username: &str, password: &str) -> Result<(), String> {
    use laravel::db::sqlx::{Connection as _, MySqlConnection};
    let credentials = Credentials {
        username: username.to_owned(),
        password: password.to_owned(),
    };
    let options = crate::connections::mysql_login_options(database, &credentials)
        .map_err(|error| error.to_string())?;
    match MySqlConnection::connect_with(&options).await {
        Ok(connection) => {
            let _ = connection.close().await;
            Ok(())
        }
        Err(error) => Err(match error.as_database_error() {
            Some(database_error) => database_error.message().to_owned(),
            None => "the server couldn't be reached".to_owned(),
        }),
    }
}

#[cfg(not(feature = "mysql"))]
#[allow(clippy::unused_async)]
async fn logs_in(_database: &str, _username: &str, _password: &str) -> Result<(), String> {
    Err("the package was built without the `mysql` feature".to_owned())
}

/// Whether `username` can log in to `database` with an empty password.
async fn accepts_empty_password(database: &str, username: &str) -> bool {
    logs_in(database, username, "").await.is_ok()
}

/// What [`secure`] found after a failed account statement.
enum Secured {
    /// The account doesn't accept an empty password.
    Closed,
    /// It accepted an empty password, and is now locked.
    Locked,
    /// It accepted an empty password and couldn't be locked.
    Open,
}

impl Secured {
    fn describe(&self, account: &str) -> String {
        match self {
            Self::Closed => format!("{account} doesn't accept an empty password"),
            Self::Locked => {
                format!("{account} accepted an empty password and has been locked")
            }
            Self::Open => format!(
                "{account} ACCEPTS AN EMPTY PASSWORD and couldn't be locked: lock it now with \
                 `ALTER USER {account} ACCOUNT LOCK`"
            ),
        }
    }
}

/// After an account statement failed, the account's state is unknown: if it accepts an empty
/// password, lock it. An account is never left open with no password.
async fn secure(admin: &mut Admin, account: &str, database: &str, username: &str) -> Secured {
    if !accepts_empty_password(database, username).await {
        return Secured::Closed;
    }
    match admin
        .run(format!("ALTER USER {account} ACCOUNT LOCK"))
        .await
    {
        Ok(()) => Secured::Locked,
        Err(_) => Secured::Open,
    }
}

/// `error` from an account statement, with what [`secure`] found.
fn failed(
    error: &laravel::Error,
    key: &TenantKey,
    state: &Secured,
    account: &str,
) -> laravel::Error {
    TenancyError::MySqlTenantUsers {
        reason: format!(
            "an account statement for tenant `{key}` failed ({error}); {}",
            state.describe(account)
        ),
    }
    .into_error()
}

/// The new password checked before it's stored: it logs in, and an empty one doesn't. Otherwise
/// the account is locked and the stored password left as it was.
async fn check_new_password(
    admin: &mut Admin,
    key: &TenantKey,
    account: &str,
    database: &str,
    username: &str,
    password: &str,
) -> laravel::Result<()> {
    let problem = match logs_in(database, username, password).await {
        Err(reason) => format!("the new password doesn't log in ({reason})"),
        Ok(()) if accepts_empty_password(database, username).await => {
            "the account also accepts an empty password".to_owned()
        }
        Ok(()) => return Ok(()),
    };
    let lock = admin
        .run(format!("ALTER USER {account} ACCOUNT LOCK"))
        .await;
    Err(TenancyError::MySqlTenantUsers {
        reason: format!(
            "tenant `{key}`'s account was changed but {problem}; {}, and the stored password \
             wasn't changed. Run `tenants:db-users --rotate --tenant={key}` to give it a new one",
            match lock {
                Ok(()) => format!("{account} has been locked"),
                Err(error) => format!("{account} COULDN'T BE LOCKED ({error}): lock it now"),
            }
        ),
    }
    .into_error())
}

/// Create a user for `key`'s `database`, grant it that database only, log in as it, and store
/// the credentials. Does nothing when `key` already has one.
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
    let mut admin = Admin::open().await?;
    let made = async {
        // Letters, digits and the validated host only: no quote can be closed. The server makes
        // the password, so the statement carries none (R5-8).
        let password = admin
            .generated(format!(
                "CREATE USER {account} IDENTIFIED BY RANDOM PASSWORD"
            ))
            .await?;
        admin
            .run(format!(
                "GRANT ALL PRIVILEGES ON {} TO {account}",
                grant_target(database)
            ))
            .await?;
        Ok::<_, laravel::Error>(password)
    }
    .await;
    let password = match made {
        Ok(password) => password,
        Err(error) => {
            let error = abandon(&mut admin, key, &account, database, &username, &error).await;
            admin.close().await;
            return Err(error);
        }
    };
    if let Err(error) =
        check_new_password(&mut admin, key, &account, database, &username, &password).await
    {
        // Locked by the check; leave nothing half made.
        let _ = admin.run(format!("DROP USER IF EXISTS {account}")).await;
        admin.close().await;
        return Err(error);
    }
    let stored = async {
        let encrypted = laravel::crypt::encrypt_string(&password)?;
        central()?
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
    if let Err(error) = stored {
        let error = abandon(&mut admin, key, &account, database, &username, &error).await;
        admin.close().await;
        return Err(error);
    }
    admin.close().await;
    Ok(true)
}

/// Undo a half-made account: drop it, and if that fails, see that it's not open.
async fn abandon(
    admin: &mut Admin,
    key: &TenantKey,
    account: &str,
    database: &str,
    username: &str,
    error: &laravel::Error,
) -> laravel::Error {
    let state = match admin.run(format!("DROP USER IF EXISTS {account}")).await {
        Ok(()) => Secured::Closed,
        Err(_) => secure(admin, account, database, username).await,
    };
    failed(error, key, &state, account)
}

/// Drop `key`'s user, if it has one, with its grants, and forget its credentials. Reads only
/// the user name, so a password that can't be decrypted doesn't keep the account.
pub(crate) async fn drop(key: &TenantKey) -> laravel::Result<bool> {
    let config = with_config(Clone::clone)?;
    let Some(username) = username(key).await? else {
        return Ok(false);
    };
    let account = account(&username, &config.mysql_tenant_user_host);
    let mut admin = Admin::open().await?;
    // `DROP USER` removes the account's privileges with it.
    let dropped = admin.run(format!("DROP USER IF EXISTS {account}")).await;
    if let Err(error) = dropped {
        let database = crate::driver::database_name(&config, key)?;
        let state = secure(&mut admin, &account, &database, &username).await;
        admin.close().await;
        return Err(failed(&error, key, &state, &account));
    }
    admin.close().await;
    central()?
        .query("DELETE FROM tenant_database_users WHERE tenant_key = ?")
        .bind(key.as_str())
        .statement()
        .await?;
    Ok(true)
}

/// Give `key`'s user a new password, log in with it, and store it.
///
/// When the stored password logs in, it keeps working (`RETAIN CURRENT PASSWORD`) until
/// [`discard_old`], so connections other processes open meanwhile still log in. When it doesn't
/// (the account was locked by a failed check, or its password was changed outside the package),
/// or the account accepts an empty password, nothing is worth keeping: the previous password is
/// discarded, the account gets only the new one, and it's unlocked.
pub(crate) async fn rotate(key: &TenantKey) -> laravel::Result<()> {
    let config = with_config(Clone::clone)?;
    let credentials = require(key).await?;
    let username = credentials.username.clone();
    let database = crate::driver::database_name(&config, key)?;
    let account = account(&username, &config.mysql_tenant_user_host);
    let retain = !accepts_empty_password(&database, &username).await
        && logs_in(&database, &username, &credentials.password)
            .await
            .is_ok();
    let mut admin = Admin::open().await?;
    let changed = async {
        if retain {
            admin
                .generated(format!(
                    "ALTER USER {account} IDENTIFIED BY RANDOM PASSWORD RETAIN CURRENT PASSWORD"
                ))
                .await
        } else {
            admin
                .run(format!("ALTER USER {account} DISCARD OLD PASSWORD"))
                .await?;
            admin
                .generated(format!(
                    "ALTER USER {account} IDENTIFIED BY RANDOM PASSWORD ACCOUNT UNLOCK"
                ))
                .await
        }
    }
    .await;
    let password = match changed {
        Ok(password) => password,
        Err(error) => {
            let state = secure(&mut admin, &account, &database, &username).await;
            admin.close().await;
            return Err(failed(&error, key, &state, &account));
        }
    };
    if let Err(error) =
        check_new_password(&mut admin, key, &account, &database, &username, &password).await
    {
        admin.close().await;
        return Err(error);
    }
    let stored = async {
        let encrypted = laravel::crypt::encrypt_string(&password)?;
        central()?
            .query(
                "UPDATE tenant_database_users SET password = ?, rotated_at = CURRENT_TIMESTAMP \
                 WHERE tenant_key = ?",
            )
            .bind(encrypted)
            .bind(key.as_str())
            .statement()
            .await?;
        Ok::<_, laravel::Error>(())
    }
    .await;
    let Err(error) = stored else {
        admin.close().await;
        // After the password is set and stored, and never failing the rotation.
        crate::lifecycle::announce(crate::lifecycle::MySqlUserRotated {
            tenant: key.to_string(),
            user: username,
        })
        .await;
        return Ok(());
    };
    // The account has a password nothing stores. Give it back the stored one, so the row and
    // the account agree and the next rotation retains a password the tenant knows; a second
    // rotation that couldn't store would otherwise retain this unknown one and drop the stored.
    let outcome = if credentials.password.is_empty() {
        Err("the stored password is empty".to_owned())
    } else {
        match admin.restore(&account, &credentials.password).await {
            Err(restore) => Err(format!("restoring it failed ({restore})")),
            Ok(()) => logs_in(&database, &username, &credentials.password)
                .await
                .map_err(|reason| format!("it doesn't log in after restoring ({reason})")),
        }
    };
    let state = match outcome {
        Ok(()) => "the account's password is the stored one again".to_owned(),
        Err(problem) => {
            let lock = admin
                .run(format!("ALTER USER {account} ACCOUNT LOCK"))
                .await;
            format!(
                "the stored password couldn't be made the account's again: {problem}; {}",
                match lock {
                    Ok(()) => format!("{account} has been locked"),
                    Err(lock) => format!("{account} COULDN'T BE LOCKED ({lock}): lock it now"),
                }
            )
        }
    };
    admin.close().await;
    Err(TenancyError::MySqlTenantUsers {
        reason: format!(
            "tenant `{key}`'s new database password couldn't be stored ({error}); {state}"
        ),
    }
    .into_error())
}

/// Stop `key`'s user's previous password working, after a [`rotate`].
pub(crate) async fn discard_old(key: &TenantKey) -> laravel::Result<()> {
    let config = with_config(Clone::clone)?;
    let credentials = require(key).await?;
    let account = account(&credentials.username, &config.mysql_tenant_user_host);
    let mut admin = Admin::open().await?;
    let discarded = admin
        .run(format!("ALTER USER {account} DISCARD OLD PASSWORD"))
        .await;
    if let Err(error) = discarded {
        let database = crate::driver::database_name(&config, key)?;
        let state = secure(&mut admin, &account, &database, &credentials.username).await;
        admin.close().await;
        return Err(failed(&error, key, &state, &account));
    }
    admin.close().await;
    Ok(())
}

/// What's wrong with `key`'s credential, for `tenants:doctor`: no credentials row, a password
/// that can't be decrypted or is empty, or an account that accepts an empty password. `None`
/// when nothing is.
pub(crate) async fn credential_problem(key: &TenantKey, database: &str) -> Option<String> {
    let username = match credentials(key).await {
        Ok(None) => return Some("no MySQL user is stored for it".to_owned()),
        Err(error) => return Some(format!("its stored credentials can't be read: {error}")),
        Ok(Some(credentials)) if credentials.password.is_empty() => {
            return Some("its stored password is empty".to_owned());
        }
        Ok(Some(credentials)) => credentials.username,
    };
    accepts_empty_password(database, &username)
        .await
        .then(|| format!("its account `{username}` accepts an empty password"))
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
