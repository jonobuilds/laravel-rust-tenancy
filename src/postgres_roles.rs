//! A PostgreSQL role per tenant, behind
//! [`TenancyConfig::tenant_database_users`](crate::TenancyConfig::tenant_database_users).
//!
//! Without it, every PostgreSQL tenant connection logs in as the template connection's role,
//! which owns every tenant database and has `CREATEDB`. The package refuses the server-wide
//! statements it recognises as text, but a `DO` block or a function runs them unseen. With it,
//! the server refuses them itself:
//!
//! - **The template connection's role is the admin account.** It needs `CREATEDB` and
//!   `CREATEROLE` (PostgreSQL 16 or later), and need not be a superuser. It owns every tenant
//!   database, table and marker, and runs tenant migrations.
//! - **Each tenant gets three roles**, named
//!   [`mysql_tenant_user_prefix`](crate::TenancyConfig::mysql_tenant_user_prefix) plus 12
//!   random letters and digits:
//!   - a group role (`NOLOGIN`), which holds the tenant's privileges: `CONNECT` on its own
//!     database and nothing else on the server; `USAGE` on its schemas; `SELECT`, `INSERT`,
//!     `UPDATE` and `DELETE` on its tables; `USAGE` and `SELECT` on sequences; `EXECUTE` on
//!     routines; `SELECT` only on the provisioning marker; nothing on `tenant_migrations`;
//!     `TEMPORARY` only with
//!     [`tenant_temporary_tables`](crate::TenancyConfig::tenant_temporary_tables);
//!   - two login roles, `…_1` and `…_2`, members of the group, which rotation alternates
//!     between. Tenant connections log in as the one stored; the other has a random password
//!     nothing stores.
//! - **The admin holds no standing privileges of a tenant's roles.** Having created them, it
//!   holds the `ADMIN`-only membership PostgreSQL 16 gives a role's creator, which lets it
//!   change their passwords, grant and drop them, and nothing else. To end a login role's
//!   sessions (`--discard-old`, the `--rotate` repair, a forced drop of the tenant's database),
//!   it grants itself membership in that role (`INHERIT TRUE, SET FALSE`), ends them, and
//!   revokes it, under a per-tenant lock, so two processes acting on one tenant wait for each
//!   other. A membership a crash leaves behind is cleared by the next of these on that tenant,
//!   and `tenants:doctor` lists it (`--revoke-admin-memberships` removes it). A standing
//!   membership in every login role slowed every role statement as tenants accumulated (see
//!   the PostgreSQL database page).
//! - `CONNECT` and `TEMPORARY` on each tenant database are revoked from `PUBLIC`.
//!
//! Requests and seeders log in as the tenant's role; migrations, the marker and maintenance are
//! written through the admin account. So a tenant connection can't run DDL (a behaviour
//! change), can't write its own marker, and can't reach another database, alter a database or
//! end another tenant's sessions, however the statement is sent.
//!
//! # Passwords
//!
//! Generated with `laravel::str::random` (the operating system's secure generator), 40
//! letters and digits. The server is sent a SCRAM-SHA-256 verifier computed here
//! (`PASSWORD 'SCRAM-SHA-256$4096:…'`), never the password, so no statement, listener or server
//! log holds it; the statement is sent on a connection detached from the pool, so the package's
//! listeners don't see it either. Every new password is checked by logging in before it's
//! stored. Stored encrypted with the application key, in the central `tenant_database_users`
//! table, as MySQL's are (see [`mysql_users`](crate::mysql_users)).
//!
//! # What it doesn't cover
//!
//! A tenant login role may still `ALTER ROLE CURRENT_USER PASSWORD` or `… SET`: PostgreSQL lets
//! any role change its own. It affects only that login role, and fails closed: the stored
//! password stops working, `tenants:doctor` reports it, and `tenants:db-users --rotate` repairs
//! it without the old password. `postgres` and `template1` grant `CONNECT` to `PUBLIC` by
//! default, and only their owner (usually a superuser) can revoke it: `tenants:doctor` lists
//! every database a tenant role can connect to besides its own.

use std::fmt::Write as _;
#[cfg(not(feature = "postgres"))]
use std::future::{Ready, ready};

use laravel::db::AnyConnection;
use laravel::db::Driver;

use crate::config::with_config;
use crate::mysql_users::Credentials;
use crate::{TenancyConfig, TenancyError, TenantKey};

/// Characters of randomness after the role name prefix.
const ROLE_SUFFIX: usize = 12;
/// The longest stored role name: the credentials table's `username` column.
const MAX_ROLE: usize = 32;
/// The longest prefix: a login role adds `_1` or `_2` to the group's name.
pub(crate) const MAX_PREFIX: usize = MAX_ROLE - ROLE_SUFFIX - 2;
/// Characters in a generated password: letters and digits, about 238 bits.
const PASSWORD_LENGTH: usize = 40;
/// The lowest supported server: `GRANT … WITH INHERIT TRUE, SET FALSE` and the `CREATEROLE`
/// rules the admin account relies on are PostgreSQL 16's.
#[cfg(feature = "postgres")]
const MIN_SERVER_VERSION: i32 = 160_000;
/// PBKDF2 iterations in the verifier: PostgreSQL's default `scram_iterations`.
#[cfg(feature = "postgres")]
const SCRAM_ITERATIONS: u32 = 4096;

/// Whether tenants get their own PostgreSQL roles: the switch is on, in database-per-tenant
/// mode, and tenants are on PostgreSQL.
pub(crate) fn enabled(config: &TenancyConfig) -> bool {
    config.tenant_database_users
        && config.mode == crate::Mode::Database
        && crate::driver::tenant_driver(config).is_ok_and(|driver| driver == Driver::Postgres)
}

fn refusal(reason: impl Into<String>) -> laravel::Error {
    TenancyError::PostgresTenantRoles {
        reason: reason.into(),
    }
    .into_error()
}

/// Fail unless the prefix can make role names that fit the credentials table.
pub(crate) fn check_settings(config: &TenancyConfig) -> laravel::Result<()> {
    let prefix = &config.mysql_tenant_user_prefix;
    if prefix.is_empty()
        || prefix.len() > MAX_PREFIX
        || !prefix
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        return Err(refusal(format!(
            "`mysql_tenant_user_prefix` must be 1 to {MAX_PREFIX} lowercase letters, digits or \
             `_` on PostgreSQL"
        )));
    }
    Ok(())
}

/// At boot, with the switch on: refuse a server older than PostgreSQL 16, or a template role
/// without `CREATEROLE`. Runs one query on `template`.
#[cfg(feature = "postgres")]
pub(crate) async fn check_server(template: &AnyConnection) -> laravel::Result<()> {
    let found = template
        .query(
            "SELECT current_setting('server_version_num')::int::text || '|' || \
             current_setting('server_version') || '|' || current_user::text || '|' || \
             CASE WHEN rolcreaterole OR rolsuper THEN 'yes' ELSE 'no' END || '|' || \
             CASE WHEN rolcreatedb OR rolsuper THEN 'yes' ELSE 'no' END \
             FROM pg_catalog.pg_roles WHERE rolname = current_user",
        )
        .scalar::<String>()
        .await?
        .unwrap_or_default();
    let parts: Vec<&str> = found.split('|').collect();
    let [number, version, role, createrole, createdb] = parts[..] else {
        return Err(refusal("the template's role couldn't be read"));
    };
    if number.parse::<i32>().unwrap_or(0) < MIN_SERVER_VERSION {
        return Err(refusal(format!(
            "`tenant_database_users` needs PostgreSQL 16 or later; the server is {version}. \
             Turn the setting off to run as before"
        )));
    }
    if createrole != "yes" || createdb != "yes" {
        return Err(refusal(format!(
            "`tenant_database_users` needs the template connection's role `{role}` to have \
             CREATEDB and CREATEROLE: as a superuser, `ALTER ROLE \"{role}\" CREATEDB \
             CREATEROLE`"
        )));
    }
    Ok(())
}

/// The central connection, for the credentials table.
fn central() -> laravel::Result<AnyConnection> {
    let name = with_config(crate::driver::central_connection_name)?;
    Ok(laravel::db::connection(&name)?.outside_transaction())
}

/// A role name read from the credentials table or the server, before it's put in a statement:
/// lowercase ASCII letters, digits and `_`, as the package makes them, at most 32 characters.
fn checked_role(role: String) -> laravel::Result<String> {
    if (1..=MAX_ROLE).contains(&role.len())
        && role
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
    {
        Ok(role)
    } else {
        Err(refusal("a stored role name isn't one the package makes"))
    }
}

/// The group role of `login`, a login role `…_1` or `…_2`, and its sibling.
fn group_and_sibling(login: &str) -> laravel::Result<(String, String)> {
    if let Some(group) = login.strip_suffix("_1") {
        Ok((group.to_owned(), format!("{group}_2")))
    } else if let Some(group) = login.strip_suffix("_2") {
        Ok((group.to_owned(), format!("{group}_1")))
    } else {
        Err(refusal(format!(
            "`{login}` isn't a tenant login role (`…_1` or `…_2`)"
        )))
    }
}

/// `key`'s row, checked to be exactly this key's: its login role and encrypted password.
async fn row(key: &TenantKey) -> laravel::Result<Option<(String, String)>> {
    let row = central()?
        .query(
            "SELECT tenant_key, username, password FROM tenant_database_users \
             WHERE tenant_key = $1",
        )
        .bind(key.as_str())
        .select_one()
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    if row.try_get::<String>("tenant_key")? != key.as_str() {
        return Err(refusal(format!(
            "the credentials row found for tenant `{key}` has another key"
        )));
    }
    Ok(Some((
        checked_role(row.try_get("username")?)?,
        row.try_get("password")?,
    )))
}

/// `key`'s stored credentials, decrypted, or `None` when it has no roles.
pub(crate) async fn credentials(key: &TenantKey) -> laravel::Result<Option<Credentials>> {
    let Some((username, encrypted)) = row(key).await? else {
        return Ok(None);
    };
    let password = laravel::crypt::decrypt_string(&encrypted).map_err(|error| {
        refusal(format!(
            "tenant `{key}`'s database password can't be decrypted: {error}"
        ))
    })?;
    Ok(Some(Credentials { username, password }))
}

/// `key`'s credentials, failing closed when it has none: a tenant without roles is never served
/// as the admin account.
pub(crate) async fn require(key: &TenantKey) -> laravel::Result<Credentials> {
    credentials(key).await?.ok_or_else(|| {
        refusal(format!(
            "tenant `{key}` has no PostgreSQL role; run `tenants:db-users --tenant={key}`"
        ))
    })
}

/// Every credentials row's tenant key and login role, for `tenants:doctor`.
pub(crate) async fn listed() -> laravel::Result<Vec<(String, String)>> {
    let rows = central()?
        .query("SELECT tenant_key, username FROM tenant_database_users ORDER BY tenant_key")
        .select()
        .await?;
    rows.iter()
        .map(|row| Ok((row.try_get("tenant_key")?, row.try_get("username")?)))
        .collect()
}

/// A random password: letters and digits only, so `SASLprep` leaves it unchanged and the
/// verifier computed here is the one the server computes at login.
fn new_password() -> String {
    laravel::str::random(PASSWORD_LENGTH)
}

/// The SCRAM-SHA-256 verifier PostgreSQL stores for `password` with `salt` (RFC 5802, RFC
/// 7677): `SCRAM-SHA-256$<iterations>:<salt>$<StoredKey>:<ServerKey>`, each part base64.
#[cfg(feature = "postgres")]
fn scram_verifier(password: &str, salt: &[u8]) -> String {
    use hmac::{KeyInit as _, Mac as _};
    use sha2::{Digest as _, Sha256};
    let hmac = |key: &[u8], message: &[u8]| {
        let mut mac = hmac::Hmac::<Sha256>::new_from_slice(key)
            .expect("HMAC can be initialized with any key length");
        mac.update(message);
        mac.finalize().into_bytes()
    };
    let mut salted = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(password.as_bytes(), salt, SCRAM_ITERATIONS, &mut salted);
    let client_key = hmac(&salted, b"Client Key");
    let stored_key = Sha256::digest(client_key);
    let server_key = hmac(&salted, b"Server Key");
    format!(
        "SCRAM-SHA-256${SCRAM_ITERATIONS}:{}${}:{}",
        base64(salt),
        base64(&stored_key),
        base64(&server_key)
    )
}

/// A verifier for `password` with a new random salt: 24 bytes from the secure generator.
#[cfg(feature = "postgres")]
fn verifier(password: &str) -> String {
    scram_verifier(password, laravel::str::random(24).as_bytes())
}

/// Standard base64 with padding, as PostgreSQL writes verifiers.
#[cfg(feature = "postgres")]
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for (i, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            if i <= chunk.len() {
                out.push(char::from(ALPHABET[((n >> shift) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// The admin account's statements, on a native connection of its own, detached from every pool,
/// so the package's listeners and the application's never see them (a verifier is a
/// credential, if not a password). Sent as text; nothing here is prepared.
#[cfg(feature = "postgres")]
struct Admin(laravel::db::sqlx::PgConnection);

#[cfg(feature = "postgres")]
impl Admin {
    /// On the template connection, for statements about roles and databases.
    async fn open() -> laravel::Result<Self> {
        let template = with_config(|config| config.template_connection.clone())?;
        let connection = laravel::db::connection(&template)?.outside_transaction();
        let typed = connection.typed::<laravel::db::sqlx::Postgres>()?;
        Ok(Self(typed.acquire().await?.detach()))
    }

    /// [`open`](Self::open), holding the per-tenant lock for `group` until closed: the
    /// migrator's lock (`pg_advisory_lock` on a detached connection, released when it closes),
    /// keyed by the tenant's group role in the admin connection's database, so it outlives the
    /// tenant's own database being dropped. Waits at most
    /// [`migration_lock_timeout`](crate::TenancyConfig::migration_lock_timeout).
    async fn locked(group: &str) -> laravel::Result<Self> {
        let mut admin = Self::open().await?;
        let timeout = with_config(|config| config.migration_lock_timeout)?;
        let locked = async {
            admin
                .run(format!("SET lock_timeout = {}", timeout.as_millis().max(1)))
                .await?;
            laravel::db::sqlx::query("SELECT pg_catalog.pg_advisory_lock(hashtextextended($1, 0))")
                .bind(format!("laravel_rust_tenancy:roles:{group}"))
                .persistent(false)
                .execute(&mut admin.0)
                .await?;
            admin.run("SET lock_timeout = 0".to_owned()).await
        }
        .await;
        match locked {
            Ok(()) => Ok(admin),
            Err(error) => {
                admin.close().await;
                Err(refusal(format!(
                    "another process is changing the roles `{group}…`, and their lock wasn't \
                     free within {timeout:?} ({error})"
                )))
            }
        }
    }

    /// Grant the admin the privileges of `roles` (`INHERIT TRUE, SET FALSE`): it may then end
    /// their sessions and drop what they own. Granted only for that, and revoked after.
    async fn inherit(&mut self, roles: &[&str]) -> laravel::Result<()> {
        if roles.is_empty() {
            return Ok(());
        }
        self.run(format!(
            "GRANT {} TO CURRENT_USER WITH INHERIT TRUE, SET FALSE",
            quoted(roles)
        ))
        .await
    }

    /// Revoke the membership [`inherit`](Self::inherit) grants, and any a crash left.
    async fn disinherit(&mut self, roles: &[&str]) -> laravel::Result<()> {
        if roles.is_empty() {
            return Ok(());
        }
        self.run(format!("REVOKE {} FROM CURRENT_USER", quoted(roles)))
            .await
    }

    /// End every session of `roles`: membership granted, sessions ended, membership revoked,
    /// whether or not ending them worked. Hold the tenant's lock.
    async fn terminate(&mut self, roles: &[&str]) -> laravel::Result<()> {
        self.inherit(roles).await?;
        let mut ended = Ok(());
        for role in roles {
            if let Err(error) = self.end_sessions(role).await {
                ended = Err(error);
                break;
            }
        }
        let revoked = self.disinherit(roles).await;
        ended.and(revoked)
    }

    /// Reset every per-role setting of `role`, in every database: what
    /// `ALTER ROLE CURRENT_USER SET` from inside the tenant leaves.
    async fn reset_settings(&mut self, role: &str) -> laravel::Result<()> {
        let databases = self
            .texts(
                "SELECT coalesce(d.datname::text, '') FROM pg_catalog.pg_db_role_setting s \
                 LEFT JOIN pg_catalog.pg_database d ON d.oid = s.setdatabase \
                 WHERE s.setrole = (SELECT oid FROM pg_catalog.pg_roles WHERE rolname = $1)",
                role,
            )
            .await?;
        for database in databases {
            if database.is_empty() {
                self.run(format!("ALTER ROLE \"{role}\" RESET ALL")).await?;
            } else {
                crate::database::check_database_name(&database, Driver::Postgres)?;
                self.run(format!(
                    "ALTER ROLE \"{role}\" IN DATABASE \"{database}\" RESET ALL"
                ))
                .await?;
            }
        }
        Ok(())
    }

    /// As the template's role, in the tenant database `database`, for its schemas and tables.
    async fn in_database(database: &str) -> laravel::Result<Self> {
        use laravel::db::sqlx::Connection as _;
        let options = crate::connections::postgres_login_options(database, None)?;
        Ok(Self(
            laravel::db::sqlx::PgConnection::connect_with(&options).await?,
        ))
    }

    /// Run `sql`, one statement or several, as text. Several run in one implicit transaction:
    /// all or none.
    async fn run(&mut self, sql: String) -> laravel::Result<()> {
        laravel::db::sqlx::raw_sql(laravel::db::sqlx::AssertSqlSafe(sql))
            .execute(&mut self.0)
            .await?;
        Ok(())
    }

    /// The text column of each row `sql` returns, with `bind` as `$1`.
    async fn texts(&mut self, sql: &'static str, bind: &str) -> laravel::Result<Vec<String>> {
        use laravel::db::sqlx::Row as _;
        let rows = laravel::db::sqlx::query(sql)
            .bind(bind)
            .persistent(false)
            .fetch_all(&mut self.0)
            .await?;
        rows.iter()
            .map(|row| Ok(row.try_get::<String, _>(0)?))
            .collect()
    }

    /// Fail unless the admin account owns `database`: it grants and revokes on it.
    async fn require_owner(&mut self, database: &str) -> laravel::Result<()> {
        let found = self
            .texts(
                "SELECT pg_catalog.pg_get_userbyid(datdba)::text || '|' || current_user::text \
                 FROM pg_catalog.pg_database WHERE datname = $1",
                database,
            )
            .await?;
        let Some(found) = found.first() else {
            return Err(refusal(format!("the database {database} doesn't exist")));
        };
        let (owner, admin) = found.split_once('|').unwrap_or_default();
        if owner != admin {
            return Err(refusal(format!(
                "the database {database} is owned by `{owner}`, not the template connection's \
                 role `{admin}`, which must own it to grant on it. As `{owner}` or a \
                 superuser: `ALTER DATABASE \"{database}\" OWNER TO \"{admin}\"`; if the \
                 central connection creates databases as another role, have both connections \
                 log in as one role"
            )));
        }
        Ok(())
    }

    /// End every session of `role`. The admin must have its privileges: see
    /// [`terminate`](Self::terminate).
    async fn end_sessions(&mut self, role: &str) -> laravel::Result<()> {
        laravel::db::sqlx::query(
            "SELECT count(*) FILTER (WHERE pg_catalog.pg_terminate_backend(pid)) \
             FROM pg_catalog.pg_stat_activity WHERE usename = $1 \
             AND pid <> pg_catalog.pg_backend_pid()",
        )
        .bind(role)
        .persistent(false)
        .fetch_all(&mut self.0)
        .await?;
        Ok(())
    }

    /// Give `role` a random password nothing stores, and end its sessions. Hold the tenant's
    /// lock.
    async fn scramble(&mut self, role: &str) -> laravel::Result<()> {
        self.run(format!(
            "ALTER ROLE \"{role}\" PASSWORD '{}'",
            verifier(&new_password())
        ))
        .await?;
        self.terminate(&[role]).await
    }

    /// Which of `roles` exist.
    async fn existing(&mut self, roles: &[&str]) -> laravel::Result<Vec<String>> {
        use laravel::db::sqlx::Row as _;
        let names: Vec<String> = roles.iter().map(|role| (*role).to_owned()).collect();
        let rows = laravel::db::sqlx::query(
            "SELECT rolname::text FROM pg_catalog.pg_roles WHERE rolname = ANY($1)",
        )
        .bind(names)
        .persistent(false)
        .fetch_all(&mut self.0)
        .await?;
        rows.iter()
            .map(|row| Ok(row.try_get::<String, _>(0)?))
            .collect()
    }

    async fn close(self) {
        let _ = laravel::db::sqlx::Connection::close(self.0).await;
    }
}

/// Without the `postgres` feature no tenant connection is PostgreSQL, so nothing calls for a
/// role.
#[cfg(not(feature = "postgres"))]
struct Admin;

#[cfg(not(feature = "postgres"))]
#[allow(
    clippy::unused_self,
    reason = "a stand-in with the PostgreSQL build's signatures; nothing reaches it"
)]
impl Admin {
    fn open() -> Ready<laravel::Result<Self>> {
        ready(Err(refusal(
            "the package was built without the `postgres` feature",
        )))
    }
    fn in_database(_database: &str) -> Ready<laravel::Result<Self>> {
        Self::open()
    }
    fn locked(_group: &str) -> Ready<laravel::Result<Self>> {
        Self::open()
    }
    fn inherit(&mut self, _roles: &[&str]) -> Ready<laravel::Result<()>> {
        ready(Ok(()))
    }
    fn disinherit(&mut self, _roles: &[&str]) -> Ready<laravel::Result<()>> {
        ready(Ok(()))
    }
    fn reset_settings(&mut self, _role: &str) -> Ready<laravel::Result<()>> {
        ready(Ok(()))
    }
    fn run(&mut self, _sql: String) -> Ready<laravel::Result<()>> {
        ready(Ok(()))
    }
    fn texts(&mut self, _sql: &'static str, _bind: &str) -> Ready<laravel::Result<Vec<String>>> {
        ready(Ok(Vec::new()))
    }
    fn require_owner(&mut self, _database: &str) -> Ready<laravel::Result<()>> {
        ready(Ok(()))
    }
    fn end_sessions(&mut self, _role: &str) -> Ready<laravel::Result<()>> {
        ready(Ok(()))
    }
    fn scramble(&mut self, _role: &str) -> Ready<laravel::Result<()>> {
        ready(Ok(()))
    }
    fn existing(&mut self, _roles: &[&str]) -> Ready<laravel::Result<Vec<String>>> {
        ready(Ok(Vec::new()))
    }
    fn close(self) -> Ready<()> {
        ready(())
    }
}

#[cfg(not(feature = "postgres"))]
fn verifier(_password: &str) -> String {
    String::new()
}

/// `roles`, each double-quoted, joined with `, `. Every name is one the package made or read
/// back and checked: lowercase letters, digits and `_`.
fn quoted(roles: &[&str]) -> String {
    roles
        .iter()
        .map(|role| format!("\"{role}\""))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Log in to `database` as `role` with `password` on a new connection of its own, outside every
/// pool, and close it. `Err` holds the server's reason, which names the role but never the
/// password.
#[cfg(feature = "postgres")]
async fn logs_in(database: &str, role: &str, password: &str) -> Result<(), String> {
    use laravel::db::sqlx::{Connection as _, PgConnection};
    let credentials = Credentials {
        username: role.to_owned(),
        password: password.to_owned(),
    };
    let options = crate::connections::postgres_login_options(database, Some(&credentials))
        .map_err(|error| error.to_string())?;
    match PgConnection::connect_with(&options).await {
        Ok(connection) => {
            let _ = connection.close().await;
            Ok(())
        }
        Err(error) => Err(match error.as_database_error() {
            Some(database_error) => database_error.message().to_owned(),
            None => format!("the server couldn't be reached ({error})"),
        }),
    }
}

#[cfg(not(feature = "postgres"))]
#[allow(clippy::unused_async)]
async fn logs_in(_database: &str, _role: &str, _password: &str) -> Result<(), String> {
    Err("the package was built without the `postgres` feature".to_owned())
}

/// Create `key`'s roles for `database`, grant them that database, log in as the first, grant
/// on what the database holds, and store the credentials. Does nothing when `key` already has a
/// row, even one whose password can't be decrypted.
pub(crate) async fn create(key: &TenantKey, database: &str) -> laravel::Result<bool> {
    let config = with_config(Clone::clone)?;
    check_settings(&config)?;
    if row(key).await?.is_some() {
        return Ok(false);
    }
    crate::database::check_database_name(database, Driver::Postgres)?;
    let group = format!(
        "{}{}",
        config.mysql_tenant_user_prefix,
        laravel::str::random(ROLE_SUFFIX).to_ascii_lowercase()
    );
    let (first, second) = (format!("{group}_1"), format!("{group}_2"));
    let password = new_password();
    let mut admin = Admin::locked(&group).await?;
    if let Err(error) = admin.require_owner(database).await {
        admin.close().await;
        return Err(error);
    }
    // Letters, digits and `_` only in the names, a validated database name, and verifiers in
    // base64: no quote can be closed. One implicit transaction: every role and grant, or none.
    let login = "LOGIN INHERIT NOCREATEDB NOCREATEROLE NOSUPERUSER NOREPLICATION NOBYPASSRLS";
    let made = admin
        .run(format!(
            "CREATE ROLE \"{group}\" NOLOGIN NOINHERIT NOCREATEDB NOCREATEROLE NOSUPERUSER \
             NOREPLICATION NOBYPASSRLS; \
             CREATE ROLE \"{first}\" {login} PASSWORD '{}'; \
             CREATE ROLE \"{second}\" {login} PASSWORD '{}'; \
             GRANT \"{group}\" TO \"{first}\", \"{second}\" WITH INHERIT TRUE, SET FALSE; \
             {}",
            verifier(&password),
            verifier(&new_password()),
            database_grants(database, &group, config.tenant_temporary_tables),
        ))
        .await;
    if let Err(error) = made {
        admin.close().await;
        return Err(refusal(format!(
            "tenant `{key}`'s roles couldn't be created ({error}); nothing was made"
        )));
    }
    let checked = match logs_in(database, &first, &password).await {
        Ok(()) => grant_in(database, &group, &config).await,
        Err(reason) => Err(refusal(format!(
            "tenant `{key}`'s new role `{first}` doesn't log in ({reason})"
        ))),
    };
    let stored = match checked {
        Ok(()) => store_new(key, &first, &password).await,
        Err(error) => Err(error),
    };
    if let Err(error) = stored {
        let undone = abandon(&mut admin, database, &group).await;
        admin.close().await;
        return Err(refusal(format!(
            "tenant `{key}`'s roles were made but not kept ({error}); {}",
            match undone {
                Ok(()) => "they have been dropped".to_owned(),
                Err(undo) => format!(
                    "they COULDN'T BE DROPPED ({undo}): drop `{first}`, `{second}` and `{group}`"
                ),
            }
        )));
    }
    admin.close().await;
    Ok(true)
}

/// Insert `key`'s credentials row.
async fn store_new(key: &TenantKey, login: &str, password: &str) -> laravel::Result<()> {
    let encrypted = laravel::crypt::encrypt_string(password)?;
    central()?
        .query(
            "INSERT INTO tenant_database_users (tenant_key, username, password, created_at) \
             VALUES ($1, $2, $3, CURRENT_TIMESTAMP)",
        )
        .bind(key.as_str())
        .bind(login.to_owned())
        .bind(encrypted)
        .statement()
        .await?;
    Ok(())
}

/// The database-level grants: nothing for `PUBLIC`, `CONNECT` (and with `temporary`,
/// `TEMPORARY`) for `group`.
fn database_grants(database: &str, group: &str, temporary: bool) -> String {
    let temporary = if temporary {
        format!("GRANT TEMPORARY ON DATABASE \"{database}\" TO \"{group}\"")
    } else {
        format!("REVOKE TEMPORARY ON DATABASE \"{database}\" FROM \"{group}\"")
    };
    format!(
        "REVOKE ALL ON DATABASE \"{database}\" FROM PUBLIC; \
         GRANT CONNECT ON DATABASE \"{database}\" TO \"{group}\"; {temporary}"
    )
}

/// Grant `group` what it may use inside `database`, as the admin account, idempotently: run
/// before a tenant's first migration and after every migration run.
async fn grant_in(database: &str, group: &str, config: &TenancyConfig) -> laravel::Result<()> {
    let mut admin = Admin::in_database(database).await?;
    let granted = async {
        admin.require_owner(database).await?;
        // The schemas the admin account owns, and `public` (owned by `pg_database_owner`).
        let user = current_user(&mut admin).await?;
        let schemas = admin
            .texts(
                "SELECT quote_ident(nspname) FROM pg_catalog.pg_namespace \
                 WHERE (nspowner = (SELECT oid FROM pg_catalog.pg_roles WHERE rolname = $1) \
                 OR nspname = 'public') \
                 AND nspname NOT LIKE 'pg\\_%' AND nspname <> 'information_schema' \
                 ORDER BY nspname",
                &user,
            )
            .await?;
        let mut sql = format!(
            "REVOKE CREATE ON SCHEMA public FROM PUBLIC; \
             ALTER DEFAULT PRIVILEGES GRANT USAGE ON SCHEMAS TO \"{group}\"; \
             ALTER DEFAULT PRIVILEGES GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO \"{group}\"; \
             ALTER DEFAULT PRIVILEGES GRANT USAGE, SELECT ON SEQUENCES TO \"{group}\"; \
             ALTER DEFAULT PRIVILEGES GRANT EXECUTE ON ROUTINES TO \"{group}\"; {}",
            database_grants(database, group, config.tenant_temporary_tables)
        );
        for schema in &schemas {
            let _ = write!(
                sql,
                "; GRANT USAGE ON SCHEMA {schema} TO \"{group}\"; \
                 GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA {schema} TO \"{group}\"; \
                 GRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA {schema} TO \"{group}\"; \
                 GRANT EXECUTE ON ALL ROUTINES IN SCHEMA {schema} TO \"{group}\""
            );
        }
        // The marker is read-only to the tenant; the migrations table isn't its at all.
        for (table, select) in [
            (crate::provisioning::QUALIFIED_TABLE, true),
            (crate::migrations::TABLE, false),
        ] {
            let found = admin
                .texts(
                    "SELECT to_regclass($1)::text WHERE to_regclass($1) IS NOT NULL",
                    table,
                )
                .await?;
            if let Some(qualified) = found.first() {
                let _ = write!(sql, "; REVOKE ALL ON TABLE {qualified} FROM \"{group}\"");
                if select {
                    let _ = write!(sql, "; GRANT SELECT ON TABLE {qualified} TO \"{group}\"");
                }
            }
        }
        admin.run(sql).await
    }
    .await;
    admin.close().await;
    granted
}

#[cfg(feature = "postgres")]
async fn current_user(admin: &mut Admin) -> laravel::Result<String> {
    use laravel::db::sqlx::Row as _;
    let row = laravel::db::sqlx::query("SELECT current_user::text")
        .persistent(false)
        .fetch_one(&mut admin.0)
        .await?;
    Ok(row.try_get::<String, _>(0)?)
}

#[cfg(not(feature = "postgres"))]
#[allow(clippy::unused_async)]
async fn current_user(_admin: &mut Admin) -> laravel::Result<String> {
    Ok(String::new())
}

/// [`grant_in`] for `key`, whose roles exist: after a migration run, and for `tenants:db-users`.
/// Does nothing when `key` has no roles.
pub(crate) async fn grant(key: &TenantKey, database: &str) -> laravel::Result<()> {
    let config = with_config(Clone::clone)?;
    let Some((login, _)) = row(key).await? else {
        return Ok(());
    };
    let (group, _) = group_and_sibling(&login)?;
    grant_in(database, &group, &config).await
}

/// Undo half-made roles: revoke what they were granted in `database` (if it exists), then drop
/// them.
/// Hold the tenant's lock: the admin is given the roles' privileges for `DROP OWNED` and to end
/// their sessions, and the membership goes with the roles (or is revoked if they can't go).
async fn abandon(admin: &mut Admin, database: &str, group: &str) -> laravel::Result<()> {
    let (first, second) = (format!("{group}_1"), format!("{group}_2"));
    let existing = admin.existing(&[group, &first, &second]).await?;
    if existing.is_empty() {
        return Ok(());
    }
    let logins: Vec<&str> = existing
        .iter()
        .map(String::as_str)
        .filter(|role| *role != group)
        .collect();
    let all: Vec<&str> = existing.iter().map(String::as_str).collect();
    admin.inherit(&logins).await?;
    let dropped = async {
        for role in &logins {
            admin.end_sessions(role).await?;
        }
        let present = admin
            .texts(
                "SELECT datname::text FROM pg_catalog.pg_database WHERE datname = $1",
                database,
            )
            .await?;
        if !present.is_empty() {
            // `DROP OWNED` also revokes their grants and default privileges in this database,
            // and their grants on shared objects such as the database itself.
            let mut inside = Admin::in_database(database).await?;
            let revoked = inside.run(format!("DROP OWNED BY {}", quoted(&all))).await;
            inside.close().await;
            revoked?;
        }
        admin
            .run(format!("DROP ROLE IF EXISTS {}", quoted(&all)))
            .await
    }
    .await;
    if dropped.is_err() {
        let _ = admin.disinherit(&logins).await;
    }
    dropped
}

/// Drop `key`'s roles, if it has any, and forget its credentials: when provisioning made roles
/// for a database it then refused. Deprovisioning uses [`before_drop`].
/// Reads only the role name, so a password that can't be decrypted doesn't keep the roles.
pub(crate) async fn drop(key: &TenantKey) -> laravel::Result<bool> {
    let config = with_config(Clone::clone)?;
    let Some((login, _)) = row(key).await? else {
        return Ok(false);
    };
    let (group, _) = group_and_sibling(&login)?;
    let database = crate::driver::database_name(&config, key)?;
    let mut admin = Admin::locked(&group).await?;
    let dropped = abandon(&mut admin, &database, &group).await;
    admin.close().await;
    dropped.map_err(|error| {
        refusal(format!(
            "tenant `{key}`'s roles `{group}`, `{group}_1` and `{group}_2` weren't dropped \
             ({error}); its credentials are kept, so `tenants:doctor` keeps listing them"
        ))
    })?;
    forget(key).await?;
    Ok(true)
}

/// A tenant's roles between [`before_drop`] and its database's forced drop: the tenant's lock
/// held, the admin given its login roles' privileges so the drop may end their sessions.
pub(crate) struct Dropping {
    admin: Admin,
    key: TenantKey,
    group: String,
    logins: Vec<String>,
}

/// Before `key`'s database is dropped `WITH (FORCE)`: take its lock and give the admin its
/// login roles' privileges. `None` when it has no roles.
pub(crate) async fn before_drop(key: &TenantKey) -> laravel::Result<Option<Dropping>> {
    let Some((login, _)) = row(key).await? else {
        return Ok(None);
    };
    let (group, _) = group_and_sibling(&login)?;
    let mut admin = Admin::locked(&group).await?;
    let granted = async {
        let logins = admin
            .existing(&[&format!("{group}_1"), &format!("{group}_2")])
            .await?;
        let names: Vec<&str> = logins.iter().map(String::as_str).collect();
        admin.inherit(&names).await?;
        Ok::<_, laravel::Error>(logins)
    }
    .await;
    match granted {
        Ok(logins) => Ok(Some(Dropping {
            admin,
            key: key.clone(),
            group,
            logins,
        })),
        Err(error) => {
            admin.close().await;
            Err(refusal(format!(
                "tenant `{key}`'s roles couldn't be prepared for dropping its database ({error})"
            )))
        }
    }
}

impl Dropping {
    /// After the drop: when the database went, drop the roles and forget the credentials;
    /// otherwise revoke the membership [`before_drop`] granted. Releases the lock.
    pub(crate) async fn finish(mut self, database_dropped: bool) -> laravel::Result<()> {
        let names: Vec<&str> = self.logins.iter().map(String::as_str).collect();
        if !database_dropped {
            let revoked = self.admin.disinherit(&names).await;
            self.admin.close().await;
            return revoked;
        }
        let database = with_config(|config| crate::driver::database_name(config, &self.key))??;
        let dropped = abandon(&mut self.admin, &database, &self.group).await;
        self.admin.close().await;
        let group = &self.group;
        dropped.map_err(|error| {
            refusal(format!(
                "tenant `{}`'s roles `{group}`, `{group}_1` and `{group}_2` weren't dropped \
                 ({error}); its credentials are kept, so `tenants:doctor` keeps listing them",
                self.key
            ))
        })?;
        forget(&self.key).await
    }
}

/// Delete `key`'s credentials row.
async fn forget(key: &TenantKey) -> laravel::Result<()> {
    central()?
        .query("DELETE FROM tenant_database_users WHERE tenant_key = $1")
        .bind(key.as_str())
        .statement()
        .await?;
    Ok(())
}

/// Give `key` a new password on its idle login role, log in with it, store it, and switch
/// tenant connections to that role.
///
/// The stored login role keeps working until [`discard_old`], so connections other processes
/// open meanwhile still log in. When the stored password no longer logs in (the tenant changed
/// it with `ALTER ROLE CURRENT_USER PASSWORD`, or it was changed outside the package), nothing
/// is worth keeping: the old login role gets a random password nothing stores and its sessions
/// end at once. Neither needs the old password.
pub(crate) async fn rotate(key: &TenantKey) -> laravel::Result<String> {
    let config = with_config(Clone::clone)?;
    let database = crate::driver::database_name(&config, key)?;
    let (active, encrypted) = row(key).await?.ok_or_else(|| {
        refusal(format!(
            "tenant `{key}` has no PostgreSQL role; run `tenants:db-users --tenant={key}`"
        ))
    })?;
    let (group, idle) = group_and_sibling(&active)?;
    // A password that can't be decrypted counts as one that doesn't log in.
    let works = match laravel::crypt::decrypt_string(&encrypted) {
        Ok(password) => logs_in(&database, &active, &password).await.is_ok(),
        Err(_) => false,
    };
    let password = new_password();
    let mut admin = Admin::locked(&group).await?;
    // Settings the tenant gave either login role (`ALTER ROLE CURRENT_USER SET`, such as
    // `default_transaction_read_only`) go first: the role being switched to starts clean.
    let changed = async {
        admin.reset_settings(&idle).await?;
        admin.reset_settings(&active).await?;
        admin
            .run(format!(
                "ALTER ROLE \"{idle}\" LOGIN PASSWORD '{}'",
                verifier(&password)
            ))
            .await
    }
    .await;
    let checked = match changed {
        Ok(()) => logs_in(&database, &idle, &password)
            .await
            .map_err(|reason| {
                refusal(format!(
                    "tenant `{key}`'s role `{idle}` doesn't log in with its new password ({reason})"
                ))
            }),
        Err(error) => Err(error),
    };
    let stored = match checked {
        Ok(()) => store_rotated(key, &idle, &password).await,
        Err(error) => Err(error),
    };
    if let Err(error) = stored {
        // Nothing stores the new password: leave the idle role with none anyone knows.
        let scrambled = admin.scramble(&idle).await;
        admin.close().await;
        return Err(refusal(format!(
            "tenant `{key}`'s password wasn't rotated ({error}); its stored role `{active}` is \
             unchanged{}",
            match scrambled {
                Ok(()) => String::new(),
                Err(scramble) => format!(
                    ", and `{idle}` COULDN'T BE RESET ({scramble}): \
                     `ALTER ROLE \"{idle}\" PASSWORD NULL`"
                ),
            }
        )));
    }
    if works {
        // A membership a crash left on either login role goes too.
        let cleared = admin.disinherit(&[&active, &idle]).await;
        admin.close().await;
        cleared?;
        return Ok(format!(
            "rotated its password: connections now log in as `{idle}`; `{active}` keeps \
             working until --discard-old"
        ));
    }
    let discarded = admin.scramble(&active).await;
    admin.close().await;
    match discarded {
        Ok(()) => Ok(format!(
            "repaired: its stored password didn't log in as `{active}`, so connections now log \
             in as `{idle}` with a new one, `{active}`'s password was discarded and its \
             sessions ended, and both roles' own settings were reset"
        )),
        Err(error) => Err(refusal(format!(
            "tenant `{key}` now logs in as `{idle}` with a new password, but `{active}`, whose \
             stored password didn't log in, COULDN'T BE RESET ({error}): \
             `ALTER ROLE \"{active}\" PASSWORD NULL`"
        ))),
    }
}

async fn store_rotated(key: &TenantKey, login: &str, password: &str) -> laravel::Result<()> {
    let encrypted = laravel::crypt::encrypt_string(password)?;
    let updated = central()?
        .query(
            "UPDATE tenant_database_users SET username = $1, password = $2, \
             rotated_at = CURRENT_TIMESTAMP WHERE tenant_key = $3",
        )
        .bind(login.to_owned())
        .bind(encrypted)
        .bind(key.as_str())
        .statement()
        .await?;
    if updated.rows_affected() == 0 {
        return Err(refusal(format!("tenant `{key}`'s credentials row is gone")));
    }
    Ok(())
}

/// Stop `key`'s previous login role working, after a [`rotate`]: give it a random password
/// nothing stores and end its sessions.
pub(crate) async fn discard_old(key: &TenantKey) -> laravel::Result<String> {
    let Some((active, _)) = row(key).await? else {
        return Err(refusal(format!(
            "tenant `{key}` has no PostgreSQL role; run `tenants:db-users --tenant={key}`"
        )));
    };
    let (group, idle) = group_and_sibling(&active)?;
    let mut admin = Admin::locked(&group).await?;
    let scrambled = match admin.scramble(&idle).await {
        // A membership a crash left on the stored role goes too.
        Ok(()) => admin.disinherit(&[&active]).await,
        Err(error) => Err(error),
    };
    admin.close().await;
    scrambled.map_err(|error| {
        refusal(format!(
            "tenant `{key}`'s previous role `{idle}` wasn't reset ({error})"
        ))
    })?;
    Ok(format!(
        "discarded `{idle}`'s password and ended its sessions"
    ))
}

/// What's wrong with `key`'s credential, for `tenants:doctor`: no row, a password that can't be
/// decrypted or is empty, or a stored password that doesn't log in. `None` when nothing is.
pub(crate) async fn credential_problem(key: &TenantKey, database: &str) -> Option<String> {
    let credentials = match credentials(key).await {
        Ok(None) => return Some("no PostgreSQL role is stored for it".to_owned()),
        Err(error) => return Some(format!("its stored credentials can't be read: {error}")),
        Ok(Some(credentials)) if credentials.password.is_empty() => {
            return Some("its stored password is empty".to_owned());
        }
        Ok(Some(credentials)) => credentials,
    };
    logs_in(database, &credentials.username, &credentials.password)
        .await
        .err()
        .map(|reason| {
            format!(
                "its stored password doesn't log in as `{}` ({reason})",
                credentials.username
            )
        })
}

/// Inside `key`'s database: tables its roles can't read, and objects they own (they should own
/// nothing). `None` when nothing is wrong or it has no roles.
pub(crate) async fn privilege_problem(key: &TenantKey, database: &str) -> Option<String> {
    let Ok(Some((login, _))) = row(key).await else {
        return None;
    };
    let (group, _) = group_and_sibling(&login).ok()?;
    let mut admin = match Admin::in_database(database).await {
        Ok(admin) => admin,
        Err(error) => return Some(format!("its database couldn't be checked: {error}")),
    };
    let found = admin
        .texts(
            "SELECT concat_ws(' | ', \
               (SELECT 'can''t read ' || string_agg(c.oid::regclass::text, ', ' ORDER BY 1) \
                FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f') \
                AND n.nspname NOT LIKE 'pg\\_%' AND n.nspname <> 'information_schema' \
                AND c.relname <> 'tenant_migrations' \
                AND NOT has_table_privilege($1, c.oid, 'SELECT')), \
               (SELECT 'owns ' || string_agg(c.oid::regclass::text, ', ' ORDER BY 1) \
                FROM pg_catalog.pg_class c \
                WHERE pg_catalog.pg_get_userbyid(c.relowner) IN ($1, $1 || '_1', $1 || '_2')))",
            &group,
        )
        .await;
    admin.close().await;
    match found {
        Ok(found) => found.into_iter().find(|text| !text.is_empty()),
        Err(error) => Some(format!("its database couldn't be checked: {error}")),
    }
}

/// Roles under the prefix that belong to no stored credential: what a deprovision couldn't
/// drop, or roles a failed run left. Each with its group's name.
pub(crate) async fn leftover_roles(stored: &[String]) -> laravel::Result<Vec<String>> {
    let config = with_config(Clone::clone)?;
    let mut admin = Admin::open().await?;
    let pattern = prefix_pattern(&config);
    let found = admin
        .texts(
            "SELECT rolname::text FROM pg_catalog.pg_roles WHERE rolname LIKE $1 ORDER BY 1",
            &pattern,
        )
        .await;
    admin.close().await;
    let groups: Vec<String> = stored
        .iter()
        .filter_map(|login| group_and_sibling(login).ok().map(|(group, _)| group))
        .collect();
    let shape = |role: &str| {
        let rest = role
            .strip_prefix(config.mysql_tenant_user_prefix.as_str())
            .unwrap_or_default();
        let base = rest
            .strip_suffix("_1")
            .or_else(|| rest.strip_suffix("_2"))
            .unwrap_or(rest);
        base.len() == ROLE_SUFFIX
            && base
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    };
    Ok(found?
        .into_iter()
        .filter(|role| shape(role))
        .filter(|role| {
            let group = group_and_sibling(role).map_or_else(|_| role.clone(), |(group, _)| group);
            !groups.contains(&group)
        })
        .collect())
}

/// Every database on the server a tenant login role could connect to besides its own: through
/// `PUBLIC`'s `CONNECT` (`postgres` and `template1` have it by default, and so does any
/// database whose owner never revoked it), or through a grant to one of the tenant roles for a
/// database that isn't theirs. Each as `(database, who)`, where `who` is `PUBLIC` or a role.
pub(crate) async fn connectable_databases() -> laravel::Result<Vec<(String, String)>> {
    let config = with_config(Clone::clone)?;
    let pattern = prefix_pattern(&config);
    let mut admin = Admin::open().await?;
    let rows = async {
        #[cfg(feature = "postgres")]
        {
            use laravel::db::sqlx::Row as _;
            let rows = laravel::db::sqlx::query(
                "SELECT d.datname::text, CASE WHEN a.grantee = 0 THEN 'PUBLIC' \
                 ELSE pg_catalog.pg_get_userbyid(a.grantee)::text END \
                 FROM pg_catalog.pg_database d, \
                 LATERAL aclexplode(coalesce(d.datacl, acldefault('d', d.datdba))) a \
                 WHERE d.datallowconn AND a.privilege_type = 'CONNECT' \
                 AND (a.grantee = 0 OR pg_catalog.pg_get_userbyid(a.grantee) LIKE $1) \
                 ORDER BY 1, 2",
            )
            .bind(pattern)
            .persistent(false)
            .fetch_all(&mut admin.0)
            .await?;
            rows.iter()
                .map(|row| Ok((row.try_get::<String, _>(0)?, row.try_get::<String, _>(1)?)))
                .collect::<laravel::Result<Vec<_>>>()
        }
        #[cfg(not(feature = "postgres"))]
        {
            let _ = (pattern, &mut admin);
            laravel::Result::<Vec<(String, String)>>::Ok(Vec::new())
        }
    }
    .await;
    admin.close().await;
    // A tenant group's grant on its own database is expected.
    let mut own = std::collections::HashMap::new();
    for (key, login) in listed().await? {
        if let (Ok(parsed), Ok((group, _))) = (TenantKey::parse(&key), group_and_sibling(&login)) {
            own.insert(group, crate::driver::database_name(&config, &parsed)?);
        }
    }
    Ok(rows?
        .into_iter()
        .filter(|(database, who)| own.get(who) != Some(database))
        .collect())
}

/// The `LIKE` pattern for every role under the prefix.
fn prefix_pattern(config: &TenancyConfig) -> String {
    format!(
        "{}%",
        config
            .mysql_tenant_user_prefix
            .replace('\\', "\\\\")
            .replace('_', "\\_")
    )
}

/// Every role under the prefix the admin holds an `INHERIT` membership in: what a crash between
/// granting and revoking leaves. The next terminate on the tenant clears it too.
pub(crate) async fn admin_memberships() -> laravel::Result<Vec<String>> {
    let config = with_config(Clone::clone)?;
    let mut admin = Admin::open().await?;
    let found = admin
        .texts(
            "SELECT r.rolname::text FROM pg_catalog.pg_auth_members m \
             JOIN pg_catalog.pg_roles r ON r.oid = m.roleid \
             WHERE m.member = (SELECT oid FROM pg_catalog.pg_roles WHERE rolname = current_user) \
             AND m.inherit_option AND r.rolname LIKE $1 ORDER BY 1",
            &prefix_pattern(&config),
        )
        .await;
    admin.close().await;
    found
}

/// Revoke the admin's `INHERIT` memberships in `roles`, each under its tenant's lock.
pub(crate) async fn revoke_admin_memberships(roles: &[String]) -> laravel::Result<()> {
    for role in roles {
        let role = checked_role(role.clone())?;
        let group = group_and_sibling(&role).map_or_else(|_| role.clone(), |(group, _)| group);
        let mut admin = Admin::locked(&group).await?;
        let revoked = admin.disinherit(&[&role]).await;
        admin.close().await;
        revoked?;
    }
    Ok(())
}

/// Every per-role setting on a role under the prefix, as `(role, where, settings)`: what
/// `ALTER ROLE CURRENT_USER SET` from inside a tenant leaves. `where` is a database, or `every
/// database`. `tenants:db-users --rotate` resets them.
pub(crate) async fn role_settings() -> laravel::Result<Vec<(String, String, String)>> {
    let config = with_config(Clone::clone)?;
    let mut admin = Admin::open().await?;
    let found = async {
        #[cfg(feature = "postgres")]
        {
            use laravel::db::sqlx::Row as _;
            let rows = laravel::db::sqlx::query(
                "SELECT r.rolname::text, coalesce(d.datname::text, 'every database'), \
                 array_to_string(s.setconfig, ', ') \
                 FROM pg_catalog.pg_db_role_setting s \
                 JOIN pg_catalog.pg_roles r ON r.oid = s.setrole \
                 LEFT JOIN pg_catalog.pg_database d ON d.oid = s.setdatabase \
                 WHERE r.rolname LIKE $1 ORDER BY 1, 2",
            )
            .bind(prefix_pattern(&config))
            .persistent(false)
            .fetch_all(&mut admin.0)
            .await?;
            rows.iter()
                .map(|row| {
                    Ok((
                        row.try_get::<String, _>(0)?,
                        row.try_get::<String, _>(1)?,
                        row.try_get::<String, _>(2)?,
                    ))
                })
                .collect::<laravel::Result<Vec<_>>>()
        }
        #[cfg(not(feature = "postgres"))]
        {
            let _ = (&config, &mut admin);
            laravel::Result::<Vec<(String, String, String)>>::Ok(Vec::new())
        }
    }
    .await;
    admin.close().await;
    found
}

/// The central database, when `PUBLIC` may connect to it: tenant roles then can too.
pub(crate) struct CentralConnect {
    /// Its name.
    pub(crate) database: String,
    /// Its owner.
    pub(crate) owner: String,
    /// The admin account (the template's role).
    pub(crate) admin: String,
}

impl CentralConnect {
    /// Whether the admin account owns it, so the package may revoke `PUBLIC`'s `CONNECT`.
    pub(crate) fn owned(&self) -> bool {
        self.owner == self.admin
    }

    /// The statement that closes it, for its owner to run.
    pub(crate) fn statement(&self) -> String {
        format!(
            "REVOKE CONNECT ON DATABASE \"{}\" FROM PUBLIC",
            self.database
        )
    }
}

/// The central database, if `PUBLIC` has `CONNECT` on it; `None` when it hasn't, or the central
/// connection's database can't be told.
pub(crate) async fn central_connect() -> laravel::Result<Option<CentralConnect>> {
    let config = with_config(Clone::clone)?;
    let Some(database) =
        crate::connections::database_of(&crate::driver::central_connection_name(&config))
    else {
        return Ok(None);
    };
    let mut admin = Admin::open().await?;
    let found = admin
        .texts(
            "SELECT pg_catalog.pg_get_userbyid(d.datdba)::text || '|' || current_user::text \
             FROM pg_catalog.pg_database d \
             WHERE d.datname = $1 AND EXISTS (SELECT 1 FROM \
             aclexplode(coalesce(d.datacl, acldefault('d', d.datdba))) a \
             WHERE a.grantee = 0 AND a.privilege_type = 'CONNECT')",
            &database,
        )
        .await;
    admin.close().await;
    Ok(found?.first().map(|found| {
        let (owner, admin) = found.split_once('|').unwrap_or_default();
        CentralConnect {
            database: database.clone(),
            owner: owner.to_owned(),
            admin: admin.to_owned(),
        }
    }))
}

/// Revoke `PUBLIC`'s `CONNECT` on the central database, which the admin account owns: the
/// setup step `tenants:db-users` takes.
pub(crate) async fn revoke_central_connect(central: &CentralConnect) -> laravel::Result<()> {
    crate::database::check_database_name(&central.database, Driver::Postgres)?;
    if !central.owned() {
        return Err(refusal(format!(
            "the central database {} is owned by `{}`, not the admin account `{}`",
            central.database, central.owner, central.admin
        )));
    }
    let mut admin = Admin::open().await?;
    let revoked = admin.run(central.statement()).await;
    admin.close().await;
    revoked
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "postgres")]
    use super::base64;
    use super::group_and_sibling;

    #[cfg(feature = "postgres")]
    #[test]
    fn base64_matches_the_standard_alphabet_and_padding() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foob"), "Zm9vYg==");
        assert_eq!(base64(&[0xfb, 0xff, 0xfe]), "+//+");
    }

    #[test]
    fn login_roles_pair_up() {
        let (group, sibling) = group_and_sibling("tnt_abc_1").unwrap();
        assert_eq!((group.as_str(), sibling.as_str()), ("tnt_abc", "tnt_abc_2"));
        let (group, sibling) = group_and_sibling("tnt_abc_2").unwrap();
        assert_eq!((group.as_str(), sibling.as_str()), ("tnt_abc", "tnt_abc_1"));
        assert!(group_and_sibling("tnt_abc").is_err());
    }

    /// RFC 7677's example: user `user`, password `pencil`, salt `W22ZaJ0SNY7soEsUEjb6gQ==`,
    /// 4096 iterations. The server signature in its exchange (`v=…`) is `HMAC(ServerKey,
    /// AuthMessage)`; recomputing it from the verifier's `ServerKey` checks the whole derivation.
    #[cfg(feature = "postgres")]
    #[test]
    fn scram_verifier_matches_rfc_7677() {
        use hmac::{KeyInit as _, Mac as _};
        let salt = decode("W22ZaJ0SNY7soEsUEjb6gQ==");
        let verifier = super::scram_verifier("pencil", &salt);
        let (head, keys) = verifier.split_once('$').unwrap().1.split_once('$').unwrap();
        assert_eq!(head, "4096:W22ZaJ0SNY7soEsUEjb6gQ==");
        let (_, server_key) = keys.split_once(':').unwrap();
        let auth_message = "n=user,r=rOprNGfwEbeRWgbNEkqO,\
            r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,s=W22ZaJ0SNY7soEsUEjb6gQ==,\
            i=4096,c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0";
        let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(&decode(server_key)).unwrap();
        mac.update(auth_message.as_bytes());
        assert_eq!(
            base64(&mac.finalize().into_bytes()),
            "6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4="
        );
    }

    #[cfg(feature = "postgres")]
    fn decode(text: &str) -> Vec<u8> {
        const ALPHABET: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut bits = 0u32;
        let mut count = 0;
        let mut out = Vec::new();
        for byte in text.bytes().filter(|byte| *byte != b'=') {
            let value = ALPHABET.iter().position(|c| *c == byte).unwrap();
            bits = (bits << 6) | u32::try_from(value).unwrap();
            count += 6;
            if count >= 8 {
                count -= 8;
                out.push(u8::try_from((bits >> count) & 0xff).unwrap());
            }
        }
        out
    }
}
