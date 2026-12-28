//! Per-tenant database accounts, behind
//! [`TenancyConfig::tenant_database_users`](crate::TenancyConfig::tenant_database_users):
//! the central table that holds them, and a MySQL user per tenant database. On PostgreSQL the
//! accounts are roles, made by [`postgres_roles`](crate::postgres_roles), with their credentials
//! in the same table.
//!
//! This module was called `mysql_users` before 0.2.0-beta.4. That name still works, deprecated.
//!
//! # On MySQL
//!
//! Without it, every MySQL tenant connection logs in as the template connection's user, which
//! can name any database it was granted; the package's SQL backstop refuses the statements it
//! recognises as reaching another database, but that's a backstop, not a boundary. With it:
//!
//! - provisioning creates a user for the tenant's database, named
//!   [`tenant_user_prefix`](crate::TenancyConfig::tenant_user_prefix) plus 12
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

#[cfg(feature = "mysql")]
use laravel::db::AssertSqlSafe;
use laravel::db::{Connection, col};

use crate::config::with_config;
use crate::{TenancyConfig, TenancyError, TenantKey};

/// Characters of randomness after the user name prefix.
const USER_SUFFIX: usize = 12;
/// The longest user name MySQL accepts.
const MAX_USER: usize = 32;

/// The migrations that create the central `tenant_database_users` table and its lock table.
/// Register them with `Application::configure().with_migrations(..)` when
/// [`tenant_database_users`](crate::TenancyConfig::tenant_database_users) is on, on MySQL or
/// PostgreSQL.
#[must_use]
pub fn migrations() -> laravel::db::Migrations {
    user_table_migrations()
}

laravel::db::migrations!(fn user_table_migrations = "src/tenant_users/migrations");

pub(crate) mod definers;
pub(crate) mod retired;

/// Make every view, routine, trigger and event in tenant `key`'s `database` whose definer isn't
/// its own account again as that account, under the tenant's lock (R8-1). For a tenant adopted
/// by `tenants:db-users`, whose migrations ran as the admin account. Returns what was made again.
pub(crate) async fn own_definers(
    key: &TenantKey,
    database: &str,
) -> laravel::Result<Vec<definers::Foreign>> {
    let lock = lock(key).await?;
    let made = definers::recreate(key, database).await;
    lock.release().await;
    made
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
///
/// On a [registered server](crate::servers), whatever the setting: tenants there have accounts
/// of their own unless the server was registered without them.
pub(crate) fn enabled(config: &TenancyConfig) -> bool {
    config.mode == crate::Mode::Database
        && match crate::servers::current() {
            Some(server) => server.tenant_accounts(),
            None => config.accounts_switched_on(),
        }
}

/// Fail unless the settings can work: MySQL tenant connections, a valid prefix and host.
pub(crate) fn check_settings(config: &TenancyConfig) -> laravel::Result<()> {
    if !enabled(config) {
        return Ok(());
    }
    let refuse = |reason: String| Err(TenancyError::MySqlTenantUsers { reason }.into_error());
    let prefix = config.account_prefix();
    if prefix.is_empty()
        || prefix.len() + USER_SUFFIX > MAX_USER
        || !prefix
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        return refuse(format!(
            "`tenant_user_prefix` must be 1 to {} lowercase letters, digits or `_`",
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
fn central() -> laravel::Result<Connection> {
    let name = with_config(crate::driver::central_connection_name)?;
    Ok(laravel::db::connection(&name)?.outside_transaction())
}

/// `key`'s stored credentials, decrypted, or `None` when it has no user.
pub(crate) async fn credentials(key: &TenantKey) -> laravel::Result<Option<Credentials>> {
    let row = central()?
        .query(
            "SELECT tenant_key, username, password, server FROM tenant_database_users \
             WHERE tenant_key = ?",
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
    crate::servers::check_account_server(key, row.try_get::<Option<String>>("server")?.as_deref())?;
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

/// What became of a password whose storing failed.
pub(crate) enum Stored {
    /// The row holds it: only the reply was lost.
    Yes,
    /// The row holds another.
    No,
    /// The row couldn't be read.
    Unknown,
}

/// After storing `encrypted` as `key`'s password failed: whether the row holds it all the same.
/// The framework sends the statement once more after a lost connection, so losing the replies to
/// both leaves it stored with an error to show for it. No two encryptions are alike, so a row
/// that holds `encrypted` holds what that statement wrote. Read where writes go.
pub(crate) async fn stored_after_all(key: &TenantKey, encrypted: &str) -> Stored {
    match stored_password(key).await {
        Ok(Some(found)) if found == encrypted => Stored::Yes,
        Ok(_) => Stored::No,
        Err(_) => Stored::Unknown,
    }
}

/// `key`'s stored password as the row holds it, encrypted.
async fn stored_password(key: &TenantKey) -> laravel::Result<Option<String>> {
    central()?
        .table("tenant_database_users")
        .filter(col("tenant_key").eq(key.as_str()))
        .use_write_connection()
        .value::<String>("password")
        .await
}

/// Before a password is put back or thrown away: whether the account is still this process's to
/// change. Its lock is held, or is taken again after its session was lost, and the row still
/// holds `encrypted`. Without that, another process may have given the account a password and
/// stored it, and this one would undo it. `Err` says why not.
pub(crate) async fn still_ours(
    key: &TenantKey,
    lock: &mut crate::tenant_lock::CentralLock,
    encrypted: &str,
) -> Result<(), String> {
    hold(key, lock).await?;
    match stored_after_all(key, encrypted).await {
        Stored::Yes => Ok(()),
        Stored::No => Err("another process has changed the stored password since".to_owned()),
        Stored::Unknown => Err("the stored password couldn't be read again".to_owned()),
    }
}

/// The tenant's lock is held, or is taken again after its session was lost. `Err` says why not.
pub(crate) async fn hold(
    key: &TenantKey,
    lock: &mut crate::tenant_lock::CentralLock,
) -> Result<(), String> {
    if lock.check().await.is_ok() {
        return Ok(());
    }
    let again = crate::tenant_lock::acquire(crate::tenant_lock::roles(key)).await;
    let again = again.map_err(|error| {
        let error = error.into_error(|blocking, _| {
            laravel::Error::msg(format!("another process has it: {blocking}"))
        });
        format!("the tenant's lock was lost and couldn't be taken again ({error})")
    })?;
    std::mem::replace(lock, again).release().await;
    Ok(())
}

/// `key`'s stored user name, without its password: dropping an account needs only the name, and
/// must work when the password can't be decrypted. `None` when it has no row.
async fn username(key: &TenantKey) -> laravel::Result<Option<String>> {
    let row = central()?
        .query(
            "SELECT tenant_key, username, server FROM tenant_database_users WHERE tenant_key = ?",
        )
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
    crate::servers::check_account_server(key, row.try_get::<Option<String>>("server")?.as_deref())?;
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
    // The current server's accounts only.
    let rows = central()?
        .query("SELECT tenant_key, username, server FROM tenant_database_users ORDER BY tenant_key")
        .select()
        .await?;
    let server = crate::servers::current_name();
    let mut listed = Vec::new();
    for row in &rows {
        let key = row.try_get::<String>("tenant_key")?;
        if row.try_get::<Option<String>>("server")? == server && !retired::is_retired(&key) {
            listed.push((key, row.try_get("username")?));
        }
    }
    Ok(listed)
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
/// No prepared statement is ever executed twice: MySQL 8.4 and 9.7 mishandle `ALTER USER …
/// IDENTIFIED BY RANDOM PASSWORD RETAIN CURRENT PASSWORD` executed again from one prepared
/// statement (V5-2: the third execution returns a password the account doesn't accept, the
/// fourth leaves it with an empty one), and a prepared statement a driver caches is executed
/// again whenever the same text runs on the same connection. The connection is a
/// [session of the package's own](crate::session), whose statement cache is off: statements
/// without results are sent as text, and one that returns the generated password (Laravel
/// Rust returns rows from prepared statements only) is prepared, executed once and closed.
/// No query listener or hook is given the statements, and the generated password comes back only
/// in the result row, which nothing logs.
#[cfg(feature = "mysql")]
struct Admin(Connection);

#[cfg(feature = "mysql")]
impl Admin {
    #[allow(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "the session connects on first use; kept async like the stand-in without the driver, which every caller awaits"
    )]
    async fn open() -> laravel::Result<Self> {
        // On a registered server, its admin account; otherwise the central connection's user.
        let central = match crate::servers::admin_connection()? {
            Some(admin) => admin,
            None => central()?,
        };
        Ok(Self(crate::session::dedicated(
            central.configuration().clone(),
        )?))
    }

    /// Run `sql` as text.
    async fn run(&mut self, sql: String) -> laravel::Result<()> {
        self.0.query(AssertSqlSafe(sql)).unprepared().await?;
        Ok(())
    }

    /// Run `sql`, a `CREATE USER` or `ALTER USER` with `IDENTIFIED BY RANDOM PASSWORD`, as text,
    /// and return the password the server generated. The statement's text holds no secret.
    ///
    /// Never sent twice, even after a lost connection: a second `RETAIN CURRENT PASSWORD` would
    /// retain the first one's password, which nobody knows, and discard the one in use.
    async fn generated(&mut self, sql: String) -> laravel::Result<String> {
        let rows = crate::session::rows_once(&self.0, sql).await?;
        let password = rows
            .first()
            .and_then(|row| row.try_get::<String>("generated password").ok())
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
        self.0
            .query("SET @tenancy_password = ?")
            .bind(password.to_owned())
            .statement()
            .await
            .map_err(|error| redacted(&error, password))?;
        // The account clause is quoted, inside a string literal here: double its quotes.
        // `QUOTE` escapes with backslashes, which the session must read as escapes: set in the
        // same round trip as the statement that reads them, so a reconnect between round trips
        // can't leave a session that doesn't (where the variable is unset anyway).
        let quoted = account.replace('\'', "''");
        let restored = self
            .run(format!(
                "SET SESSION sql_mode = REPLACE(@@SESSION.sql_mode, 'NO_BACKSLASH_ESCAPES', ''); \
                 SET @tenancy_statement = CONCAT('ALTER USER {quoted} IDENTIFIED BY ', \
                 QUOTE(@tenancy_password)); \
                 PREPARE tenancy_restore FROM @tenancy_statement; \
                 EXECUTE tenancy_restore; \
                 DEALLOCATE PREPARE tenancy_restore"
            ))
            .await
            .map_err(|error| redacted(&error, password));
        let _ = self
            .run("SET @tenancy_password = NULL, @tenancy_statement = NULL".to_owned())
            .await;
        restored
    }

    async fn close(self) {
        self.0.close().await;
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

/// Why a login failed.
struct LoginFailure {
    /// The server refused the account: a wrong password (1045), a locked account (3118) or an
    /// expired password (1862), or it asked for an authentication method the driver doesn't
    /// speak, as MySQL does for an account that doesn't exist. The only answers that mean the
    /// stored password no longer works.
    rejected: bool,
    /// The server answered. Otherwise nothing is known of the account.
    #[cfg_attr(not(feature = "mysql"), allow(dead_code))]
    answered: bool,
    /// The server's reason, which names the user but never the password.
    reason: String,
}

impl std::fmt::Display for LoginFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}

/// Log in to `database` as `username` with `password` on a new connection of its own, outside
/// every pool, and close it. A login the server didn't answer is tried once more: the framework
/// doesn't repeat one, and what follows from a failure is locking the account.
#[cfg(feature = "mysql")]
async fn logs_in(database: &str, username: &str, password: &str) -> Result<(), LoginFailure> {
    match try_login(database, username, password).await {
        Err(failure) if !failure.answered => try_login(database, username, password).await,
        tried => tried,
    }
}

/// One try of [`logs_in`].
#[cfg(feature = "mysql")]
async fn try_login(database: &str, username: &str, password: &str) -> Result<(), LoginFailure> {
    let credentials = Credentials {
        username: username.to_owned(),
        password: password.to_owned(),
    };
    let failed = |error: &laravel::Error| LoginFailure {
        rejected: false,
        answered: true,
        reason: error.to_string(),
    };
    let config =
        crate::connections::mysql_login_config(database, &credentials).map_err(|e| failed(&e))?;
    let connection = crate::session::dedicated(config).map_err(|e| failed(&e))?;
    // The pool connects on first use.
    let logged_in = connection.query("SELECT 1").select_one().await;
    connection.close().await;
    match logged_in {
        Ok(_) => Ok(()),
        Err(error) => Err(match crate::session::server_error(&error) {
            Some(server) => LoginFailure {
                rejected: matches!(server.mysql_errno, Some(1045 | 3118 | 1862)),
                answered: true,
                reason: server.message.clone(),
            },
            // The server answered, with an authentication method the driver doesn't speak:
            // MySQL proposes one (`sha256_password` on 9.7) for an account that doesn't exist,
            // where `SQLx` saw error 1045. Either way the stored credential doesn't log in.
            None if unsupported_authentication(&error) => LoginFailure {
                rejected: true,
                answered: true,
                reason: "the server asked for `sha256_password`, which the client doesn't \
                         support and MySQL asks for when the account may not exist"
                    .to_owned(),
            },
            None => LoginFailure {
                rejected: false,
                answered: false,
                reason: "the server couldn't be reached".to_owned(),
            },
        }),
    }
}

/// `error` as the server's message alone (or the driver's text), with `password` and its quoted
/// form replaced by `[redacted]`. A syntax error, which quotes the statement near where it failed
/// and so could hold part of the password, is reported by its number only.
#[cfg(feature = "mysql")]
fn redacted(error: &laravel::Error, password: &str) -> laravel::Error {
    let mut message = crate::session::message(error);
    if crate::session::mysql_errno(error) == Some(1064) || message.contains("near '") {
        return laravel::Error::msg("MySQL error 1064, a syntax error (its text isn't shown)");
    }
    if !password.is_empty() {
        for form in [
            password.replace('\\', "\\\\").replace('\'', "\\'"),
            password.to_owned(),
        ] {
            message = message.replace(&form, "[redacted]");
        }
    }
    laravel::Error::msg(message)
}

/// Whether `error` is the driver's refusal of the authentication method the server asked for.
#[cfg(feature = "mysql")]
fn unsupported_authentication(error: &laravel::Error) -> bool {
    matches!(
        error.downcast_ref::<laravel::db::DatabaseError>(),
        Some(laravel::db::DatabaseError::Protocol(message))
            if message.starts_with("Unknown authentication plugin `sha256_password'")
    )
}

#[cfg(not(feature = "mysql"))]
#[allow(clippy::unused_async)]
async fn logs_in(_database: &str, _username: &str, _password: &str) -> Result<(), LoginFailure> {
    Err(LoginFailure {
        rejected: false,
        answered: true,
        reason: "the package was built without the `mysql` feature".to_owned(),
    })
}

/// The tenant's lock, `roles:{key}` in the central lock table, which no tenant user can take.
async fn lock(key: &TenantKey) -> laravel::Result<crate::tenant_lock::CentralLock> {
    crate::tenant_lock::acquire(crate::tenant_lock::roles(key))
        .await
        .map_err(|error| {
            error.into_error(|blocking, waited| {
                refusal(&format!(
                    "another process is changing tenant `{key}`'s MySQL user: its lock, held by \
                     {blocking}, wasn't free within {waited:?}; nothing was changed"
                ))
            })
        })
}

/// At the end of every change, under the lock: the stored credential logs in.
pub(crate) async fn prove(key: &TenantKey, database: &str) -> laravel::Result<()> {
    let stored = require(key).await?;
    logs_in(database, &stored.username, &stored.password)
        .await
        .map_err(|failure| {
            refusal(&format!(
                "tenant `{key}`'s stored credential doesn't log in as `{}` after the change \
                 ({failure})",
                stored.username
            ))
        })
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
    /// It accepted an empty password, and another process may have changed it since: how it was
    /// left.
    Overtaken(String),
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
            Self::Overtaken(state) => state.clone(),
            Self::Open => format!(
                "{account} ACCEPTS AN EMPTY PASSWORD and couldn't be locked: lock it now with \
                 `ALTER USER {account} ACCOUNT LOCK`"
            ),
        }
    }
}

/// After an account statement failed, the account's state is unknown: if it accepts an empty
/// password, lock it. An account is never left open with no password.
async fn secure(
    admin: &mut Admin,
    held: Option<(&TenantKey, &mut crate::tenant_lock::CentralLock)>,
    account: &str,
    database: &str,
    username: &str,
) -> Secured {
    if !accepts_empty_password(database, username).await {
        return Secured::Closed;
    }
    match lock_account(admin, held, account, database, username).await {
        Ok(None) => Secured::Locked,
        Ok(Some(state)) => Secured::Overtaken(state),
        Err(_) => Secured::Open,
    }
}

/// Lock `account`. While the tenant's lock is `held` throughout, nobody else has changed the
/// account, and it stays locked. When it was lost, another process may have given the account a
/// password that works before this statement got to the server: then the account is given what its
/// row holds now and unlocked, and what's returned says so. `None` for an account that no row
/// names, which no other process knows.
async fn lock_account(
    admin: &mut Admin,
    held: Option<(&TenantKey, &mut crate::tenant_lock::CentralLock)>,
    account: &str,
    database: &str,
    username: &str,
) -> laravel::Result<Option<String>> {
    let locking = format!("ALTER USER {account} ACCOUNT LOCK");
    let locked = admin.run(locking.clone()).await;
    let Some((key, lock)) = held else {
        return locked.map(|()| None);
    };
    if lock.check().await.is_ok() {
        return locked.map(|()| None);
    }
    let given = async {
        hold_patiently(key, lock).await?;
        let now = require(key).await.map_err(|error| error.to_string())?;
        if now.username != username || now.password.is_empty() {
            return Err("the tenant has another account, or no password, now".to_owned());
        }
        let said = |error: laravel::Error| error.to_string();
        admin.restore(account, &now.password).await.map_err(said)?;
        unlock_closed(admin, account, database, username)
            .await
            .map_err(said)?;
        logs_in(database, username, &now.password)
            .await
            .map_err(|failure| failure.to_string())
    }
    .await;
    match given {
        Ok(()) => Ok(Some(format!(
            "the tenant's lock was lost meanwhile, so {account} was given its stored password \
             again, and logs in with it"
        ))),
        Err(why) => locked.map(|()| {
            Some(format!(
                "{account} has been locked. The tenant's lock was lost meanwhile, and whether \
                 another process has changed the account since couldn't be settled ({why}): if the \
                 tenant can't log in, run `tenants:db-users --rotate --repair --tenant={key}`"
            ))
        }),
    }
}

/// Unlock `account`, unless it accepts an empty password, which only an unlocked one shows.
async fn unlock_closed(
    admin: &mut Admin,
    account: &str,
    database: &str,
    username: &str,
) -> laravel::Result<()> {
    admin
        .run(format!("ALTER USER {account} ACCOUNT UNLOCK"))
        .await?;
    if accepts_empty_password(database, username).await {
        admin
            .run(format!("ALTER USER {account} ACCOUNT LOCK"))
            .await?;
        return Err(refusal(&format!("{account} accepts an empty password")));
    }
    Ok(())
}

/// `error` from an account statement, with what [`secure`] found.
fn failed(
    error: &laravel::Error,
    key: &TenantKey,
    state: &Secured,
    account: &str,
) -> laravel::Error {
    failed_leaving(error, key, &state.describe(account))
}

/// `error` from an account statement, with the `state` it left the account in.
fn failed_leaving(error: &laravel::Error, key: &TenantKey, state: &str) -> laravel::Error {
    TenancyError::MySqlTenantUsers {
        reason: format!("an account statement for tenant `{key}` failed ({error}); {state}"),
    }
    .into_error()
}

/// The new password checked before it's stored: it logs in, and an empty one doesn't. Otherwise
/// the account is locked and the stored password left as it was; unless `rotating`, and another
/// process has rotated it since ([`overtaken`]), or the server never said the password was wrong,
/// when the account gets its stored one back ([`restore_stored`]).
async fn check_new_password(
    admin: &mut Admin,
    key: &TenantKey,
    account: &str,
    database: &str,
    (username, password): (&str, &str),
    mut rotating: Option<(&mut crate::tenant_lock::CentralLock, &str)>,
) -> laravel::Result<()> {
    let (problem, refused) = match logs_in(database, username, password).await {
        Err(failure) if failure.rejected => {
            (format!("the new password doesn't log in ({failure})"), true)
        }
        Err(failure) => {
            let problem = format!("whether the new password logs in couldn't be told ({failure})");
            (problem, false)
        }
        Ok(()) if accepts_empty_password(database, username).await => (
            "the account also accepts an empty password".to_owned(),
            true,
        ),
        Ok(()) => return Ok(()),
    };
    if let Some((lock, before)) = &mut rotating {
        let ours = (key, &mut **lock, *before);
        let state = if refused {
            overtaken(admin, ours, account, database, username).await
        } else {
            Some(restore_stored(admin, ours, account, database, username).await)
        };
        if let Some(state) = state {
            return Err(TenancyError::MySqlTenantUsers {
                reason: format!("tenant `{key}`'s account was changed but {problem}; {state}"),
            }
            .into_error());
        }
    }
    let held = rotating.map(|(lock, _)| (key, lock));
    let locked = lock_account(admin, held, account, database, username).await;
    if let Ok(Some(state)) = locked {
        return Err(TenancyError::MySqlTenantUsers {
            reason: format!("tenant `{key}`'s account was changed but {problem}; {state}"),
        }
        .into_error());
    }
    Err(TenancyError::MySqlTenantUsers {
        reason: format!(
            "tenant `{key}`'s account was changed but {problem}; {}, and the stored password \
             wasn't changed. Run `tenants:db-users --rotate --repair --tenant={key}` to give it a \
             new one",
            match locked {
                Ok(_) => format!("{account} has been locked"),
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
    crate::database::check_database_name(database, laravel::db::Driver::MySql)?;
    let lock = lock(key).await?;
    let made = create_locked(key, database, &config).await;
    lock.release().await;
    made
}

async fn create_locked(
    key: &TenantKey,
    database: &str,
    config: &crate::TenancyConfig,
) -> laravel::Result<bool> {
    if username(key).await?.is_some() {
        return Ok(false);
    }
    let username = format!(
        "{}{}",
        config.account_prefix(),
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
    let login = (username.as_str(), password.as_str());
    if let Err(error) = check_new_password(&mut admin, key, &account, database, login, None).await {
        // Locked by the check; leave nothing half made.
        let _ = admin.run(format!("DROP USER IF EXISTS {account}")).await;
        admin.close().await;
        return Err(error);
    }
    let stored = async {
        let encrypted = laravel::crypt::encrypt_string(&password)?;
        central()?
            .query(
                "INSERT INTO tenant_database_users (tenant_key, username, password, server, \
                 created_at) VALUES (?, ?, ?, ?, CURRENT_TIMESTAMP)",
            )
            .bind(key.as_str())
            .bind(username.clone())
            .bind(encrypted)
            .bind(crate::servers::current_name())
            .statement()
            .await?;
        Ok::<_, laravel::Error>(())
    }
    .await;
    let stored = match stored {
        Ok(()) => prove(key, database).await,
        Err(error) => Err(error),
    };
    if let Err(error) = stored {
        let _ = central()?
            .query("DELETE FROM tenant_database_users WHERE tenant_key = ?")
            .bind(key.as_str())
            .statement()
            .await;
        let error = abandon(&mut admin, key, &account, database, &username, &error).await;
        admin.close().await;
        return Err(error);
    }
    admin.close().await;
    Ok(true)
}

/// Before `tenants:restore` drops `key`'s database to load a backup: the tenant's lock, held
/// until [`after_restore`].
pub(crate) async fn before_restore(
    key: &TenantKey,
) -> laravel::Result<crate::tenant_lock::CentralLock> {
    lock(key).await
}

/// After `tenants:restore` loaded a backup into `database`, under the tenant's lock
/// ([`before_restore`]): grant the database to the tenant's user again and log in with what's
/// stored, or make its user when it has none. The user's grant names the database, so it
/// outlived the drop; granting it again makes that so whatever was done to it meanwhile.
pub(crate) async fn after_restore(key: &TenantKey, database: &str) -> laravel::Result<()> {
    let config = with_config(Clone::clone)?;
    check_settings(&config)?;
    crate::database::check_database_name(database, laravel::db::Driver::MySql)?;
    let Some(username) = username(key).await? else {
        create_locked(key, database, &config).await?;
        return definers::recreate(key, database).await.map(|_| ());
    };
    let account = account(&username, &config.mysql_tenant_user_host);
    let mut admin = Admin::open().await?;
    let granted = admin
        .run(format!(
            "GRANT ALL PRIVILEGES ON {} TO {account}",
            grant_target(database)
        ))
        .await;
    admin.close().await;
    granted?;
    prove(key, database).await?;
    // A backup the admin account loaded (one taken before the tenant had an account) brings
    // objects with that account as definer: made again as the tenant's own.
    definers::recreate(key, database).await.map(|_| ())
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
        Err(_) => secure(admin, None, account, database, username).await,
    };
    failed(error, key, &state, account)
}

/// Drop `key`'s user, if it has one, with its grants, and forget its credentials and its lock
/// rows; and any an earlier removal of the tenant couldn't drop. Reads only the user name, so a
/// password that can't be decrypted doesn't keep the account.
///
/// Its row is [retired](retired) first, under the tenant's lock: a tenant made again from then on
/// has an account of its own, however late the server gets to the `DROP USER`.
///
/// `dropped_on` is where the tenant's database was dropped, when it was. Then the account goes only
/// while there's no database: one that's there was made since, by a process that found this account
/// and kept it.
pub(crate) async fn drop(
    key: &TenantKey,
    dropped_on: Option<&crate::database::AnyDatabaseManager>,
) -> laravel::Result<bool> {
    let config = with_config(Clone::clone)?;
    let database = crate::driver::database_name(&config, key)?;
    let mut lost = false;
    let had = loop {
        let mut lock = lock(key).await?;
        let username = match droppable(key, &database, dropped_on, &mut lock).await {
            Ok(Some(username)) => username,
            Ok(None) => {
                lock.release().await;
                break false;
            }
            Err(error) => {
                lock.release().await;
                return Err(error);
            }
        };
        let also = [crate::tenant_lock::migrate(&database)];
        match retired::retire(lock, key, &username, &also).await {
            Ok(()) => break true,
            // Nothing was written. Once more, looking again at whose the account is, which only a
            // database that's shown to be gone tells.
            Err(error)
                if !lost && dropped_on.is_some() && laravel::db::is_lost_connection(&error) =>
            {
                lost = true;
            }
            Err(error) => {
                return Err(refusal(&format!(
                    "tenant `{key}`'s user `{username}` wasn't dropped ({error})"
                )));
            }
        }
    };
    Ok(drop_retired(key).await? || had)
}

/// `key`'s user, when it's to be dropped: see [`drop`].
async fn droppable(
    key: &TenantKey,
    database: &str,
    dropped_on: Option<&crate::database::AnyDatabaseManager>,
    lock: &mut crate::tenant_lock::CentralLock,
) -> laravel::Result<Option<String>> {
    use crate::database::TenantDatabaseManager as _;

    let Some(username) = username(key).await? else {
        return Ok(None);
    };
    // Whoever makes the tenant again looks for its account under this lock, so a database that
    // isn't there now won't be there with this account.
    hold(key, lock).await.map_err(|why| refusal(&why))?;
    if let Some(manager) = dropped_on
        && manager.exists(database).await?
    {
        return Err(refusal(&format!(
            "another process has made the database `{database}` again since it was dropped, so \
             the user `{username}` was left to it"
        )));
    }
    Ok(Some(username))
}

/// Drop the users that removals of `key` retired and that are still there. Returns whether there
/// was one. Without the tenant's lock: they're no tenant's any more, and nobody else's names.
pub(crate) async fn drop_retired(key: &TenantKey) -> laravel::Result<bool> {
    let left = retired::of(key).await?;
    if left.is_empty() {
        return Ok(false);
    }
    let config = with_config(Clone::clone)?;
    let database = crate::driver::database_name(&config, key)?;
    let mut admin = Admin::open().await?;
    let dropped = async {
        for username in &left {
            let username = checked_username(username.clone())?;
            let account = account(&username, &config.mysql_tenant_user_host);
            // `DROP USER` removes the account's privileges with it.
            let dropped = admin.run(format!("DROP USER IF EXISTS {account}")).await;
            if let Err(error) = dropped {
                let state = secure(&mut admin, None, &account, &database, &username).await;
                return Err(failed(&error, key, &state, &account));
            }
            retired::forget(&username).await?;
        }
        Ok(())
    }
    .await;
    admin.close().await;
    dropped.map(|()| true)
}

/// Give `key`'s user a new password, log in with it, and store it, under the tenant's lock,
/// reading the row inside it; finishes by logging in with what's stored.
///
/// When the stored password logs in, it keeps working (`RETAIN CURRENT PASSWORD`) until
/// [`discard_old`], so connections other processes open meanwhile still log in. When the server
/// refuses it (a wrong password, a locked account: a failed check locks it, or it was changed
/// outside the package), `repair` must be given: the previous password is then discarded, the
/// account gets only the new one, and it's unlocked. An account that accepts an empty password
/// is closed the same way without `repair`: it's open to anyone. Any other failure to log in,
/// or a stored password that can't be decrypted, changes nothing.
pub(crate) async fn rotate(key: &TenantKey, repair: bool) -> laravel::Result<String> {
    let config = with_config(Clone::clone)?;
    let database = crate::driver::database_name(&config, key)?;
    let mut lock = lock(key).await?;
    let rotated = rotate_locked(key, &config, &database, repair, &mut lock).await;
    lock.release().await;
    let (report, account, repaired) = rotated?;
    // After the lock is released, and never failing the rotation: see `lifecycle`.
    crate::lifecycle::announce(crate::lifecycle::DatabaseAccountRotated {
        tenant: key.to_string(),
        account,
        server: crate::servers::current_name(),
        repaired,
    })
    .await;
    Ok(report)
}

/// [`rotate`] under the lock: what it did, the user's name, and whether the previous password
/// was discarded.
async fn rotate_locked(
    key: &TenantKey,
    config: &crate::TenancyConfig,
    database: &str,
    repair: bool,
    lock: &mut crate::tenant_lock::CentralLock,
) -> laravel::Result<(String, String, bool)> {
    let read = async { Ok((stored_password(key).await?, require(key).await?)) };
    let (before, credentials) = read
        .await
        .map_err(|error: laravel::Error| refusal(&format!("{error}; nothing was changed")))?;
    let before = before.unwrap_or_default();
    let username = credentials.username.clone();
    let account = account(&username, &config.mysql_tenant_user_host);
    let (open, retain) = rotation_kind(key, database, &credentials, repair).await?;
    let database = database.to_owned();
    let mut admin = Admin::open().await?;
    if let Err(why) = still_ours(key, lock, &before).await {
        admin.close().await;
        return Err(refusal(&format!(
            "tenant `{key}`'s password wasn't rotated: {why}; nothing was changed"
        )));
    }
    let ours = (key, &mut *lock, before.as_str());
    let changed = set_generated(&mut admin, ours, &account, retain).await;
    let password = match changed {
        Ok(password) => password,
        // The server may have set a password whose text was lost with its reply. Left there, the
        // next rotation would retain it and discard the stored one.
        Err(error) if retain && laravel::db::is_lost_connection(&error) => {
            let ours = (key, lock, before.as_str());
            let state = restore_stored(&mut admin, ours, &account, &database, &username).await;
            admin.close().await;
            return Err(TenancyError::MySqlTenantUsers {
                reason: format!(
                    "the connection was lost while tenant `{key}`'s database password was \
                     changed ({error}); {state}"
                ),
            }
            .into_error());
        }
        Err(error) => {
            let ours = (key, &mut *lock, before.as_str());
            let taken = overtaken(&mut admin, ours, &account, &database, &username).await;
            let state = if let Some(state) = taken {
                state
            } else {
                let held = Some((key, lock));
                secure(&mut admin, held, &account, &database, &username)
                    .await
                    .describe(&account)
            };
            admin.close().await;
            return Err(failed_leaving(&error, key, &state));
        }
    };
    let login = (username.as_str(), password.as_str());
    let rotating = Some((&mut *lock, before.as_str()));
    if let Err(error) =
        check_new_password(&mut admin, key, &account, &database, login, rotating).await
    {
        admin.close().await;
        return Err(error);
    }
    let Err((error, held)) = store_rotated(key, &before, &password).await else {
        // Sent again after a lost connection, it may be stored after `--discard-old` gave the
        // account the previous one back, which the row held until then.
        give_stored(&mut admin, (key, lock), &account, &database, &username).await;
        let mut proved = prove(key, &database).await;
        // It logged in before it was stored. A rotation that had lost its lock may have locked the
        // account since, for a password of its own.
        if proved.is_err() && hold(key, lock).await.is_ok() {
            let _ = unlock_closed(&mut admin, &account, &database, &username).await;
            proved = prove(key, &database).await;
        }
        admin.close().await;
        proved?;
        let report = if retain {
            "rotated its password".to_owned()
        } else if open {
            "rotated its password: its account accepted an empty password, so it has only the \
             new one"
                .to_owned()
        } else {
            "repaired: the server refused its stored password, so its account has only a new \
             one, unlocked"
                .to_owned()
        };
        return Ok((report, username, !retain));
    };
    let state = if matches!(held, Stored::Unknown) {
        kept_both(&account, retain)
    } else {
        let ours = (key, lock, before.as_str());
        restore_stored(&mut admin, ours, &account, &database, &username).await
    };
    admin.close().await;
    Err(TenancyError::MySqlTenantUsers {
        reason: format!(
            "tenant `{key}`'s new database password couldn't be stored ({error}); {state}"
        ),
    }
    .into_error())
}

/// Give `account` a password the server makes, which is returned: keeping the previous one
/// working with `retain`, or else as its only one, unlocked.
async fn set_generated(
    admin: &mut Admin,
    (key, lock, before): (&TenantKey, &mut crate::tenant_lock::CentralLock, &str),
    account: &str,
    retain: bool,
) -> laravel::Result<String> {
    if retain {
        return admin
            .generated(format!(
                "ALTER USER {account} IDENTIFIED BY RANDOM PASSWORD RETAIN CURRENT PASSWORD"
            ))
            .await;
    }
    admin
        .run(format!("ALTER USER {account} DISCARD OLD PASSWORD"))
        .await?;
    // Sent again after a lost connection, while another process may have repaired it.
    still_ours(key, lock, before)
        .await
        .map_err(laravel::Error::msg)?;
    admin
        .generated(format!(
            "ALTER USER {account} IDENTIFIED BY RANDOM PASSWORD ACCOUNT UNLOCK"
        ))
        .await
}

/// Store `password` as `key`'s, if the row still holds `before`: another process may have stored
/// one since, when the lock was lost. An error comes with what the row holds all the same, never
/// [`Stored::Yes`]: that's a success.
async fn store_rotated(
    key: &TenantKey,
    before: &str,
    password: &str,
) -> Result<(), (laravel::Error, Stored)> {
    let not = |error| (error, Stored::No);
    let encrypted = laravel::crypt::encrypt_string(password).map_err(not)?;
    let updated = central()
        .map_err(not)?
        .query(
            "UPDATE tenant_database_users SET password = ?, rotated_at = CURRENT_TIMESTAMP \
             WHERE tenant_key = ? AND CAST(password AS BINARY) = CAST(? AS BINARY)",
        )
        .bind(encrypted.clone())
        .bind(key.as_str())
        .bind(before.to_owned())
        .statement()
        .await;
    let error = match updated {
        Ok(updated) if updated.rows_affected() > 0 => return Ok(()),
        // Sent twice after a lost reply, the second changes nothing.
        Ok(_) => changed_since(),
        Err(error) => error,
    };
    match stored_after_all(key, &encrypted).await {
        Stored::Yes => Ok(()),
        held => Err((error, held)),
    }
}

/// The row didn't hold the password a rotation started from.
pub(crate) fn changed_since() -> laravel::Error {
    laravel::Error::msg("the stored password was changed, or its row removed, meanwhile")
}

/// What to say when a new password may or may not be stored. `account` is left with it: with the
/// previous one put back, a stored new one wouldn't log in.
fn kept_both(account: &str, retain: bool) -> String {
    format!(
        "whether it was stored after all couldn't be checked either, so {account} keeps it{}. \
         Rotate again once the central database answers",
        if retain {
            " and the previous one: the tenant logs in with whichever is stored"
        } else {
            ""
        }
    )
}

/// How [`rotate_locked`] changes the account, as `(open, retain)`: `open` when it accepts an
/// empty password, `retain` when the stored password still logs in and is kept working. Refuses,
/// changing nothing, when `repair` doesn't match what the server says of the stored password,
/// or the server can't be asked.
async fn rotation_kind(
    key: &TenantKey,
    database: &str,
    credentials: &Credentials,
    repair: bool,
) -> laravel::Result<(bool, bool)> {
    let username = &credentials.username;
    if accepts_empty_password(database, username).await {
        return Ok((true, false));
    }
    match logs_in(database, username, &credentials.password).await {
        Ok(()) if repair => Err(refusal(&format!(
            "tenant `{key}`'s stored password logs in as `{username}`: there is nothing to \
             repair, and --repair would discard a working password. Use --rotate; nothing was \
             changed"
        ))),
        Ok(()) => Ok((false, true)),
        Err(failure) if failure.rejected && repair => Ok((false, false)),
        Err(failure) if failure.rejected => Err(refusal(&format!(
            "the server refuses tenant `{key}`'s stored password for `{username}` ({failure}). \
             `tenants:db-users --rotate --repair --tenant={key}` gives it a new one and \
             discards the old; nothing was changed"
        ))),
        Err(failure) => Err(refusal(&format!(
            "whether tenant `{key}`'s stored password still logs in as `{username}` couldn't be \
             checked ({failure}); nothing was changed"
        ))),
    }
}

/// After a password was set that this rotation may not keep: `None` while the account is
/// [`still_ours`] and the lock was held throughout. Otherwise another process has rotated it
/// since, or may be: the account is given what the row holds now ([`restore_stored`]), which says
/// so.
async fn overtaken(
    admin: &mut Admin,
    (key, lock, before): (&TenantKey, &mut crate::tenant_lock::CentralLock, &str),
    account: &str,
    database: &str,
    username: &str,
) -> Option<String> {
    // With the lock lost on the way the row alone can't tell: `--discard-old` gives the account
    // its stored password back, and leaves the row as it is.
    if lock.check().await.is_ok() {
        still_ours(key, lock, before).await.err()?;
    }
    let ours = (key, lock, before);
    Some(restore_stored(admin, ours, account, database, username).await)
}

/// After a new password couldn't be stored: give the account the password its row holds, or lock
/// it. Says which.
///
/// The account has a password nothing stores. With the stored one again, the row and the account
/// agree, and the next rotation retains a password the tenant knows; a second rotation that
/// couldn't store would otherwise retain this unknown one and drop the stored. It's the one the
/// row holds *now*, not the one this rotation read: another process may have stored its own when
/// the lock was lost, and this one's was set over it. Under the tenant's lock, or not at all.
///
/// It's locked only when the server refuses the stored password: a server that can't be reached
/// says nothing about the account, whose stored password probably still works.
async fn restore_stored(
    admin: &mut Admin,
    (key, lock, before): (&TenantKey, &mut crate::tenant_lock::CentralLock, &str),
    account: &str,
    database: &str,
    username: &str,
) -> String {
    let left = |why: String| {
        format!(
            "{why}, so {account} was left as it is. If the tenant can't log in, run \
             `tenants:db-users --rotate --repair --tenant={key}`"
        )
    };
    let mut problem = "another process keeps changing it".to_owned();
    // Whether the server refuses the stored password, as far as is known.
    let mut refused = true;
    // It uses session variables, so a connection lost on the way fails it, with whatever error the
    // new session gives. It sets a known password: doing it again is harmless, and locking the
    // account takes the tenant down.
    for _ in 0..2 {
        if let Err(why) = hold(key, lock).await {
            return left(why);
        }
        let now = match require(key).await {
            Ok(now) if now.username == username => now,
            Ok(_) => return left("its row names another account now".to_owned()),
            Err(error) => return left(format!("the stored password couldn't be read ({error})")),
        };
        if now.password.is_empty() {
            "the stored password is empty".clone_into(&mut problem);
            break;
        }
        let restored = admin.restore(account, &now.password).await;
        let logged_in = logs_in(database, username, &now.password).await;
        refused = matches!(&logged_in, Err(failure) if failure.rejected);
        if let Err(restore) = restored {
            problem = format!("restoring it failed ({restore})");
            continue;
        }
        if let Err(failure) = logged_in {
            problem = if refused {
                format!("it doesn't log in after restoring ({failure})")
            } else {
                format!("it was set, but logging in with it couldn't be tried ({failure})")
            };
            break;
        }
        match require(key).await {
            Ok(after) if after.password != now.password => {}
            _ => {
                return match still_ours(key, lock, before).await {
                    Ok(()) => "the account's password is the stored one again".to_owned(),
                    Err(why) => format!("{why}; the account's password is the stored one"),
                };
            }
        }
    }
    if let Err(why) = still_ours(key, lock, before).await {
        return left(format!("{problem}; {why}"));
    }
    if !refused {
        return left(format!("the stored password: {problem}"));
    }
    let locked = lock_account(admin, Some((key, lock)), account, database, username).await;
    format!(
        "the stored password couldn't be made the account's again: {problem}; {}",
        match locked {
            Ok(Some(state)) => state,
            Ok(None) => format!("{account} has been locked"),
            Err(lock) => format!("{account} COULDN'T BE LOCKED ({lock}): lock it now"),
        }
    )
}

/// Unless the stored password logs in, give the account the one its row holds now, under the lock.
/// Not only when it's refused: giving the account the stored one again does no harm. If that
/// doesn't help either, the caller's [`prove`] says so.
async fn give_stored(
    admin: &mut Admin,
    (key, lock): (&TenantKey, &mut crate::tenant_lock::CentralLock),
    account: &str,
    database: &str,
    username: &str,
) {
    let works = match require(key).await {
        Ok(stored) if stored.username == username && !stored.password.is_empty() => {
            logs_in(database, username, &stored.password).await.is_ok()
        }
        _ => true,
    };
    if works {
        return;
    }
    // Again while the row changes meanwhile: a rotation that lost the lock may still store its
    // password.
    for _ in 0..3 {
        if hold_patiently(key, lock).await.is_err() {
            return;
        }
        // What it holds now: the lock may have been lost.
        let Ok(now) = require(key).await else {
            return;
        };
        if now.username != username || now.password.is_empty() {
            return;
        }
        let _ = admin.restore(account, &now.password).await;
        match require(key).await {
            Ok(after) if after.password != now.password => {}
            _ => return,
        }
    }
}

/// [`hold`], tried a few times: until what follows is done, the tenant can't log in.
async fn hold_patiently(
    key: &TenantKey,
    lock: &mut crate::tenant_lock::CentralLock,
) -> Result<(), String> {
    for wait in [500, 1000] {
        if hold(key, lock).await.is_ok() {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(wait)).await;
    }
    hold(key, lock).await
}

/// Stop `key`'s user's previous password working, after a [`rotate`], under the tenant's lock,
/// reading the row inside it; finishes by logging in with what's stored.
///
/// The stored password may have been the previous one: a rotation that lost its lock leaves the
/// account as it is, and then it has a password nothing stores, with the stored one behind it. So
/// when the stored one doesn't log in any more, the account is given it again.
pub(crate) async fn discard_old(key: &TenantKey) -> laravel::Result<()> {
    let config = with_config(Clone::clone)?;
    let database = crate::driver::database_name(&config, key)?;
    let mut lock = lock(key).await?;
    let discarded = async {
        let credentials = require(key).await?;
        let account = account(&credentials.username, &config.mysql_tenant_user_host);
        let mut admin = Admin::open().await?;
        let discarded = admin
            .run(format!("ALTER USER {account} DISCARD OLD PASSWORD"))
            .await;
        if let Err(error) = discarded {
            let held = Some((key, &mut lock));
            let state = secure(&mut admin, held, &account, &database, &credentials.username).await;
            admin.close().await;
            return Err(failed(&error, key, &state, &account));
        }
        let username = credentials.username.as_str();
        // It may have been the old password, which is gone now.
        give_stored(&mut admin, (key, &mut lock), &account, &database, username).await;
        admin.close().await;
        prove(key, &database).await
    }
    .await;
    lock.release().await;
    discarded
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
