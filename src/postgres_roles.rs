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
//!   [`tenant_user_prefix`](crate::TenancyConfig::tenant_user_prefix) plus 12
//!   random letters and digits:
//!   - a group role (`NOLOGIN`), which holds the tenant's privileges: `CONNECT` on its own
//!     database and nothing else on the server; `USAGE` on its schemas; `SELECT`, `INSERT`,
//!     `UPDATE` and `DELETE` on its tables; `USAGE` and `SELECT` on sequences; `EXECUTE` on
//!     routines that aren't `SECURITY DEFINER` or pin `pg_temp` last; `SELECT` only on the
//!     provisioning marker; nothing on `tenant_migrations` or the migration lock table; it owns
//!     the tenant's large objects; never `TEMPORARY`;
//!   - two login roles, `…_1` and `…_2`, members of the group, which rotation alternates
//!     between. Tenant connections log in as the one stored; the other has a random password
//!     nothing stores.
//! - **The admin holds no standing privileges of a tenant's roles.** Having created them, it
//!   holds the `ADMIN`-only membership PostgreSQL 16 gives a role's creator, which lets it
//!   change their passwords, grant and drop them, and nothing else. To end a login role's
//!   sessions (`--discard-old`, the `--rotate` repair, a forced drop of the tenant's database),
//!   it grants itself membership in that role (`INHERIT TRUE, SET FALSE`), ends them, and
//!   revokes it, under a per-tenant lock (a row in the central `tenant_database_user_locks`
//!   table, which tenant roles can't reach), so two processes acting on one tenant wait for each
//!   other; each reads the stored role inside it, and ends by logging in with what's stored. A membership a crash leaves behind is cleared by the next of these on that tenant,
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
//! letters and digits. By default the server is sent a SCRAM-SHA-256 verifier computed here
//! (`PASSWORD 'SCRAM-SHA-256$4096:…'`), never the password, so no statement or server log holds
//! it. With [`TenantUserPasswords::Plaintext`] (for servers that refuse verifiers, such as Neon)
//! the server is sent the password itself, only over TLS with full verification or on loopback.
//! Either way the statement is sent on a session of the package's own: from a
//! database manager the application never sees, so no query listener or hook of the package or
//! the application is given it, and with its statement cache off. Each such statement is sent
//! alone as an unnamed statement in one round trip, never as text and never prepared under a
//! name: `tokio-postgres` logs the text of every simple query and every statement it prepares
//! through `log` at `DEBUG`, which Laravel Rust forwards to `tracing`, and logs nothing for an
//! unnamed one. It's never cached or sent twice. Laravel Rust's `db_query` trace span carries
//! the statement with every literal replaced by `?`, so no log or trace event holds the password
//! or verifier.
//! An error from such a statement, `COMMIT` included, has every password and verifier it held
//! removed before it's returned, and the framework's error, which quotes the statement, is
//! dropped. Every new password is checked by logging in before
//! it's stored. Stored encrypted with the application key, in the central `tenant_database_users`
//! table, as MySQL's are (see [`tenant_users`](crate::tenant_users)).
//!
//! # What it doesn't cover
//!
//! A tenant login role may still `ALTER ROLE CURRENT_USER PASSWORD` or `… SET`: PostgreSQL lets
//! any role change its own. It affects only that login role, and fails closed: the stored
//! password stops working, `tenants:doctor` reports it, and `tenants:db-users --rotate --repair`
//! repairs it without the old password (plain `--rotate` refuses, and only a password the server
//! rejects is repaired). `postgres` and `template1` grant `CONNECT` to `PUBLIC` by
//! default, and only their owner (usually a superuser) can revoke it: `tenants:doctor` lists
//! every database a tenant role can connect to besides its own. Every role can list every
//! database (so every tenant's key), role and session on the server.
//!
//! A `SECURITY DEFINER` routine a tenant migration creates runs as the admin account. One whose
//! `search_path` doesn't end with `pg_temp` as an element of its own, split as the server splits
//! it, fails every migration run, `tenants:db-users` and `tenants:doctor`, and has `EXECUTE`
//! revoked. `EXECUTE` is default-deny: `PUBLIC` holds it on none of the admin account's
//! routines, and the group only on those a grant run checked, so a migration run that fails
//! before the check leaves nothing new callable.

use std::fmt::Write as _;
#[cfg(not(feature = "postgres"))]
use std::future::{Ready, ready};

use laravel::db::Connection;
use laravel::db::Driver;

use crate::config::with_config;
use crate::tenant_lock::CentralLock;
use crate::tenant_users::{Credentials, Stored, changed_since, hold, still_ours, stored_after_all};
use crate::{TenancyConfig, TenancyError, TenantKey, TenantUserPasswords};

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

/// A routine and its `search_path` setting, if it has one.
type Setting = (String, Option<String>);

/// The package's own objects in a tenant database, as `oid`s: the marker, `tenant_migrations`
/// and every sequence it owns, and the migration lock table. Granted apart from the sweep: the
/// marker read-only, the rest not at all.
macro_rules! package_objects {
    () => {
        "SELECT c.oid FROM pg_catalog.pg_class c \
         WHERE c.oid IN (to_regclass('public.tenant_provisioning'), \
         to_regclass('tenant_migrations'), to_regclass('public.tenant_migration_lock')) \
         UNION SELECT d.objid FROM pg_catalog.pg_depend d \
         WHERE d.classid = 'pg_catalog.pg_class'::regclass \
         AND d.refclassid = 'pg_catalog.pg_class'::regclass \
         AND d.refobjid = to_regclass('tenant_migrations') AND d.deptype IN ('a', 'i')"
    };
}

/// The schemas the sweep grants in: those the admin account (`$1`) owns, and `public`.
macro_rules! granted_schema {
    () => {
        "(n.nspowner = (SELECT oid FROM pg_catalog.pg_roles WHERE rolname = $1::text) \
         OR n.nspname = 'public') \
         AND n.nspname NOT LIKE 'pg\\_%' AND n.nspname <> 'information_schema'"
    };
}

/// Not one of PostgreSQL's own schemas.
#[cfg(feature = "postgres")]
const NOT_SYSTEM: &str = "n.nspname NOT LIKE 'pg\\_%' AND n.nspname <> 'information_schema'";

/// `sql`, one of this module's questions about a tenant's database, for a tenant whose whole world
/// is `schema` in the central database: about that schema only, and not about temporary objects,
/// which every role that connects there may make (each session its own, and last on the path).
#[cfg(feature = "postgres")]
fn within(sql: &str, schema: &str) -> String {
    let only = format!("n.nspname = '{schema}'");
    crate::schemas::in_schema(
        &sql.replace(granted_schema!(), &only)
            .replace(NOT_SYSTEM, &only)
            .replace(
                "has_database_privilege(r.oid, current_database(), 'TEMPORARY')",
                "false",
            ),
        schema,
    )
}

/// Not a member of an extension: an extension's objects are its own business.
macro_rules! not_extension_member {
    ($catalog:literal, $oid:literal) => {
        concat!(
            "NOT EXISTS (SELECT 1 FROM pg_catalog.pg_depend e WHERE e.classid = '",
            $catalog,
            "'::regclass AND e.objid = ",
            $oid,
            " AND e.deptype = 'e')"
        )
    };
}

/// Whether tenants get their own PostgreSQL roles: the switch is on, in database-per-tenant
/// mode, and tenants are on PostgreSQL.
///
/// On a [registered server](crate::servers), whatever the setting: tenants there have accounts
/// of their own unless the server was registered without them.
pub(crate) fn enabled(config: &TenancyConfig) -> bool {
    let postgres = config.mode == crate::Mode::Database
        && crate::driver::tenant_driver(config).is_ok_and(|driver| driver == Driver::Postgres);
    match crate::servers::current() {
        Some(server) => postgres && server.tenant_accounts(),
        None => postgres && config.tenant_database_users,
    }
}

fn refusal(reason: impl Into<String>) -> laravel::Error {
    TenancyError::PostgresTenantRoles {
        reason: reason.into(),
    }
    .into_error()
}

/// At boot, whatever the driver: refuse `tenant_temporary_tables`, which this release
/// withdrew.
pub(crate) fn refuse_withdrawn(config: &TenancyConfig) -> laravel::Result<()> {
    if config.tenant_temporary_tables {
        return Err(refusal(
            "`tenant_temporary_tables` isn't available in this release: a temporary object \
             can shadow what a SECURITY DEFINER routine owned by the admin account looks up, so \
             tenant roles are never granted TEMPORARY. Temporary tables arrive with the \
             per-tenant owner role (see the roadmap). Remove the setting",
        ));
    }
    Ok(())
}

/// Fail unless the prefix can make role names that fit the credentials table.
pub(crate) fn check_settings(config: &TenancyConfig) -> laravel::Result<()> {
    refuse_withdrawn(config)?;
    let prefix = config.account_prefix();
    if prefix.is_empty()
        || prefix.len() > MAX_PREFIX
        || !prefix
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        return Err(refusal(format!(
            "`tenant_user_prefix` must be 1 to {MAX_PREFIX} lowercase letters, digits or \
             `_` on PostgreSQL"
        )));
    }
    Ok(())
}

/// At boot, with the switch on: refuse a server older than PostgreSQL 16, or a template role
/// without `CREATEROLE`. Runs one query on `template`.
#[cfg(feature = "postgres")]
pub(crate) async fn check_server(template: &Connection) -> laravel::Result<()> {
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
    judge_server(&found)
}

/// At boot, with [`TenantUserPasswords::Plaintext`]: refuse unless the template connection, the
/// admin account's, is on loopback or a Unix socket or uses `sslmode=verify-full`. There is no
/// override: a password sent in the clear, or to a server whose certificate isn't checked,
/// could be read on the way.
#[cfg(feature = "postgres")]
#[allow(clippy::unused_async, reason = "kept async for the boot check's call")]
pub(crate) async fn check_transport(template: &Connection) -> laravel::Result<()> {
    judge_connection(template.name(), template.configuration())
}

/// [`judge_transport`] on what `config` connects with, as Laravel Rust reads it.
#[cfg(feature = "postgres")]
fn judge_connection(
    name: &str,
    config: &laravel::config::database::ConnectionConfig,
) -> laravel::Result<()> {
    let options = crate::connections::postgres_options(&config.source).ok_or_else(|| {
        refusal(format!(
            "the connection `{name}`, which sets tenant role passwords, can't be read as a \
             PostgreSQL connection, so its transport can't be checked"
        ))
    })?;
    if config.write.is_some() || config.read.is_some() {
        return Err(refusal(format!(
            "the connection `{name}`, which sets tenant role passwords, has read or write \
             endpoints, whose transport isn't checked: give it one URL"
        )));
    }
    judge_transport(name, &options)
}

/// [`check_transport`]'s verdict on the connection `name`'s options.
#[cfg(feature = "postgres")]
pub(crate) fn judge_transport(
    name: &str,
    options: &laravel::config::database::PostgresOptions,
) -> laravel::Result<()> {
    use laravel::config::database::SslMode;
    if options.socket.is_some()
        || crate::servers::is_loopback(&options.host)
        || options.ssl_mode == SslMode::VerifyFull
    {
        return Ok(());
    }
    Err(refusal(format!(
        "`tenant_user_passwords = TenantUserPasswords::Plaintext` sends each tenant role's \
         password to the server as written, so the connection `{name}`, which sets them, must \
         verify the server's certificate and host name: add `sslmode=verify-full` to its URL \
         (with `sslrootcert` naming the only CA file to trust, when the bundled and system \
         roots shouldn't be), or use a server on loopback. There is no override"
    )))
}

/// [`check_server`]'s verdict on what the server said: `number|version|role|createrole|createdb`,
/// each flag `yes` or `no`.
#[cfg(feature = "postgres")]
fn judge_server(found: &str) -> laravel::Result<()> {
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
fn central() -> laravel::Result<Connection> {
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
            "SELECT tenant_key, username, password, server FROM tenant_database_users \
             WHERE tenant_key = $1::text",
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
    crate::servers::check_account_server(key, row.try_get::<Option<String>>("server")?.as_deref())?;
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
    // The current server's accounts only.
    let rows = central()?
        .query("SELECT tenant_key, username, server FROM tenant_database_users ORDER BY tenant_key")
        .select()
        .await?;
    let server = crate::servers::current_name();
    let mut listed = Vec::new();
    for row in &rows {
        let key = row.try_get::<String>("tenant_key")?;
        if row.try_get::<Option<String>>("server")? == server
            && !crate::tenant_users::retired::is_retired(&key)
        {
            listed.push((key, row.try_get("username")?));
        }
    }
    Ok(listed)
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

/// What a role statement gives as `password`'s value, for `mode`: a SCRAM-SHA-256 verifier with a
/// new salt, or the password itself. The password is letters and digits only (see
/// [`new_password`]), so neither can close the quote it's put in.
#[cfg(feature = "postgres")]
fn password_literal(password: &str, mode: TenantUserPasswords) -> laravel::Result<String> {
    if !password.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return Err(refusal(
            "a generated password isn't letters and digits only",
        ));
    }
    Ok(match mode {
        TenantUserPasswords::Plaintext => password.to_owned(),
        _ => verifier(password),
    })
}

/// Run `with_passwords` (the statements holding passwords, redacted by `secrets` on failure),
/// then `rest`, in one transaction on `admin`: all or nothing, with no password in the query
/// string that runs the grants, so a failing grant can't make the server log one.
#[cfg(feature = "postgres")]
async fn with_secrets(
    admin: &mut Admin,
    with_passwords: String,
    rest: String,
    secrets: &[String],
) -> laravel::Result<()> {
    // A transaction pins its connection: if the session were lost part way, the rest fails
    // rather than run on another session outside the transaction.
    let mut transaction = admin.0.begin().await?;
    let done = async {
        for statement in with_passwords.split("; ").map(str::trim) {
            let statement = statement.trim_end_matches(';');
            if !statement.is_empty() {
                run_secret_in(&mut transaction, statement.to_owned(), secrets).await?;
            }
        }
        if !rest.trim().is_empty() {
            transaction
                .query(laravel::db::AssertSqlSafe(rest))
                .unprepared()
                .await
                .map_err(|error| redacted_error(&error, secrets))?;
        }
        Ok(())
    }
    .await;
    match done {
        // Redacted too: Neon applies role changes at commit, so its refusal arrives here.
        Ok(()) => transaction
            .commit()
            .await
            .map_err(|error| redacted_error(&error, secrets)),
        Err(error) => {
            let _ = transaction.rollback().await;
            Err(error)
        }
    }
}

#[cfg(not(feature = "postgres"))]
#[allow(clippy::unused_async)]
async fn with_secrets(
    _admin: &mut Admin,
    _with_passwords: String,
    _rest: String,
    _secrets: &[String],
) -> laravel::Result<()> {
    Ok(())
}

/// Run `sql`, one statement that holds a password, in `transaction`; a failure is returned as
/// [`redacted_error`].
///
/// Sent as one statement, never as text (`unprepared`): `tokio-postgres` logs the text of every
/// simple query, and every statement it prepares, through the `log` crate at `DEBUG`, which
/// Laravel Rust forwards to `tracing`. On the admin session, whose statement cache is off, one
/// statement goes as an unnamed statement in one round trip (`execute_typed`), which logs
/// nothing; Laravel's own span records it with the literal replaced by `?`.
#[cfg(feature = "postgres")]
async fn run_secret_in(
    transaction: &mut laravel::db::Transaction<'static>,
    sql: String,
    secrets: &[String],
) -> laravel::Result<()> {
    transaction
        .query(laravel::db::AssertSqlSafe(sql))
        .statement()
        .await
        .map(|_| ())
        .map_err(|error| redacted_error(&error, secrets))
}

/// `error`, from a statement that held `secrets`, as a new error holding only the server's
/// message (or the driver's own text) with each of them [redacted](redacted). Laravel's error
/// quotes the statement whole, so it's dropped here and never returned.
#[cfg(feature = "postgres")]
fn redacted_error(error: &laravel::Error, secrets: &[String]) -> laravel::Error {
    laravel::Error::msg(redacted(&crate::session::message(error), secrets))
}

/// `sql`'s `;`-separated statements split into those that set a password and the rest, each
/// part keeping its statements' order and ending with `; ` when it isn't empty.
fn split_password_statements(sql: &str) -> (String, String) {
    let (mut passwords, mut rest) = (String::new(), String::new());
    for statement in sql.split("; ").map(str::trim).filter(|s| !s.is_empty()) {
        let statement = statement.trim_end_matches(';');
        let part = if statement.contains(" PASSWORD '") {
            &mut passwords
        } else {
            &mut rest
        };
        part.push_str(statement);
        part.push_str("; ");
    }
    (passwords, rest)
}

/// The configured [`TenantUserPasswords`].
fn password_mode() -> laravel::Result<TenantUserPasswords> {
    with_config(|config| config.tenant_user_passwords)
}

/// The text Neon's control plane answers a verifier with.
#[cfg(feature = "postgres")]
const PLAINTEXT_ONLY: &str = "only supports being given plaintext passwords";

/// `message` with every one of `secrets` (passwords and the literals sent for them) replaced by
/// `[redacted]`, and, when the server refused a verifier as Neon does, the setting to change.
#[cfg(feature = "postgres")]
fn redacted(message: &str, secrets: &[String]) -> String {
    let mut message = message.to_owned();
    for secret in secrets.iter().filter(|secret| !secret.is_empty()) {
        message = message.replace(secret.as_str(), "[redacted]");
    }
    if message.contains(PLAINTEXT_ONLY) {
        message.push_str(
            ". This server accepts only plaintext role passwords (as Laravel Cloud's Serverless \
             Postgres, on Neon, does): set `tenant_user_passwords = \
             TenantUserPasswords::Plaintext`, which needs the admin connection to use \
             `sslmode=verify-full` or to be on loopback",
        );
    }
    message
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

/// The admin account's statements, on a [session of the package's own](crate::session), outside
/// every pool of the application, so the package's listeners and the application's never see
/// them (a verifier is a credential, if not a password). Statements without a password may be
/// sent as text; those with one go one at a time as unnamed statements (see [`run_secret_in`]),
/// as queries with parameters do, never cached.
#[cfg(feature = "postgres")]
struct Admin(Connection);

#[cfg(feature = "postgres")]
impl Admin {
    /// On the template connection, for statements about roles and databases.
    #[allow(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "the session connects on first use; kept async like the stand-in without the driver, which every caller awaits"
    )]
    async fn open() -> laravel::Result<Self> {
        // On a registered server, its admin account; otherwise the template's role.
        let connection = if let Some(admin) = crate::servers::admin_connection()? {
            admin
        } else {
            let template = with_config(|config| config.template_connection.clone())?;
            laravel::db::connection(&template)?.outside_transaction()
        };
        // A session of its own, not one from the application's pools: a role statement holds a
        // password or a verifier, and a query listener would be given its text whole.
        let mut config = connection.configuration().clone();
        // A schema is granted on in the database it's in.
        if let Some(schema) = with_config(crate::placement::schema_name)? {
            config = crate::connections::postgres_login_config(&schema, None)?;
        }
        // Every password statement goes through here: in plaintext mode, refused unless this
        // connection (the template's, or a registered server's admin) can't be read on the way.
        // The session below connects with exactly what was judged.
        if password_mode()? == TenantUserPasswords::Plaintext {
            judge_connection(connection.name(), &config)?;
        }
        Self::connect(config)
    }

    /// A session of the package's own with `config`.
    fn connect(config: laravel::config::database::ConnectionConfig) -> laravel::Result<Self> {
        Ok(Self(crate::session::dedicated(config)?))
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
                 WHERE s.setrole = (SELECT oid FROM pg_catalog.pg_roles WHERE rolname = $1::text)",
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
    #[allow(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "the session connects on first use; kept async like the stand-in without the driver, which every caller awaits"
    )]
    async fn in_database(database: &str) -> laravel::Result<Self> {
        Self::connect(crate::connections::postgres_login_config(database, None)?)
    }

    /// Run `sql`, one statement or several, as text. Several run in one implicit transaction:
    /// all or none.
    async fn run(&mut self, sql: String) -> laravel::Result<()> {
        self.0
            .query(laravel::db::AssertSqlSafe(sql))
            .unprepared()
            .await?;
        Ok(())
    }

    /// Set a role's password with `sql`, one statement, as [`run_secret_in`] sends it: never as
    /// text, which `tokio-postgres` would log. When it fails, the error returned is the server's
    /// message with each of `secrets` (the passwords and what was sent for them) removed:
    /// Laravel's error, which quotes the statement, is dropped.
    ///
    /// Only while the role is `ours` to change, looked at right before. In a transaction, which
    /// the framework never sends again: after a lost connection it's looked at once more first,
    /// since the tenant's lock was probably lost too, and another process may have given the role
    /// a password and stored it.
    async fn set_password(
        &mut self,
        ours: &mut Ours<'_>,
        sql: &str,
        secrets: &[String],
    ) -> Result<(), Unset> {
        let mut lost = false;
        loop {
            ours.still().await.map_err(Unset::NotOurs)?;
            let sent = async {
                let mut transaction = self.0.begin().await?;
                transaction
                    .query(laravel::db::AssertSqlSafe(sql.to_owned()))
                    .statement()
                    .await?;
                transaction.commit().await
            }
            .await;
            match sent {
                Err(error) if laravel::db::is_lost_connection(&error) && !lost => {
                    lost = true;
                    self.0.disconnect();
                }
                sent => {
                    return sent.map_err(|error| Unset::Failed(redacted_error(&error, secrets)));
                }
            }
        }
    }

    /// The tenant's schema the session is in, if it's in one.
    fn schema(&self) -> Option<String> {
        crate::schemas::of(self.0.configuration())
    }

    /// `sql` for where the session is: see [`within`].
    fn here(&self, sql: &str) -> laravel::db::AssertSqlSafe<String> {
        laravel::db::AssertSqlSafe(match crate::schemas::of(self.0.configuration()) {
            Some(schema) => within(sql, &schema),
            None => sql.to_owned(),
        })
    }

    /// The text column of each row `sql` returns, with `bind` as `$1`.
    async fn texts(&mut self, sql: &'static str, bind: &str) -> laravel::Result<Vec<String>> {
        let rows = self
            .0
            .query(self.here(sql))
            .bind(bind.to_owned())
            .select()
            .await?;
        rows.iter().map(|row| row.try_get::<String>(0)).collect()
    }

    /// The text column of each row `sql` returns; it takes no parameter.
    async fn texts_unbound(&mut self, sql: &'static str) -> laravel::Result<Vec<String>> {
        let rows = self.0.query(self.here(sql)).select().await?;
        rows.iter().map(|row| row.try_get::<String>(0)).collect()
    }

    /// The two text columns of each row `sql` returns, the second possibly null; it takes no
    /// parameter.
    async fn pairs(&mut self, sql: &'static str) -> laravel::Result<Vec<Setting>> {
        let rows = self.0.query(self.here(sql)).select().await?;
        rows.iter()
            .map(|row| Ok((row.try_get::<String>(0)?, row.try_get::<Option<String>>(1)?)))
            .collect()
    }

    /// The tables, views and foreign tables (or with `sequences`, the sequences) the admin
    /// account `user` owns in the schemas the sweep grants in, qualified and quoted, without
    /// the package's own or an extension's.
    async fn object_names(&mut self, sequences: bool, user: &str) -> laravel::Result<Vec<String>> {
        const TABLES: &str = concat!(
            "SELECT c.oid::regclass::text FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f') \
             AND c.relowner = (SELECT oid FROM pg_catalog.pg_roles WHERE rolname = $1::text) AND ",
            granted_schema!(),
            " AND c.oid NOT IN (",
            package_objects!(),
            ") AND ",
            not_extension_member!("pg_catalog.pg_class", "c.oid"),
            " ORDER BY 1"
        );
        const SEQUENCES: &str = concat!(
            "SELECT c.oid::regclass::text FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE c.relkind = 'S' \
             AND c.relowner = (SELECT oid FROM pg_catalog.pg_roles WHERE rolname = $1::text) AND ",
            granted_schema!(),
            " AND c.oid NOT IN (",
            package_objects!(),
            ") AND ",
            not_extension_member!("pg_catalog.pg_class", "c.oid"),
            " ORDER BY 1"
        );
        self.texts(if sequences { SEQUENCES } else { TABLES }, user)
            .await
    }

    /// The routines the admin account `user` owns in the schemas the sweep grants in, with
    /// their argument types, an extension's included: `EXECUTE` is taken from `PUBLIC` on each,
    /// and granted to the tenant on each that's safe.
    async fn routine_names(&mut self, user: &str) -> laravel::Result<Vec<String>> {
        self.texts(
            concat!(
                "SELECT p.oid::regprocedure::text FROM pg_catalog.pg_proc p \
                 JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
                 WHERE p.proowner = (SELECT oid FROM pg_catalog.pg_roles WHERE rolname = $1::text) AND ",
                granted_schema!(),
                " ORDER BY 1"
            ),
            user,
        )
        .await
    }

    /// The routines the admin account `user` owns in any schema whose access list is unset
    /// (so `PUBLIC` may execute them) or names `PUBLIC` for `EXECUTE`, with their argument types.
    /// Left out: an extension's (its objects are its own business), and PostgreSQL's own. When
    /// the admin account is the bootstrap superuser it owns every built-in routine, and taking
    /// `EXECUTE` on those from `PUBLIC` would break every other role in the database: they are
    /// the ones `initdb` made (an OID below `FirstNormalObjectId`, 16384) and those in
    /// `pg_catalog`, the other `pg_` schemas and `information_schema`.
    async fn public_routine_names(&mut self, user: &str) -> laravel::Result<Vec<String>> {
        self.texts(
            concat!(
                "SELECT p.oid::regprocedure::text FROM pg_catalog.pg_proc p \
                 JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
                 WHERE p.proowner = (SELECT oid FROM pg_catalog.pg_roles WHERE rolname = $1::text) \
                 AND p.oid >= 16384 \
                 AND n.nspname NOT LIKE 'pg\\_%' AND n.nspname <> 'information_schema' \
                 AND (p.proacl IS NULL OR EXISTS (SELECT 1 FROM aclexplode(p.proacl) a \
                 WHERE a.grantee = 0 AND a.privilege_type = 'EXECUTE')) AND ",
                not_extension_member!("pg_catalog.pg_proc", "p.oid"),
                " ORDER BY 1"
            ),
            user,
        )
        .await
    }

    /// Fail unless the admin account owns `database`: it grants and revokes on it.
    async fn require_owner(&mut self, database: &str) -> laravel::Result<()> {
        let schema = crate::schemas::home(database)?.is_some();
        let found = self
            .texts(
                if schema {
                    "SELECT pg_catalog.pg_get_userbyid(nspowner)::text || '|' || current_user::text \
                     FROM pg_catalog.pg_namespace WHERE nspname = $1::text"
                } else {
                    "SELECT pg_catalog.pg_get_userbyid(datdba)::text || '|' || current_user::text \
                     FROM pg_catalog.pg_database WHERE datname = $1::text"
                },
                database,
            )
            .await?;
        let Some(found) = found.first() else {
            return Err(refusal(format!("the database {database} doesn't exist")));
        };
        let (owner, admin) = found.split_once('|').unwrap_or_default();
        if schema && owner != admin {
            return Err(refusal(format!(
                "the schema {database} is owned by `{owner}`, not the template connection's role \
                 `{admin}`, which must own it to grant on it: have the central and template \
                 connections log in as one role, or as `{owner}` or a superuser, `ALTER SCHEMA \
                 \"{database}\" OWNER TO \"{admin}\"`"
            )));
        }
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
        self.0
            .query(
                "SELECT count(*) FILTER (WHERE pg_catalog.pg_terminate_backend(pid)) \
                 FROM pg_catalog.pg_stat_activity WHERE usename = $1::text \
                 AND pid <> pg_catalog.pg_backend_pid()",
            )
            .bind(role.to_owned())
            .select()
            .await?;
        Ok(())
    }

    /// Give `role` a random password nothing stores, and end its sessions, while it's `ours`.
    async fn scramble(&mut self, role: &str, ours: &mut Ours<'_>) -> Result<(), Unset> {
        let password = new_password();
        let literal = password_mode().and_then(|mode| password_literal(&password, mode));
        let literal = literal.map_err(Unset::Failed)?;
        let sql = format!("ALTER ROLE \"{role}\" PASSWORD '{literal}'");
        self.set_password(ours, &sql, &[password, literal]).await?;
        self.terminate(&[role]).await.map_err(Unset::Failed)
    }

    /// Which of `roles` exist.
    async fn existing(&mut self, roles: &[&str]) -> laravel::Result<Vec<String>> {
        let mut found = Vec::new();
        for role in roles {
            let exists = self
                .0
                .query("SELECT rolname::text FROM pg_catalog.pg_roles WHERE rolname = $1::text")
                .bind((*role).to_owned())
                .scalar::<String>()
                .await?;
            found.extend(exists);
        }
        Ok(found)
    }

    async fn close(self) {
        self.0.close().await;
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
    fn schema(&self) -> Option<String> {
        None
    }
    fn open() -> Ready<laravel::Result<Self>> {
        ready(Err(refusal(
            "the package was built without the `postgres` feature",
        )))
    }
    fn in_database(_database: &str) -> Ready<laravel::Result<Self>> {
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
    fn set_password(
        &mut self,
        _ours: &mut Ours<'_>,
        _sql: &str,
        _secrets: &[String],
    ) -> Ready<Result<(), Unset>> {
        ready(Ok(()))
    }
    fn texts(&mut self, _sql: &'static str, _bind: &str) -> Ready<laravel::Result<Vec<String>>> {
        ready(Ok(Vec::new()))
    }
    fn texts_unbound(&mut self, _sql: &'static str) -> Ready<laravel::Result<Vec<String>>> {
        ready(Ok(Vec::new()))
    }
    fn pairs(&mut self, _sql: &'static str) -> Ready<laravel::Result<Vec<Setting>>> {
        ready(Ok(Vec::new()))
    }
    fn object_names(
        &mut self,
        _sequences: bool,
        _user: &str,
    ) -> Ready<laravel::Result<Vec<String>>> {
        ready(Ok(Vec::new()))
    }
    fn public_routine_names(&mut self, _user: &str) -> Ready<laravel::Result<Vec<String>>> {
        ready(Ok(Vec::new()))
    }
    fn routine_names(&mut self, _user: &str) -> Ready<laravel::Result<Vec<String>>> {
        ready(Ok(Vec::new()))
    }
    fn require_owner(&mut self, _database: &str) -> Ready<laravel::Result<()>> {
        ready(Ok(()))
    }
    fn end_sessions(&mut self, _role: &str) -> Ready<laravel::Result<()>> {
        ready(Ok(()))
    }
    fn scramble(&mut self, _role: &str, _ours: &mut Ours<'_>) -> Ready<Result<(), Unset>> {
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
#[allow(clippy::unnecessary_wraps, reason = "the PostgreSQL build's signature")]
fn password_literal(_password: &str, _mode: TenantUserPasswords) -> laravel::Result<String> {
    Ok(String::new())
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

/// Why a login failed.
pub(crate) struct LoginFailure {
    /// The server answered that the password is wrong (`28P01`, `invalid_password`): the only
    /// answer that means the stored password no longer works.
    rejected: bool,
    /// The server answered. Otherwise nothing is known of the role.
    #[cfg_attr(not(feature = "postgres"), allow(dead_code))]
    answered: bool,
    /// The server's reason, which names the role but never the password, or why the server
    /// couldn't be asked.
    reason: String,
}

impl std::fmt::Display for LoginFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}

/// Log in to `database` as `role` with `password` on a new connection of its own, outside every
/// pool, and close it. A login the server didn't answer is tried once more: the framework doesn't
/// repeat one, and a failure undoes the change being checked.
#[cfg(feature = "postgres")]
async fn logs_in(database: &str, role: &str, password: &str) -> Result<(), LoginFailure> {
    match try_login(database, role, password).await {
        Err(failure) if !failure.answered => try_login(database, role, password).await,
        tried => tried,
    }
}

/// One try of [`logs_in`].
#[cfg(feature = "postgres")]
async fn try_login(database: &str, role: &str, password: &str) -> Result<(), LoginFailure> {
    let credentials = Credentials {
        username: role.to_owned(),
        password: password.to_owned(),
    };
    let failed = |error: &laravel::Error| LoginFailure {
        rejected: false,
        answered: true,
        reason: error.to_string(),
    };
    let config = crate::connections::postgres_login_config(database, Some(&credentials))
        .map_err(|error| failed(&error))?;
    let connection = crate::session::dedicated(config).map_err(|error| failed(&error))?;
    // The pool connects on first use.
    let logged_in = connection.query("SELECT 1").select_one().await;
    connection.close().await;
    match logged_in {
        Ok(_) => Ok(()),
        Err(error) => Err(match crate::session::server_error(&error) {
            Some(server) => LoginFailure {
                rejected: server.code.as_deref() == Some("28P01"),
                answered: true,
                reason: server.message.clone(),
            },
            None => LoginFailure {
                rejected: false,
                answered: false,
                reason: format!(
                    "the server couldn't be reached ({})",
                    crate::session::message(&error)
                ),
            },
        }),
    }
}

#[cfg(not(feature = "postgres"))]
#[allow(clippy::unused_async)]
async fn logs_in(_database: &str, _role: &str, _password: &str) -> Result<(), LoginFailure> {
    Err(LoginFailure {
        rejected: false,
        answered: true,
        reason: "the package was built without the `postgres` feature".to_owned(),
    })
}

/// The tenant's lock, `roles:{key}` in the central lock table, which no tenant role can take.
/// Waits at most [`migration_lock_timeout`](crate::TenancyConfig::migration_lock_timeout).
async fn lock(key: &TenantKey) -> laravel::Result<CentralLock> {
    lock_named(
        crate::tenant_lock::roles(key),
        &format!("tenant `{key}`'s roles"),
    )
    .await
}

async fn lock_named(name: String, what: &str) -> laravel::Result<CentralLock> {
    crate::tenant_lock::acquire(name).await.map_err(|error| {
        error.into_error(|blocking, waited| {
            refusal(format!(
                "another process is changing {what}: their lock, held by {blocking}, wasn't free \
                 within {waited:?}; nothing was changed"
            ))
        })
    })
}

/// At the end of every change, under the lock: the stored credential logs in.
async fn prove(key: &TenantKey, database: &str) -> laravel::Result<()> {
    let stored = require(key).await?;
    logs_in(database, &stored.username, &stored.password)
        .await
        .map_err(|failure| {
            refusal(format!(
                "tenant `{key}`'s stored credential doesn't log in as `{}` after the change \
                 ({failure})",
                stored.username
            ))
        })
}

/// The group role's attributes.
const GROUP_ATTRIBUTES: &str =
    "NOLOGIN NOINHERIT NOCREATEDB NOCREATEROLE NOSUPERUSER NOREPLICATION NOBYPASSRLS";
/// A login role's attributes.
const LOGIN_ATTRIBUTES: &str =
    "LOGIN INHERIT NOCREATEDB NOCREATEROLE NOSUPERUSER NOREPLICATION NOBYPASSRLS";

/// Create `key`'s roles for `database`, grant them that database, log in as the first, grant
/// on what the database holds, and store the credentials. Does nothing when `key` already has a
/// row, even one whose password can't be decrypted. Under the tenant's lock, which it reads the
/// row inside.
pub(crate) async fn create(key: &TenantKey, database: &str) -> laravel::Result<bool> {
    let config = with_config(Clone::clone)?;
    check_settings(&config)?;
    crate::database::check_database_name(database, Driver::Postgres)?;
    let lock = lock(key).await?;
    let made = create_locked(key, database, &config).await;
    lock.release().await;
    made
}

/// [`create`] for a caller that already holds `key`'s lock (`roles:{key}`): a pending
/// database's claim, which creates the tenant's roles inside its own hold of the lock.
pub(crate) async fn create_holding(key: &TenantKey, database: &str) -> laravel::Result<bool> {
    let config = with_config(Clone::clone)?;
    check_settings(&config)?;
    crate::database::check_database_name(database, Driver::Postgres)?;
    create_locked(key, database, &config).await
}

/// The tenant's lock, `roles:{key}`, for a pending database's claim: held across choosing the
/// database, renaming it and creating the tenant's roles.
pub(crate) async fn claim_lock(key: &TenantKey) -> laravel::Result<CentralLock> {
    lock(key).await
}

/// A database just made, with no tenant role granted it yet: nothing for `PUBLIC` on it,
/// `CONNECT` and `TEMPORARY` included. A pending database (see [`pending`](crate::pending)),
/// whose roles are made at claim, or one `tenants:restore` is about to load, granted to the
/// tenant's roles once it's loaded and checked.
pub(crate) async fn close_database(database: &str) -> laravel::Result<()> {
    crate::database::check_database_name(database, Driver::Postgres)?;
    let mut admin = Admin::open().await?;
    let closed = async {
        admin.require_owner(database).await?;
        admin
            .run(format!("REVOKE ALL ON DATABASE \"{database}\" FROM PUBLIC"))
            .await
    }
    .await;
    admin.close().await;
    closed
}

/// After a pending database's migrations: what a grant run does before granting anything, with
/// no tenant role yet. `PUBLIC` loses `CREATE` on `public` and `EXECUTE` on the admin account's
/// routines, now and by default; then it fails, naming them, on an unpinned `SECURITY DEFINER`
/// routine or an object another role owns, as a grant run would. The claim's grant run checks
/// all of it again.
pub(crate) async fn check_pending(database: &str) -> laravel::Result<()> {
    let mut admin = Admin::in_database(database).await?;
    let checked = async {
        admin.require_owner(database).await?;
        let user = current_user(&mut admin).await?;
        let mut sql = "REVOKE CREATE ON SCHEMA public FROM PUBLIC; \
                       ALTER DEFAULT PRIVILEGES REVOKE EXECUTE ON ROUTINES FROM PUBLIC"
            .to_owned();
        let mut routines = admin.public_routine_names(&user).await?;
        routines.extend(admin.routine_names(&user).await?);
        routines.sort();
        routines.dedup();
        for chunk in routines.chunks(500) {
            let _ = write!(
                sql,
                "; REVOKE EXECUTE ON ROUTINE {} FROM PUBLIC",
                chunk.join(", ")
            );
        }
        admin.run(sql).await?;
        let unpinned = unpinned_definers(&mut admin).await?;
        if !unpinned.is_empty() {
            return Err(refusal(format!(
                "the pending database {database} has SECURITY DEFINER routines owned by the \
                 admin account `{user}` whose search_path doesn't end with pg_temp as a schema \
                 of its own: {}. Pin each in the tenant migration that makes it (`ALTER ROUTINE \
                 … SET search_path = public, pg_temp`); no pending database is made until then",
                unpinned.join(", ")
            )));
        }
        let pending = TenantKey::parse("pending").map_err(|_| refusal("a key"))?;
        refuse_foreign_objects(&mut admin, &pending, &user).await
    }
    .await;
    admin.close().await;
    checked
}

async fn create_locked(
    key: &TenantKey,
    database: &str,
    config: &TenancyConfig,
) -> laravel::Result<bool> {
    if row(key).await?.is_some() {
        return Ok(false);
    }
    close_central_for_provisioning().await?;
    let group = format!(
        "{}{}",
        config.account_prefix(),
        laravel::str::random(ROLE_SUFFIX).to_ascii_lowercase()
    );
    let (first, second) = (format!("{group}_1"), format!("{group}_2"));
    let password = new_password();
    let idle_password = new_password();
    let sent_as = password_mode()?;
    let literal = password_literal(&password, sent_as)?;
    let idle_literal = password_literal(&idle_password, sent_as)?;
    let grants = database_grants(database, &group)?;
    let mut admin = Admin::open().await?;
    if let Err(error) = admin.require_owner(database).await {
        admin.close().await;
        return Err(error);
    }
    // Letters, digits and `_` only in the names, a validated database name, and passwords of
    // letters and digits or verifiers in base64: no quote can be closed. One transaction:
    // every role and grant, or none.
    let made = with_secrets(
        &mut admin,
        format!(
            "CREATE ROLE \"{first}\" {LOGIN_ATTRIBUTES} PASSWORD '{literal}'; \
             CREATE ROLE \"{second}\" {LOGIN_ATTRIBUTES} PASSWORD '{idle_literal}'"
        ),
        format!(
            "CREATE ROLE \"{group}\" {GROUP_ATTRIBUTES}; \
             GRANT \"{group}\" TO \"{first}\", \"{second}\" WITH INHERIT TRUE, SET FALSE; \
             {grants}",
        ),
        &[password.clone(), literal, idle_password, idle_literal],
    )
    .await;
    if let Err(error) = made {
        // The reply to the `COMMIT` may be all that was lost, and then the roles are there. The
        // group's name is random, so any that exist are these.
        let undone = abandon(&mut admin, Some(database), &group).await;
        admin.close().await;
        return Err(refusal(format!(
            "tenant `{key}`'s roles couldn't be created ({error}); {}",
            match undone {
                Ok(()) => "no role was made or left".to_owned(),
                Err(undo) => format!(
                    "whether any was made couldn't be checked, or it couldn't be dropped \
                     ({undo}): drop `{first}`, `{second}` and `{group}` if they exist"
                ),
            }
        )));
    }
    let checked = match logs_in(database, &first, &password).await {
        Ok(()) => grant_in(key, database, &group).await,
        Err(failure) => Err(refusal(format!(
            "tenant `{key}`'s new role `{first}` doesn't log in ({failure})"
        ))),
    };
    let stored = match checked {
        // Stored but not working: the row goes with the roles, below.
        Ok(()) => match store_new(key, &first, &password).await {
            Ok(()) => prove(key, database).await,
            Err(error) => Err(error),
        },
        Err(error) => Err(error),
    };
    if let Err(error) = stored {
        let _ = forget(key, &group).await;
        let undone = abandon(&mut admin, Some(database), &group).await;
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
            "INSERT INTO tenant_database_users (tenant_key, username, password, server, \
             created_at) VALUES ($1, $2, $3, $4, CURRENT_TIMESTAMP)",
        )
        .bind(key.as_str())
        .bind(login.to_owned())
        .bind(encrypted)
        .bind(crate::servers::current_name())
        .statement()
        .await?;
    Ok(())
}

/// Wait for the turn to change who may use the central database or a schema in it that tenants
/// share, and hold it to the end of the transaction.
const SHARED_TURN: &str = "SELECT pg_catalog.pg_advisory_xact_lock(7310592664418263094)";

/// The database-level grants: nothing for `PUBLIC`, `CONNECT` for `group`, and not
/// `TEMPORARY`, whatever an earlier build or a hand-made grant gave. The sweep revokes it from
/// the login roles too.
///
/// For a schema: `CONNECT` on the central database it's in, which is closed to `PUBLIC`, and the use
/// of the schema and of the extensions'.
fn database_grants(database: &str, group: &str) -> laravel::Result<String> {
    if let Some(central) = crate::schemas::home(database)? {
        let extensions = with_config(|config| config.postgres_extension_schemas.clone())?;
        let schemas: Vec<&str> = std::iter::once(database)
            .chain(extensions.iter().map(String::as_str))
            .collect();
        // Every tenant's grants change the same two rows, the database's and the extension
        // schemas', and PostgreSQL fails one of two that do so at once ("tuple concurrently
        // updated"). So they take turns, until their transactions end.
        return Ok(format!(
            "{SHARED_TURN}; GRANT CONNECT ON DATABASE \"{}\" TO \"{group}\"; \
             GRANT USAGE ON SCHEMA {} TO \"{group}\"",
            central.replace('"', "\"\""),
            quoted(&schemas)
        ));
    }
    Ok(format!(
        "REVOKE ALL ON DATABASE \"{database}\" FROM PUBLIC; \
         GRANT CONNECT ON DATABASE \"{database}\" TO \"{group}\"; \
         REVOKE TEMPORARY ON DATABASE \"{database}\" FROM \"{group}\""
    ))
}

/// What every grant run does at the database level and to `public`, for `--dry-run`.
pub(crate) fn planned_database_grants(database: &str) -> String {
    format!(
        "revoke CONNECT and TEMPORARY on {database} from PUBLIC, and CREATE on its `public` \
         schema; grant CONNECT on it to the group role, and TEMPORARY to none of the tenant's \
         roles; in it, grant USAGE on its schemas, SELECT, INSERT, UPDATE and DELETE on its \
         tables, USAGE and SELECT on its sequences, with default privileges for what later \
         migrations make; revoke EXECUTE on its routines from PUBLIC, now and by default, and \
         grant EXECUTE on each routine that isn't SECURITY DEFINER or whose search_path ends \
         with pg_temp (all of them the admin account's); SELECT only on the provisioning \
         marker, and nothing on `tenant_migrations`, its sequence or the migration lock table"
    )
}

/// The `SECURITY DEFINER` routines the admin account owns in the tenant database, outside the
/// system schemas, each with its `search_path` setting (`None` when it sets none).
const DEFINERS: &str = "SELECT p.oid::regprocedure::text, \
     (SELECT substr(s.setting, 13) FROM unnest(p.proconfig) AS s(setting) \
      WHERE s.setting LIKE 'search\\_path=%' LIMIT 1) \
     FROM pg_catalog.pg_proc p \
     JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
     WHERE p.prosecdef \
     AND p.proowner = (SELECT oid FROM pg_catalog.pg_roles WHERE rolname = current_user) \
     AND n.nspname NOT LIKE 'pg\\_%' AND n.nspname <> 'information_schema' \
     ORDER BY 1";

/// Whether a `search_path` setting, as `pg_proc.proconfig` stores it, makes `pg_temp` the last
/// schema searched: split the way the server splits it (`SplitIdentifierString`), its last
/// element is `pg_temp`, and no other element names a temporary schema. A quoted string holding
/// a list (`'public, pg_temp'`) is one element, a schema named `public, pg_temp`, so it fails;
/// so does anything the server wouldn't parse.
fn pins_pg_temp_last(setting: &str) -> bool {
    let Some(schemas) = split_identifiers(setting) else {
        return false;
    };
    let Some((last, before)) = schemas.split_last() else {
        return false;
    };
    last == "pg_temp" && !before.iter().any(|schema| schema.starts_with("pg_temp"))
}

/// Whether a `search_path` setting names only the tenant's `schema`, those of `extensions`, and
/// PostgreSQL's own `pg_catalog` and `pg_temp`.
fn stays_in(setting: &str, schema: &str, extensions: &[String]) -> bool {
    split_identifiers(setting).is_some_and(|names| {
        names.iter().all(|name| {
            name == schema || name == "pg_temp" || name == "pg_catalog" || extensions.contains(name)
        })
    })
}

/// A comma-separated list of identifiers, as PostgreSQL's `SplitIdentifierString` reads it: an
/// element is double-quoted (`""` for a quote inside) or bare (lowercased, ending at a space or
/// comma), with spaces around it. `None` where the server would reject the list.
fn split_identifiers(list: &str) -> Option<Vec<String>> {
    let mut names = Vec::new();
    let mut chars = list.chars().peekable();
    let skip_spaces = |chars: &mut std::iter::Peekable<std::str::Chars<'_>>| {
        while chars.next_if(char::is_ascii_whitespace).is_some() {}
    };
    skip_spaces(&mut chars);
    if chars.peek().is_none() {
        return Some(names);
    }
    loop {
        let mut name = String::new();
        if chars.next_if_eq(&'"').is_some() {
            loop {
                match chars.next()? {
                    '"' if chars.next_if_eq(&'"').is_some() => name.push('"'),
                    '"' => break,
                    c => name.push(c),
                }
            }
        } else {
            while let Some(c) = chars.next_if(|c| *c != ',' && !c.is_ascii_whitespace()) {
                name.push(c.to_ascii_lowercase());
            }
        }
        if name.is_empty() {
            return None;
        }
        names.push(name);
        skip_spaces(&mut chars);
        match chars.next() {
            None => return Some(names),
            Some(',') => skip_spaces(&mut chars),
            Some(_) => return None,
        }
    }
}

/// The admin account's `SECURITY DEFINER` routines in the tenant database that don't pin
/// `pg_temp` last ([`pins_pg_temp_last`]). A tenant role that could make temporary objects, or
/// create in a schema the routine searches, could shadow what the routine uses and run
/// statements as the admin account.
///
/// In a tenant's schema the path may hold only that schema and the extensions', besides: `public` is
/// where the application's central tables are, which the admin account owns, so a routine that
/// finds them would hand them to the tenant.
async fn unpinned_definers(admin: &mut Admin) -> laravel::Result<Vec<String>> {
    let schema = admin.schema();
    let extensions = with_config(|config| config.postgres_extension_schemas.clone())?;
    let stays = |setting: &str| {
        schema
            .as_deref()
            .is_none_or(|schema| stays_in(setting, schema, &extensions))
    };
    Ok(admin
        .pairs(DEFINERS)
        .await?
        .into_iter()
        .filter(|(_, setting)| {
            !setting
                .as_deref()
                .is_some_and(|setting| pins_pg_temp_last(setting) && stays(setting))
        })
        .map(|(routine, _)| routine)
        .collect())
}

/// What every sweep does first, and what a failed migration run does: no tenant role holds
/// `TEMPORARY` on `database`, no routine is executable by `PUBLIC`, now or by default, the
/// group gets no routine by default, and no unpinned `SECURITY DEFINER` routine is executable
/// by the group. Committed on its own, before anything is checked, so a run that fails or
/// refuses the tenant leaves all of it done. Returns the unpinned routines.
async fn deny_routines(
    admin: &mut Admin,
    database: &str,
    group: &str,
    user: &str,
) -> laravel::Result<Vec<String>> {
    let unpinned = unpinned_definers(admin).await?;
    let (first, second) = (format!("{group}_1"), format!("{group}_2"));
    let roles = admin.existing(&[group, &first, &second]).await?;
    let schema = crate::schemas::home(database)?.is_some();
    let mut sql = if schema {
        // Default privileges can only add to what a schema's new routines start with, and taking it
        // away in the whole database would change the application's own. Until this has run after
        // the migrations, the tenant may execute what they made; no other tenant may use the schema.
        "SELECT 1".to_owned()
    } else {
        format!(
            "ALTER DEFAULT PRIVILEGES REVOKE EXECUTE ON ROUTINES FROM PUBLIC; \
             ALTER DEFAULT PRIVILEGES REVOKE EXECUTE ON ROUTINES FROM \"{group}\""
        )
    };
    if !roles.is_empty() && !schema {
        let roles: Vec<&str> = roles.iter().map(String::as_str).collect();
        let _ = write!(
            sql,
            "; REVOKE TEMPORARY ON DATABASE \"{database}\" FROM {}",
            quoted(&roles)
        );
    }
    // The admin account's routines anywhere whose access list is unset (the implicit grant to
    // `PUBLIC`) or grants `PUBLIC` EXECUTE: one a superuser handed it with `ALTER FUNCTION …
    // OWNER TO`, in a schema the sweep doesn't grant in, is covered too.
    for chunk in admin.public_routine_names(user).await?.chunks(500) {
        let _ = write!(
            sql,
            "; REVOKE EXECUTE ON ROUTINE {} FROM PUBLIC",
            chunk.join(", ")
        );
    }
    for chunk in admin.routine_names(user).await?.chunks(500) {
        let _ = write!(
            sql,
            "; REVOKE EXECUTE ON ROUTINE {} FROM PUBLIC",
            chunk.join(", ")
        );
    }
    for chunk in unpinned.chunks(500) {
        let _ = write!(
            sql,
            "; REVOKE EXECUTE ON ROUTINE {} FROM PUBLIC, \"{group}\"",
            chunk.join(", ")
        );
    }
    admin.run(sql).await?;
    Ok(unpinned)
}

/// After a migration run that failed: [`deny_routines`] for `key`, so what the migrations that
/// did commit made isn't executable by the tenant unless the sweep would grant it. Does
/// nothing when `key` has no roles.
pub(crate) async fn deny_after_failure(key: &TenantKey, database: &str) -> laravel::Result<()> {
    let Some((login, _)) = row(key).await? else {
        return Ok(());
    };
    let (group, _) = group_and_sibling(&login)?;
    let mut admin = Admin::in_database(database).await?;
    let denied = async {
        let user = current_user(&mut admin).await?;
        deny_routines(&mut admin, database, &group, &user).await
    }
    .await;
    admin.close().await;
    denied.map(|_| ())
}

/// What `group` is granted in `database` before its objects are: what later migrations make, and the
/// database itself.
fn standing_grants(database: &str, group: &str) -> laravel::Result<String> {
    let (everywhere, defaults) = if crate::schemas::home(database)?.is_some() {
        // Only in the tenant's schema: the rest of the database is the application's.
        (
            String::new(),
            format!("ALTER DEFAULT PRIVILEGES IN SCHEMA \"{database}\""),
        )
    } else {
        let defaults = "ALTER DEFAULT PRIVILEGES".to_owned();
        (
            format!(
                "REVOKE CREATE ON SCHEMA public FROM PUBLIC; \
                 {defaults} GRANT USAGE ON SCHEMAS TO \"{group}\"; "
            ),
            defaults,
        )
    };
    Ok(format!(
        "{everywhere}{defaults} GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO \"{group}\"; \
         {defaults} GRANT USAGE, SELECT ON SEQUENCES TO \"{group}\"; {}",
        database_grants(database, group)?
    ))
}

/// Grant `group` what it may use inside `database`, as the admin account, idempotently: run
/// before a tenant's first migration and after every migration run. First takes `EXECUTE` away
/// ([`deny_routines`]); then fails, granting nothing, when the database holds an unpinned
/// `SECURITY DEFINER` routine of the admin account's or a table or sequence another role owns.
/// `EXECUTE` is granted on each routine that isn't `SECURITY DEFINER` or pins `pg_temp` last.
async fn grant_in(key: &TenantKey, database: &str, group: &str) -> laravel::Result<()> {
    let mut admin = Admin::in_database(database).await?;
    let granted = async {
        admin.require_owner(database).await?;
        let user = current_user(&mut admin).await?;
        let unpinned = deny_routines(&mut admin, database, group, &user).await?;
        refuse_unpinned_definers(key, group, &user, &unpinned, admin.schema().as_deref())?;
        refuse_foreign_objects(&mut admin, key, &user).await?;
        let schema = crate::schemas::home(database)?.is_some();
        if schema {
            refuse_open_public(&mut admin).await?;
        }
        // The schemas the admin account owns, and `public` (owned by `pg_database_owner`).
        let schemas = if schema {
            Vec::new()
        } else {
            admin
                .texts(
                    "SELECT quote_ident(nspname) FROM pg_catalog.pg_namespace \
                 WHERE (nspowner = (SELECT oid FROM pg_catalog.pg_roles WHERE rolname = $1::text) \
                 OR nspname = 'public') \
                 AND nspname NOT LIKE 'pg\\_%' AND nspname <> 'information_schema' \
                 ORDER BY nspname",
                    &user,
                )
                .await?
        };
        let mut sql = standing_grants(database, group)?;
        for schema in &schemas {
            let _ = write!(sql, "; GRANT USAGE ON SCHEMA {schema} TO \"{group}\"");
        }
        // Each object by name, the package's own left out: not `ON ALL … IN SCHEMA`, which
        // would cover the migrations table's sequence and the migration lock table.
        for (sequences, privileges, what) in [
            (false, "SELECT, INSERT, UPDATE, DELETE", "TABLE"),
            (true, "USAGE, SELECT", "SEQUENCE"),
        ] {
            let names = admin.object_names(sequences, &user).await?;
            for chunk in names.chunks(500) {
                let _ = write!(
                    sql,
                    "; GRANT {privileges} ON {what} {} TO \"{group}\"",
                    chunk.join(", ")
                );
            }
        }
        // Every routine but an unpinned definer, which `refuse_unpinned_definers` has already
        // refused: checked again here, so a grant never depends on that.
        let routines: Vec<String> = admin
            .routine_names(&user)
            .await?
            .into_iter()
            .filter(|routine| !unpinned.contains(routine))
            .collect();
        for chunk in routines.chunks(500) {
            let _ = write!(
                sql,
                "; GRANT EXECUTE ON ROUTINE {} TO \"{group}\"",
                chunk.join(", ")
            );
        }
        // The package's own: the marker read-only; the migrations table, its sequence and the
        // migration lock table not at all, whatever an earlier grant or a default privilege
        // gave.
        for package in admin
            .texts_unbound(concat!(
                "SELECT c.relkind::text || '|' || quote_ident(n.nspname) || '.' || \
                 quote_ident(c.relname) FROM pg_catalog.pg_class c \
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE c.oid IN (",
                package_objects!(),
                ") ORDER BY 1"
            ))
            .await?
        {
            let (kind, package) = package.split_once('|').unwrap_or_default();
            let kind = if kind == "S" { "SEQUENCE" } else { "TABLE" };
            let _ = write!(
                sql,
                "; REVOKE ALL ON {kind} {package} FROM PUBLIC, \"{group}\""
            );
            // The package's are all in one schema: `public`, or the tenant's own.
            if package.ends_with(".tenant_provisioning") {
                let _ = write!(sql, "; GRANT SELECT ON TABLE {package} TO \"{group}\"");
            }
            if package.ends_with(".tenant_migration_lock") {
                let closed = crate::migrations::lock::POSTGRES_TABLE_CLOSED;
                sql.push_str("; ");
                if schema {
                    sql.push_str(&crate::schemas::in_schema(closed, database));
                } else {
                    sql.push_str(closed);
                }
            }
        }
        admin.run(sql).await
    }
    .await;
    admin.close().await;
    granted
}

/// Fail when any role may create objects in the central database's `public` schema, as in databases
/// made before PostgreSQL 15: a tenant's role could then put its own among the central tables. It's
/// the application's schema, so the package doesn't change it.
async fn refuse_open_public(admin: &mut Admin) -> laravel::Result<()> {
    // `public` in pieces, since `here` would put the tenant's schema in its place.
    let open = admin
        .texts_unbound(
            "SELECT 1::text FROM pg_catalog.pg_namespace s, pg_catalog.aclexplode(s.nspacl) a \
             WHERE s.nspname = concat('pub', 'lic') AND a.grantee = 0 \
             AND a.privilege_type = 'CREATE'",
        )
        .await?;
    if open.is_empty() {
        return Ok(());
    }
    Err(refusal(
        "every role may create tables in the central database's `public` schema, so a tenant's \
         role could too. As its owner or a superuser: `REVOKE CREATE ON SCHEMA public FROM \
         PUBLIC`, and grant it to the roles that need it",
    ))
}

/// Fail when the tenant database holds unpinned `SECURITY DEFINER` routines of the admin
/// account's ([`deny_routines`] has already taken `EXECUTE` on them from `PUBLIC` and `group`).
fn refuse_unpinned_definers(
    key: &TenantKey,
    group: &str,
    user: &str,
    found: &[String],
    schema: Option<&str>,
) -> laravel::Result<()> {
    if found.is_empty() {
        return Ok(());
    }
    if let Some(schema) = schema {
        return Err(refusal(format!(
            "tenant `{key}`'s schema has SECURITY DEFINER routines owned by the admin account \
             `{user}` whose search_path holds something else than the tenant's own schema, those in \
             `postgres_extension_schemas` and, last, pg_temp: {}. They run as the owner of the \
             central tables in `public`, so they could hand them to the tenant. EXECUTE on them is \
             revoked from PUBLIC and the tenant's role `{group}`, and nothing was granted. Pin each \
             in a tenant migration (`ALTER ROUTINE … SET search_path = \"{schema}\", pg_temp`, with \
             `current_schema()` for the name), then run `tenants:migrate` again",
            found.join(", "),
        )));
    }
    let fixes = found
        .iter()
        .map(|routine| format!("`ALTER ROUTINE {routine} SET search_path = public, pg_temp`"))
        .collect::<Vec<_>>()
        .join(", ");
    Err(refusal(format!(
        "tenant `{key}`'s database has SECURITY DEFINER routines owned by the admin account \
         `{user}` whose search_path doesn't end with pg_temp as a schema of its own: {}. A \
         tenant's role could make them run its own statements as the admin account. EXECUTE on \
         them is revoked from PUBLIC and the tenant's role `{group}`, and nothing was granted. \
         Pin each in a tenant migration ({fixes}: the schemas it uses, unquoted or each quoted \
         on its own, then pg_temp last), then run `tenants:migrate` again (or \
         `tenants:db-users --tenant={key}` for a tenant that has no roles yet)",
        found.join(", "),
    )))
}

/// Fail, naming each with its owner, when a table, view or sequence in the granted schemas
/// belongs to a role other than the admin account (and to no extension): the admin can't grant
/// on it.
async fn refuse_foreign_objects(
    admin: &mut Admin,
    key: &TenantKey,
    user: &str,
) -> laravel::Result<()> {
    let found = admin
        .texts(
            concat!(
                "SELECT format('%s %s, owned by `%s`', \
             CASE c.relkind WHEN 'S' THEN 'sequence' WHEN 'v' THEN 'view' \
             WHEN 'm' THEN 'materialized view' WHEN 'f' THEN 'foreign table' ELSE 'table' END, \
             c.oid::regclass, pg_catalog.pg_get_userbyid(c.relowner)) \
             FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f', 'S') \
             AND c.relowner <> (SELECT oid FROM pg_catalog.pg_roles WHERE rolname = $1::text) \
             AND c.oid NOT IN (",
                package_objects!(),
                ") AND ",
                granted_schema!(),
                " AND ",
                not_extension_member!("pg_catalog.pg_class", "c.oid"),
                " ORDER BY 1 LIMIT 20"
            ),
            user,
        )
        .await?;
    if found.is_empty() {
        return Ok(());
    }
    Err(refusal(format!(
        "tenant `{key}`'s database holds objects the admin account `{user}` doesn't own, so it \
         can't grant them to the tenant's role: {}. As each one's owner or a superuser, give \
         them to the admin account (`ALTER TABLE … OWNER TO \"{user}\"`, or `ALTER SEQUENCE`, \
         `ALTER VIEW`), or drop them, then run `tenants:db-users --tenant={key}` again; nothing \
         was granted",
        found.join("; ")
    )))
}

/// What [`grant_in`] would refuse for `key`, without changing anything: for `--dry-run`.
pub(crate) async fn grant_problem(key: &TenantKey, database: &str) -> Option<String> {
    let mut admin = Admin::in_database(database).await.ok()?;
    let found = async {
        let user = current_user(&mut admin).await?;
        let definers = unpinned_definers(&mut admin).await?;
        if !definers.is_empty() {
            return Ok::<_, laravel::Error>(Some(format!(
                "its database has SECURITY DEFINER routines owned by `{user}` whose search_path \
                 doesn't end with pg_temp as a schema of its own: {}",
                definers.join(", ")
            )));
        }
        Ok(refuse_foreign_objects(&mut admin, key, &user)
            .await
            .err()
            .map(|error| error.to_string()))
    }
    .await;
    admin.close().await;
    match found {
        Ok(found) => found,
        Err(error) => Some(format!("its database couldn't be checked: {error}")),
    }
}

#[cfg(feature = "postgres")]
async fn current_user(admin: &mut Admin) -> laravel::Result<String> {
    Ok(admin
        .0
        .query("SELECT current_user::text")
        .scalar::<String>()
        .await?
        .unwrap_or_default())
}

#[cfg(not(feature = "postgres"))]
#[allow(clippy::unused_async)]
async fn current_user(_admin: &mut Admin) -> laravel::Result<String> {
    Ok(String::new())
}

/// [`grant_in`] for `key`, whose roles exist: after a migration run, and for `tenants:db-users`.
/// Does nothing when `key` has no roles.
pub(crate) async fn grant(key: &TenantKey, database: &str) -> laravel::Result<()> {
    let Some((login, _)) = row(key).await? else {
        return Ok(());
    };
    let (group, _) = group_and_sibling(&login)?;
    grant_in(key, database, &group).await
}

/// Undo half-made roles: revoke what they were granted in `database` (if it exists), then drop
/// them. Without a `database`, roles that still have anything in one stay: the server refuses to
/// drop them.
/// Hold the tenant's lock: the admin is given the roles' privileges for `DROP OWNED` and to end
/// their sessions, and the membership goes with the roles (or is revoked if they can't go).
async fn abandon(admin: &mut Admin, database: Option<&str>, group: &str) -> laravel::Result<()> {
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
        let present =
            match database {
                // What roles were granted in the central database outlives the schema.
                Some(database) if crate::schemas::home(database)?.is_some() => {
                    vec![database.to_owned()]
                }
                Some(database) => admin
                    .texts(
                        "SELECT datname::text FROM pg_catalog.pg_database WHERE datname = $1::text",
                        database,
                    )
                    .await?,
                None => Vec::new(),
            };
        if let (Some(database), false) = (database, present.is_empty()) {
            // `DROP OWNED` also revokes their grants and default privileges in this database,
            // and their grants on shared objects such as the database itself.
            let mut inside = Admin::in_database(database).await?;
            let turn = if crate::schemas::home(database)?.is_some() {
                format!("{SHARED_TURN}; ")
            } else {
                String::new()
            };
            let revoked = inside
                .run(format!("{turn}DROP OWNED BY {}", quoted(&all)))
                .await;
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
    let lock = lock(key).await?;
    let login = match row(key).await {
        Ok(Some((login, _))) => login,
        other => {
            lock.release().await;
            other?;
            return drop_retired(key).await;
        }
    };
    retire(lock, key, &login).await?;
    drop_retired(key).await
}

/// `login`'s row stops being `key`'s, and its lock is released: see
/// [`retired`](crate::tenant_users::retired).
async fn retire(lock: CentralLock, key: &TenantKey, login: &str) -> laravel::Result<()> {
    crate::tenant_users::retired::retire(lock, key, login, &[])
        .await
        .map_err(|error| {
            refusal(format!(
                "tenant `{key}`'s roles weren't dropped, `{login}` among them ({error})"
            ))
        })
}

/// Drop the roles that removals of `key` retired and that are still there, with what they were
/// granted in the tenant's database when there is one. Returns whether there were any. Without the
/// tenant's lock: they're no tenant's any more.
pub(crate) async fn drop_retired(key: &TenantKey) -> laravel::Result<bool> {
    let left = crate::tenant_users::retired::of(key).await?;
    if left.is_empty() {
        return Ok(false);
    }
    let database = with_config(|config| crate::driver::database_name(config, key))??;
    let mut admin = Admin::open().await?;
    let dropped = async {
        for login in &left {
            let (group, _) = group_and_sibling(&checked_role(login.clone())?)?;
            drop_group(&mut admin, key, Some(&database), &group, login).await?;
        }
        Ok(())
    }
    .await;
    admin.close().await;
    dropped.map(|()| true)
}

/// Drop the retired `group` and its login roles, and forget `login`, whose row it was.
async fn drop_group(
    admin: &mut Admin,
    key: &TenantKey,
    database: Option<&str>,
    group: &str,
    login: &str,
) -> laravel::Result<()> {
    abandon(admin, database, group).await.map_err(|error| {
        refusal(format!(
            "tenant `{key}`'s roles `{group}`, `{group}_1` and `{group}_2` weren't dropped \
             ({error}); `tenants:doctor` lists them until they are"
        ))
    })?;
    crate::tenant_users::retired::forget(login).await
}

/// A tenant's roles between [`before_drop`] and its database's forced drop: the tenant's lock
/// held, the admin given its login roles' privileges so the drop may end their sessions.
pub(crate) struct Dropping {
    admin: Admin,
    lock: CentralLock,
    key: TenantKey,
    group: String,
    /// The one its row names.
    login: String,
    logins: Vec<String>,
}

/// Before `key`'s database is dropped `WITH (FORCE)`: take its lock, read its row inside it, and
/// give the admin its login roles' privileges. `None` when it has no roles.
pub(crate) async fn before_drop(key: &TenantKey) -> laravel::Result<Option<Dropping>> {
    let lock = lock(key).await?;
    let found = async {
        let Some((login, _)) = row(key).await? else {
            return Ok(None);
        };
        let (group, _) = group_and_sibling(&login)?;
        let mut admin = Admin::open().await?;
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
            Ok(logins) => Ok(Some((admin, group, login, logins))),
            Err(error) => {
                admin.close().await;
                Err(refusal(format!(
                    "tenant `{key}`'s roles couldn't be prepared for dropping its database \
                     ({error})"
                )))
            }
        }
    }
    .await;
    match found {
        Ok(Some((admin, group, login, logins))) => Ok(Some(Dropping {
            admin,
            lock,
            key: key.clone(),
            group,
            login,
            logins,
        })),
        Ok(None) => {
            lock.release().await;
            Ok(None)
        }
        Err(error) => {
            lock.release().await;
            Err(error)
        }
    }
}

/// Before `tenants:restore` drops `key`'s database to load a backup: [`before_drop`], so the
/// tenant's lock is held until [`Dropping::after_restore`] and the forced drop can end its login
/// roles' sessions. `None` when it has no roles.
pub(crate) async fn before_restore(key: &TenantKey) -> laravel::Result<Option<Dropping>> {
    before_drop(key).await
}

/// After `tenants:restore` loaded a backup into `database` for a tenant that had no roles: make
/// them, then grant on what the backup brought in, as `tenants:db-users` does.
pub(crate) async fn restored_without_roles(key: &TenantKey, database: &str) -> laravel::Result<()> {
    create(key, database).await?;
    let lock = lock(key).await?;
    let granted = async {
        restore_locked(key, database).await?;
        grant(key, database).await
    }
    .await;
    lock.release().await;
    granted
}

impl Dropping {
    /// After `tenants:restore` loaded `database` (`loaded`) or failed to: revoke the membership
    /// [`before_restore`] granted, then, when it loaded, make any missing role again and run a
    /// grant run on whatever the backup brought in: `EXECUTE` taken from `PUBLIC` and the group
    /// on every routine first, then a refusal, granting nothing, for an unpinned
    /// `SECURITY DEFINER` routine or an object another role owns, and the grants. All under the
    /// tenant's lock, which it then releases. Until the grant run succeeds the database stays
    /// closed to the tenant's roles ([`close_database`]).
    pub(crate) async fn after_restore(
        mut self,
        database: &str,
        loaded: bool,
    ) -> laravel::Result<()> {
        let names: Vec<&str> = self.logins.iter().map(String::as_str).collect();
        let revoked = self.admin.disinherit(&names).await;
        self.admin.close().await;
        let granted = if loaded && revoked.is_ok() {
            async {
                restore_locked(&self.key, database).await?;
                grant_in(&self.key, database, &self.group).await
            }
            .await
        } else {
            Ok(())
        };
        self.lock.release().await;
        revoked?;
        granted
    }

    /// Under the tenant's lock, taken again if it was lost: the tenant still has no database. One
    /// that's there was made since, by a process that found these roles and kept them. Whoever
    /// makes one later finds none, since it looks under this same lock.
    async fn still_gone(&mut self) -> Result<(), String> {
        let database = with_config(|config| crate::driver::database_name(config, &self.key))
            .and_then(|name| name)
            .map_err(|error| error.to_string())?;
        hold(&self.key, &mut self.lock).await?;
        let there = self
            .admin
            .texts(
                if crate::placement::in_schema() {
                    "SELECT nspname::text FROM pg_catalog.pg_namespace WHERE nspname = $1::text"
                } else {
                    "SELECT datname::text FROM pg_catalog.pg_database WHERE datname = $1::text"
                },
                &database,
            )
            .await
            .map_err(|error| error.to_string())?;
        if there.is_empty() {
            Ok(())
        } else {
            Err("another process has made its database again since it was dropped".into())
        }
    }

    /// After the drop: when the database went, drop the roles, forget the credentials and the
    /// tenant's lock row; otherwise revoke the membership [`before_drop`] granted. Releases the
    /// lock.
    pub(crate) async fn finish(mut self, database_dropped: bool) -> laravel::Result<()> {
        let logins = std::mem::take(&mut self.logins);
        let names: Vec<&str> = logins.iter().map(String::as_str).collect();
        if !database_dropped {
            let revoked = self.admin.disinherit(&names).await;
            self.admin.close().await;
            self.lock.release().await;
            return revoked;
        }
        let mut lost = false;
        let retired = loop {
            if let Err(why) = self.still_gone().await {
                self.lock.release().await;
                break Err(why);
            }
            // From here a tenant made again has roles of its own.
            let error =
                match crate::tenant_users::retired::retire(self.lock, &self.key, &self.login, &[])
                    .await
                {
                    Ok(()) => break Ok(()),
                    Err(error) => error,
                };
            // Nothing was written. Once more, if the connection was lost, looking again at whose
            // the roles are.
            if lost || !laravel::db::is_lost_connection(&error) {
                break Err(error.to_string());
            }
            lost = true;
            self.lock = match lock(&self.key).await {
                Ok(again) => again,
                Err(error) => break Err(error.to_string()),
            };
        };
        let finished = match retired {
            Ok(()) => Ok(()),
            Err(why) => {
                let _ = self.admin.disinherit(&names).await;
                Err(refusal(format!(
                    "tenant `{}`'s roles `{}`, `{}_1` and `{}_2` weren't dropped: {why}",
                    self.key, self.group, self.group, self.group
                )))
            }
        };
        let finished = match finished {
            // Not told which database: it's gone, and what they were granted with it. Not so with
            // a schema: they were granted `CONNECT` on the database it was in.
            Ok(()) => {
                let (key, group) = (&self.key, &self.group);
                let schema = if crate::placement::in_schema() {
                    with_config(|config| crate::driver::database_name(config, key))
                        .and_then(|name| name)
                        .ok()
                } else {
                    None
                };
                drop_group(&mut self.admin, key, schema.as_deref(), group, &self.login).await
            }
            failed => failed,
        };
        self.admin.close().await;
        finished
    }
}

/// Delete `key`'s credentials row, if it names one of `group`'s login roles. If the tenant's lock
/// was lost, the tenant may have been made again since, with roles of its own.
async fn forget(key: &TenantKey, group: &str) -> laravel::Result<()> {
    central()?
        .query(
            "DELETE FROM tenant_database_users WHERE tenant_key = $1::text \
             AND username IN ($2::text, $3::text)",
        )
        .bind(key.as_str())
        .bind(format!("{group}_1"))
        .bind(format!("{group}_2"))
        .statement()
        .await?;
    Ok(())
}

/// Recreate whichever of `key`'s three roles is missing (dropped by hand, or left by a crash),
/// under its lock: the stored login role with its stored password, the other with a random
/// one nothing stores, the group with its database grants. Returns the names recreated;
/// `tenants:db-users` then grants on what the database holds.
pub(crate) async fn restore(key: &TenantKey, database: &str) -> laravel::Result<Vec<String>> {
    let lock = lock(key).await?;
    let restored = restore_locked(key, database).await;
    lock.release().await;
    restored
}

async fn restore_locked(key: &TenantKey, database: &str) -> laravel::Result<Vec<String>> {
    let Some((active, encrypted)) = row(key).await? else {
        return Ok(Vec::new());
    };
    let (group, idle) = group_and_sibling(&active)?;
    let mut admin = Admin::open().await?;
    let restored = async {
        let existing = admin.existing(&[&group, &active, &idle]).await?;
        let missing: Vec<String> = [&group, &active, &idle]
            .into_iter()
            .filter(|role| !existing.contains(role))
            .cloned()
            .collect();
        if missing.is_empty() {
            return Ok(missing);
        }
        let group_missing = missing.contains(&group);
        let mut sql = String::new();
        if group_missing {
            admin.require_owner(database).await?;
            let _ = write!(
                sql,
                "CREATE ROLE \"{group}\" {GROUP_ATTRIBUTES}; {}; ",
                database_grants(database, &group)?
            );
        }
        let mut members = Vec::new();
        let mode = password_mode()?;
        let mut secrets = Vec::new();
        for login in [&active, &idle] {
            if missing.contains(login) {
                let password = if *login == active {
                    laravel::crypt::decrypt_string(&encrypted).map_err(|error| {
                        refusal(format!(
                            "tenant `{key}`'s stored role `{active}` is missing, and its stored \
                             password can't be decrypted ({error}) to make it again; nothing \
                             was changed"
                        ))
                    })?
                } else {
                    new_password()
                };
                let literal = password_literal(&password, mode)?;
                let _ = write!(
                    sql,
                    "CREATE ROLE \"{login}\" {LOGIN_ATTRIBUTES} PASSWORD '{literal}'; "
                );
                secrets.push(password);
                secrets.push(literal);
            }
            if group_missing || missing.contains(login) {
                members.push(login.as_str());
            }
        }
        let grant = format!(
            "GRANT \"{group}\" TO {} WITH INHERIT TRUE, SET FALSE",
            quoted(&members)
        );
        if secrets.is_empty() {
            admin.run(format!("{sql}{grant}")).await?;
        } else {
            // The statements that hold passwords alone, so a failing grant doesn't make the
            // server log them (`log_min_error_statement` logs the whole failed query string).
            let (passwords, rest) = split_password_statements(&sql);
            with_secrets(&mut admin, passwords, format!("{rest}{grant}"), &secrets).await?;
        }
        Ok::<_, laravel::Error>(missing)
    }
    .await;
    admin.close().await;
    let missing = restored.map_err(|error| {
        refusal(format!(
            "tenant `{key}`'s missing roles couldn't be made again ({error})"
        ))
    })?;
    if !missing.is_empty() {
        prove(key, database).await?;
    }
    Ok(missing)
}

/// Which of `key`'s three roles don't exist, for `tenants:doctor` and `--dry-run`. Empty when
/// all do or it has no roles.
pub(crate) async fn missing_roles(key: &TenantKey) -> laravel::Result<Vec<String>> {
    let Some((active, _)) = row(key).await? else {
        return Ok(Vec::new());
    };
    let (group, idle) = group_and_sibling(&active)?;
    let mut admin = Admin::open().await?;
    let existing = admin.existing(&[&group, &active, &idle]).await;
    admin.close().await;
    let existing = existing?;
    Ok([group, active, idle]
        .into_iter()
        .filter(|role| !existing.contains(role))
        .collect())
}

/// What `--rotate` would find for `key`, without changing anything: for `--dry-run`.
pub(crate) async fn planned_rotation(key: &TenantKey, repair: bool) -> laravel::Result<String> {
    let config = with_config(Clone::clone)?;
    let database = crate::driver::database_name(&config, key)?;
    let Some((active, encrypted)) = row(key).await? else {
        return Ok("has no roles: would fail".to_owned());
    };
    let (_, idle) = group_and_sibling(&active)?;
    let missing = missing_roles(key).await?;
    if !missing.is_empty() {
        return Ok(format!(
            "would fail: its roles {} are missing (`tenants:db-users --tenant={key}` makes them \
             again)",
            quoted_names(&missing)
        ));
    }
    let Ok(password) = laravel::crypt::decrypt_string(&encrypted) else {
        return Ok(
            "would fail: its stored password can't be decrypted, so whether it logs in can't be \
             checked"
                .to_owned(),
        );
    };
    let resets = "reset both login roles' own settings";
    Ok(
        match (logs_in(&database, &active, &password).await, repair) {
            (Ok(()), false) => format!(
                "would rotate its password: {resets}, give `{idle}` a new password and log in with \
             it, store it, and give `{active}`'s large objects to the group; `{active}` keeps \
             working until --discard-old"
            ),
            (Ok(()), true) => format!(
                "would refuse: its stored password logs in as `{active}`, so there is nothing to \
             repair (use --rotate)"
            ),
            (Err(failure), false) if failure.rejected => format!(
                "would refuse: its stored password doesn't log in as `{active}` ({failure}). \
             `--rotate --repair` would {resets}, give `{idle}` a new password and store it, \
             discard `{active}`'s password and end its sessions, and give its large objects to \
             the group"
            ),
            (Err(failure), true) if failure.rejected => format!(
                "would repair: its stored password doesn't log in as `{active}` ({failure}); would \
             {resets}, give `{idle}` a new password and store it, discard `{active}`'s password \
             and end its sessions, and give its large objects to the group"
            ),
            (Err(failure), _) => format!(
                "would fail: whether its stored password logs in as `{active}` couldn't be checked \
             ({failure})"
            ),
        },
    )
}

/// `names`, each in backticks, joined with `, `.
fn quoted_names(names: &[String]) -> String {
    names
        .iter()
        .map(|name| format!("`{name}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Give `key` a new password on its idle login role, log in with it, store it, and switch
/// tenant connections to that role, under its lock, reading its row inside it.
///
/// Only when the stored password logs in: the stored login role keeps working until
/// [`discard_old`], so connections other processes open meanwhile still log in. When the server
/// answers that the stored password is wrong (the tenant changed it with `ALTER ROLE
/// CURRENT_USER PASSWORD`, or it was changed outside the package), `repair` must be given: the
/// old login role then gets a random password nothing stores and its sessions end at once.
/// Any other failure to log in (a connection limit, a timeout, the server out of reach), or a
/// stored password that can't be decrypted, changes nothing.
pub(crate) async fn rotate(key: &TenantKey, repair: bool) -> laravel::Result<String> {
    let config = with_config(Clone::clone)?;
    let database = crate::driver::database_name(&config, key)?;
    let mut lock = lock(key).await?;
    let rotated = rotate_locked(key, &database, repair, &mut lock).await;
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

/// [`rotate`] under the lock: what it did, the login role the tenant now connects as, and
/// whether it was a repair.
async fn rotate_locked(
    key: &TenantKey,
    database: &str,
    repair: bool,
    lock: &mut CentralLock,
) -> laravel::Result<(String, String, bool)> {
    let checked = rotation_checks(key, database, repair).await?;
    let (Login { active, encrypted }, idle, group, repairing) = checked;
    // The large objects first, while nothing has changed: if they can't all be moved, the
    // tenant stays on `active`, which still owns the rest.
    give_large_objects(database, &group, &active)
        .await
        .map_err(|error| {
            refusal(format!(
                "tenant `{key}`'s password wasn't rotated: the large objects `{active}` owns \
                 couldn't be given to `{group}` first ({error}). It still logs in as `{active}`; \
                 the objects already given stay readable to it, and nothing else was changed"
            ))
        })?;
    let password = new_password();
    let literal = password_literal(&password, password_mode()?)?;
    let mut admin = Admin::open().await?;
    // Settings the tenant gave either login role (`ALTER ROLE CURRENT_USER SET`, such as
    // `default_transaction_read_only`) go first: the role being switched to starts clean.
    let mut ours = Ours {
        key,
        lock,
        encrypted,
    };
    let changed = async {
        admin.reset_settings(&idle).await?;
        admin.reset_settings(&active).await?;
        // Moving the large objects may have taken minutes. If another process has rotated since,
        // `idle` is the stored role now.
        let sql = format!("ALTER ROLE \"{idle}\" LOGIN PASSWORD '{literal}'");
        let secrets = [password.clone(), literal.clone()];
        let set = admin.set_password(&mut ours, &sql, &secrets).await;
        set.map_err(Unset::into_error)
    }
    .await;
    let checked = match changed {
        Ok(()) => logs_in(database, &idle, &password)
            .await
            .map_err(|failure| {
                refusal(format!(
                    "tenant `{key}`'s role `{idle}` doesn't log in with its new password \
                     ({failure})"
                ))
            }),
        Err(error) => Err(error),
    };
    let stored = match checked {
        Ok(()) => store_rotated(key, &ours.encrypted, &idle, &password).await,
        Err(error) => Err((error, Stored::No)),
    };
    match stored {
        // From here a role is this process's while the row holds the new password.
        Ok(stored) => ours.encrypted = stored,
        Err((error, held)) => {
            let refused = not_rotated(&mut admin, &mut ours, (&active, &idle), &error, &held).await;
            // A repair's stored password never logged in, so there's nothing to mend; unless
            // another process has stored one since, and this one's was set over it.
            let mended = match held {
                Stored::No if !repairing || ours.still().await.is_err() => {
                    mend(&mut admin, key, ours.lock, database).await
                }
                _ => None,
            };
            admin.close().await;
            return Err(with_mended(refused, mended));
        }
    }
    let finished = async {
        if repairing {
            let scrambled = admin.scramble(&active, &mut ours).await;
            scrambled.map_err(Unset::into_error).map_err(|error| {
                refusal(format!(
                    "tenant `{key}` now logs in as `{idle}` with a new password, but `{active}`, \
                     whose stored password didn't log in, COULDN'T BE RESET ({error}): \
                     `ALTER ROLE \"{active}\" PASSWORD NULL`"
                ))
            })?;
        } else {
            // A membership a crash left on either login role goes too.
            admin.disinherit(&[&active, &idle]).await?;
        }
        // What `active`'s sessions made since: few, if any.
        give_large_objects(database, &group, &active)
            .await
            .map_err(|error| {
                refusal(format!(
                    "tenant `{key}` now logs in as `{idle}`, but the large objects `{active}` \
                     owns couldn't be given to `{group}` ({error}); --discard-old tries again"
                ))
            })?;
        prove(key, database).await
    }
    .await;
    if let Err(error) = finished {
        let mended = mend(&mut admin, key, ours.lock, database).await;
        admin.close().await;
        return Err(with_mended(error, mended));
    }
    admin.close().await;
    Ok((rotated(&active, &idle, repairing), idle, repairing))
}

/// What a finished rotation from `active` to `idle` says it did.
fn rotated(active: &str, idle: &str, repairing: bool) -> String {
    if repairing {
        format!(
            "repaired: its stored password didn't log in as `{active}`, so connections now log \
             in as `{idle}` with a new one, `{active}`'s password was discarded and its \
             sessions ended, its large objects were given to the group, and both roles' own \
             settings were reset"
        )
    } else {
        format!(
            "rotated its password: connections now log in as `{idle}`; `{active}` keeps \
             working until --discard-old"
        )
    }
}

/// Undo a rotation from `active` to `idle` whose new password couldn't be set, checked or stored,
/// and say what was done.
async fn not_rotated(
    admin: &mut Admin,
    ours: &mut Ours<'_>,
    (active, idle): (&str, &str),
    error: &laravel::Error,
    held: &Stored,
) -> laravel::Error {
    let key = ours.key;
    if matches!(held, Stored::Unknown) {
        // Either role may be the stored one, and both log in: resetting `idle` could lock the
        // tenant out.
        return refusal(format!(
            "tenant `{key}`'s new password for `{idle}` couldn't be stored ({error}), and \
             whether it was stored after all couldn't be checked either, so nothing more was \
             changed: `{active}` and `{idle}` keep their passwords. Rotate again once the \
             central database answers"
        ));
    }
    // Nothing stores the new password: leave the idle role with none anyone knows.
    let scrambled = match admin.scramble(idle, ours).await {
        Ok(()) => Ok(()),
        // Another process that rotated since has made `idle` the stored role, with its own
        // password.
        Err(Unset::NotOurs(why)) => {
            return refusal(format!(
                "tenant `{key}`'s password wasn't rotated by this command ({error}), and {why}, \
                 so nothing more was changed: `{idle}` keeps the password it has"
            ));
        }
        Err(Unset::Failed(error)) => Err(error),
    };
    refusal(format!(
        "tenant `{key}`'s password wasn't rotated ({error}); its stored role `{active}` is \
         unchanged{}",
        match scrambled {
            Ok(()) => String::new(),
            Err(scramble) => format!(
                ", and `{idle}` COULDN'T BE RESET ({scramble}): \
                 `ALTER ROLE \"{idle}\" PASSWORD NULL`"
            ),
        }
    ))
}

/// `error`, with what [`mend`] did about it.
fn with_mended(error: laravel::Error, mended: Option<String>) -> laravel::Error {
    match mended {
        Some(mended) => refusal(format!("{error}; {mended}")),
        None => error,
    }
}

/// After a change that went wrong: the role `key`'s row names logs in with the password the row
/// holds, or is given it again. Says what it did, or why it couldn't; `None` when all is well.
///
/// Looking whose a role is and the `ALTER ROLE` after it are two steps. If the tenant's lock is
/// lost between them, another process's rotation can finish first, and this one's password is
/// then set over the one it stored.
async fn mend(
    admin: &mut Admin,
    key: &TenantKey,
    lock: &mut CentralLock,
    database: &str,
) -> Option<String> {
    let mut mended = None;
    // Set at most twice, and looked at once more after the second.
    for tries in 0..3 {
        if let Err(why) = hold(key, lock).await {
            return Some(format!(
                "whether the stored password still logs in wasn't checked: {why}"
            ));
        }
        let stored = match row(key).await {
            Ok(Some((role, encrypted))) => laravel::crypt::decrypt_string(&encrypted)
                .map(|password| (role, encrypted, password)),
            Ok(None) => return None,
            Err(error) => Err(error),
        };
        let (role, encrypted, password) = match stored {
            Ok(stored) => stored,
            Err(error) => {
                return Some(format!(
                    "whether the stored password still logs in couldn't be checked: it couldn't \
                     be read ({error})"
                ));
            }
        };
        match logs_in(database, &role, &password).await {
            Ok(()) => return mended,
            Err(failure) if !failure.rejected => {
                return Some(format!(
                    "whether the stored password still logs in as `{role}` couldn't be checked \
                     ({failure})"
                ));
            }
            Err(_) if tries == 2 => break,
            Err(_) => {}
        }
        let set = async {
            let literal = password_literal(&password, password_mode()?)?;
            let sql = format!("ALTER ROLE \"{role}\" LOGIN PASSWORD '{literal}'");
            let secrets = [password.clone(), literal];
            let mut ours = Ours {
                key,
                lock: &mut *lock,
                encrypted,
            };
            let set = admin.set_password(&mut ours, &sql, &secrets).await;
            set.map_err(Unset::into_error)
        }
        .await;
        mended = Some(match set {
            Ok(()) => {
                format!("another process had rotated it, and `{role}` has that password again")
            }
            Err(error) => format!("`{role}` COULDN'T BE GIVEN its stored password again ({error})"),
        });
    }
    Some(format!(
        "the stored password doesn't log in: run `tenants:db-users --rotate --repair \
         --tenant={key}`"
    ))
}

/// A tenant's roles while this process may change their passwords: it holds the tenant's lock,
/// and the row holds the password it last saw there.
struct Ours<'a> {
    key: &'a TenantKey,
    lock: &'a mut CentralLock,
    encrypted: String,
}

#[cfg_attr(
    not(feature = "postgres"),
    allow(dead_code, reason = "no role is changed")
)]
impl Ours<'_> {
    /// `Err` says why the roles aren't this process's to change any more.
    async fn still(&mut self) -> Result<(), String> {
        still_ours(self.key, self.lock, &self.encrypted).await
    }
}

/// Why a role's password wasn't set.
#[cfg_attr(
    not(feature = "postgres"),
    allow(dead_code, reason = "no role is changed")
)]
enum Unset {
    /// Another process may have set it since: see [`Ours`].
    NotOurs(String),
    Failed(laravel::Error),
}

impl Unset {
    fn into_error(self) -> laravel::Error {
        match self {
            Self::NotOurs(why) => refusal(format!("{why}, so it was left as it is")),
            Self::Failed(error) => error,
        }
    }
}

/// A tenant's stored login role and password, still encrypted.
struct Login {
    active: String,
    encrypted: String,
}

/// What [`rotate_locked`] checks before changing anything: the tenant's stored login role, its
/// idle sibling, its group, and whether this is a repair. Refuses, changing nothing, when the
/// stored password can't be decrypted, a role is missing, or `repair` doesn't match what the
/// server says of the stored password.
async fn rotation_checks(
    key: &TenantKey,
    database: &str,
    repair: bool,
) -> laravel::Result<(Login, String, String, bool)> {
    let (active, encrypted) = row(key).await?.ok_or_else(|| {
        refusal(format!(
            "tenant `{key}` has no PostgreSQL role; run `tenants:db-users --tenant={key}`"
        ))
    })?;
    let (group, idle) = group_and_sibling(&active)?;
    let stored = laravel::crypt::decrypt_string(&encrypted).map_err(|error| {
        refusal(format!(
            "tenant `{key}`'s stored password can't be decrypted ({error}), so whether it still \
             logs in as `{active}` can't be checked; nothing was changed. Restore the \
             application key that encrypted it"
        ))
    })?;
    let missing = missing_roles(key).await?;
    if !missing.is_empty() {
        return Err(refusal(format!(
            "tenant `{key}`'s roles {} are missing; `tenants:db-users --tenant={key}` makes them \
             again. Nothing was changed",
            quoted_names(&missing)
        )));
    }
    let repairing = match logs_in(database, &active, &stored).await {
        Ok(()) if repair => {
            return Err(refusal(format!(
                "tenant `{key}`'s stored password logs in as `{active}`: there is nothing to \
                 repair, and --repair would discard a working password. Use --rotate; nothing \
                 was changed"
            )));
        }
        Ok(()) => false,
        Err(failure) if failure.rejected && repair => true,
        Err(failure) if failure.rejected => {
            return Err(refusal(format!(
                "tenant `{key}`'s stored password no longer logs in as `{active}` (the server \
                 says: {failure}). `tenants:db-users --rotate --repair --tenant={key}` gives \
                 `{idle}` a new password, discards `{active}`'s and ends its sessions; nothing \
                 was changed"
            )));
        }
        Err(failure) => {
            return Err(refusal(format!(
                "whether tenant `{key}`'s stored password still logs in as `{active}` couldn't \
                 be checked ({failure}); nothing was changed"
            )));
        }
    };
    Ok((Login { active, encrypted }, idle, group, repairing))
}

/// Store `login` and `password` as `key`'s credentials, if the row still holds the password
/// `before`: another process may have stored one since, when the lock was lost. Returns the
/// password as the row holds it. An error comes with what the row holds all the same, never
/// [`Stored::Yes`]: that's a success.
async fn store_rotated(
    key: &TenantKey,
    before: &str,
    login: &str,
    password: &str,
) -> Result<String, (laravel::Error, Stored)> {
    let not = |error| (error, Stored::No);
    let encrypted = laravel::crypt::encrypt_string(password).map_err(not)?;
    let updated = central()
        .map_err(not)?
        .query(
            "UPDATE tenant_database_users SET username = $1, password = $2, \
             rotated_at = CURRENT_TIMESTAMP \
             WHERE tenant_key = $3 AND password COLLATE \"C\" = $4",
        )
        .bind(login.to_owned())
        .bind(encrypted.clone())
        .bind(key.as_str())
        .bind(before.to_owned())
        .statement()
        .await;
    let error = match updated {
        Ok(updated) if updated.rows_affected() > 0 => return Ok(encrypted),
        // Sent twice after a lost reply, the second changes nothing.
        Ok(_) => changed_since(),
        Err(error) => error,
    };
    match stored_after_all(key, &encrypted).await {
        Stored::Yes => Ok(encrypted),
        held => Err((error, held)),
    }
}

/// Give the large objects `login` owns in `database` to `group`, so whichever login role is
/// stored reads, writes and unlinks them. A large object belongs to the role that made it; the
/// login roles alternate. The admin is a member of `login` (to act as its owner) and may
/// `SET ROLE` to `group` (to make it the owner) only for this: granted before and revoked
/// after, under the tenant's lock. They move [`LARGE_OBJECT_BATCH`] at a time, each batch in a
/// transaction of its own, so any number fits the server's lock table; a failure part-way
/// leaves the rest with `login`, and the next call carries on.
#[cfg(feature = "postgres")]
async fn give_large_objects(database: &str, group: &str, login: &str) -> laravel::Result<()> {
    let mut inside = Admin::in_database(database).await?;
    let given = async {
        if owned_large_objects(&mut inside, login).await? == 0 {
            return Ok(());
        }
        inside
            .run(format!(
                "GRANT \"{login}\" TO CURRENT_USER WITH INHERIT TRUE, SET FALSE; \
                 GRANT \"{group}\" TO CURRENT_USER WITH INHERIT FALSE, SET TRUE"
            ))
            .await?;
        // Each batch its own transaction: one takes a lock per object, and the server's lock
        // table holds a few thousand per connection.
        let moved = async {
            loop {
                inside
                    .run(format!(
                        "DO $tenancy$ DECLARE lo oid; BEGIN \
                         FOR lo IN SELECT oid FROM pg_catalog.pg_largeobject_metadata \
                         WHERE lomowner = (SELECT oid FROM pg_catalog.pg_roles \
                           WHERE rolname = '{login}') \
                         LIMIT {LARGE_OBJECT_BATCH} \
                         LOOP EXECUTE format('ALTER LARGE OBJECT %s OWNER TO \"{group}\"', lo); \
                         END LOOP; END $tenancy$"
                    ))
                    .await?;
                if owned_large_objects(&mut inside, login).await? == 0 {
                    return Ok::<_, laravel::Error>(());
                }
            }
        }
        .await;
        let revoked = inside
            .run(format!("REVOKE \"{login}\", \"{group}\" FROM CURRENT_USER"))
            .await;
        moved.and(revoked)
    }
    .await;
    inside.close().await;
    given
}

/// Large objects moved to the group in one transaction.
#[cfg(feature = "postgres")]
const LARGE_OBJECT_BATCH: u32 = 1000;

/// How many large objects `login` owns in the database `admin` is in.
#[cfg(feature = "postgres")]
async fn owned_large_objects(admin: &mut Admin, login: &str) -> laravel::Result<i64> {
    Ok(admin
        .0
        .query(
            "SELECT count(*) FROM pg_catalog.pg_largeobject_metadata \
             WHERE lomowner = (SELECT oid FROM pg_catalog.pg_roles WHERE rolname = $1::text)",
        )
        .bind(login.to_owned())
        .scalar::<i64>()
        .await?
        .unwrap_or_default())
}

#[cfg(not(feature = "postgres"))]
#[allow(clippy::unused_async)]
async fn give_large_objects(_database: &str, _group: &str, _login: &str) -> laravel::Result<()> {
    Ok(())
}

/// Stop `key`'s previous login role working, after a [`rotate`]: give it a random password
/// nothing stores, end its sessions, and give the large objects it made to the group. Under the
/// tenant's lock, reading the row inside it; finishes by logging in with the stored credential.
pub(crate) async fn discard_old(key: &TenantKey) -> laravel::Result<String> {
    let config = with_config(Clone::clone)?;
    let database = crate::driver::database_name(&config, key)?;
    let mut lock = lock(key).await?;
    let discarded = async {
        let Some((active, encrypted)) = row(key).await? else {
            return Err(refusal(format!(
                "tenant `{key}` has no PostgreSQL role; run `tenants:db-users --tenant={key}`"
            )));
        };
        let (group, idle) = group_and_sibling(&active)?;
        let missing = missing_roles(key).await?;
        if !missing.is_empty() {
            return Err(refusal(format!(
                "tenant `{key}`'s roles {} are missing; `tenants:db-users --tenant={key}` makes \
                 them again. Nothing was changed",
                quoted_names(&missing)
            )));
        }
        // The large objects first, while the previous role still works: if they can't all be
        // moved, nothing is discarded.
        give_large_objects(&database, &group, &idle)
            .await
            .map_err(|error| {
                refusal(format!(
                    "tenant `{key}`'s previous role `{idle}` wasn't discarded: the large objects \
                     it owns couldn't be given to `{group}` first ({error}); nothing else was \
                     changed"
                ))
            })?;
        let mut admin = Admin::open().await?;
        // A rotation since, when the lock was lost, has made `idle` the stored role.
        let mut ours = Ours {
            key,
            lock: &mut lock,
            encrypted,
        };
        let scrambled = match admin.scramble(&idle, &mut ours).await {
            // A membership a crash left on the stored role goes too.
            Ok(()) => admin.disinherit(&[&active]).await,
            Err(error) => Err(error.into_error()),
        };
        admin.close().await;
        scrambled.map_err(|error| {
            refusal(format!(
                "tenant `{key}`'s previous role `{idle}` wasn't reset ({error})"
            ))
        })?;
        // What its sessions made before they ended: few, if any.
        give_large_objects(&database, &group, &idle)
            .await
            .map_err(|error| {
                refusal(format!(
                    "tenant `{key}`'s previous role `{idle}` was discarded, but the large \
                     objects it made since couldn't be given to `{group}` ({error}); \
                     --discard-old tries again"
                ))
            })?;
        if let Err(error) = prove(key, &database).await {
            let mended = match Admin::open().await {
                Ok(mut admin) => {
                    let mended = mend(&mut admin, key, ours.lock, &database).await;
                    admin.close().await;
                    mended
                }
                Err(_) => None,
            };
            return Err(with_mended(error, mended));
        }
        Ok(format!(
            "discarded `{idle}`'s password and ended its sessions"
        ))
    }
    .await;
    lock.release().await;
    discarded
}

/// What's wrong with `key`'s credential, for `tenants:doctor`: no row, a missing role, a
/// password that can't be decrypted or is empty, or a stored password that doesn't log in.
/// `None` when nothing is.
pub(crate) async fn credential_problem(key: &TenantKey, database: &str) -> Option<String> {
    match missing_roles(key).await {
        Ok(missing) if !missing.is_empty() => {
            return Some(format!(
                "its roles {} are missing; `tenants:db-users --tenant={key}` makes them again",
                quoted_names(&missing)
            ));
        }
        Err(error) => return Some(format!("its roles couldn't be checked: {error}")),
        Ok(_) => {}
    }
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
        .map(|failure| {
            if failure.rejected {
                format!(
                    "its stored password doesn't log in as `{}` ({failure}); \
                     `tenants:db-users --rotate --repair --tenant={key}` repairs it",
                    credentials.username
                )
            } else {
                format!(
                    "whether its stored password logs in as `{}` couldn't be checked \
                     ({failure})",
                    credentials.username
                )
            }
        })
}

/// Inside `key`'s database: a tenant role that may make temporary objects, tables its roles
/// can't read, objects they own (they should own
/// nothing but large objects), privileges on the package's own tables beyond reading the
/// marker, and what [`grant_in`] would refuse (an unpinned `SECURITY DEFINER` routine, an
/// object another role owns). `None` when nothing is wrong or it has no roles.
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
            concat!(
                "SELECT concat_ws(' | ', \
                   (SELECT 'may make temporary objects as ' \
                      || string_agg(r.rolname::text, ', ' ORDER BY 1) \
                      || ' (TEMPORARY on its database, which no tenant role is given; \
                      `tenants:db-users` revokes it)' \
                    FROM pg_catalog.pg_roles r \
                    WHERE r.rolname IN ($1::text, $1::text || '_1', $1::text || '_2') \
                    AND has_database_privilege(r.oid, current_database(), 'TEMPORARY')), \
                   (SELECT 'can''t read ' || string_agg(c.oid::regclass::text, ', ' ORDER BY 1) \
                    FROM pg_catalog.pg_class c \
                    JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                    WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f') \
                    AND n.nspname NOT LIKE 'pg\\_%' AND n.nspname <> 'information_schema' \
                    AND c.oid NOT IN (",
                package_objects!(),
                ") AND NOT has_table_privilege($1::text, c.oid, 'SELECT')), \
                   (SELECT 'owns ' || string_agg(c.oid::regclass::text, ', ' ORDER BY 1) \
                    FROM pg_catalog.pg_class c \
                    WHERE pg_catalog.pg_get_userbyid(c.relowner) IN ($1::text, $1::text || '_1', $1::text || '_2')), \
                   (SELECT 'holds privileges it shouldn''t on ' \
                      || string_agg(c.oid::regclass::text, ', ' ORDER BY 1) \
                    FROM pg_catalog.pg_class c WHERE c.oid IN (",
                package_objects!(),
                ") AND CASE WHEN c.relkind = 'S' \
                      THEN has_sequence_privilege($1::text, c.oid, 'USAGE, SELECT, UPDATE') \
                      WHEN c.oid = to_regclass('public.tenant_provisioning') \
                      THEN has_table_privilege($1::text, c.oid, \
                        'INSERT, UPDATE, DELETE, TRUNCATE, REFERENCES, TRIGGER') \
                      ELSE has_table_privilege($1::text, c.oid, \
                        'SELECT, INSERT, UPDATE, DELETE, TRUNCATE, REFERENCES, TRIGGER') END))"
            ),
            &group,
        )
        .await;
    admin.close().await;
    match found {
        Ok(found) => {
            if let Some(found) = found.into_iter().find(|text| !text.is_empty()) {
                return Some(found);
            }
        }
        Err(error) => return Some(format!("its database couldn't be checked: {error}")),
    }
    grant_problem(key, database).await
}

/// Roles under the prefix that belong to no stored credential: what a deprovision couldn't
/// drop, or roles a failed run left. Each with its group's name.
pub(crate) async fn leftover_roles(stored: &[String]) -> laravel::Result<Vec<String>> {
    let config = with_config(Clone::clone)?;
    let mut admin = Admin::open().await?;
    let pattern = prefix_pattern(&config);
    let found = admin
        .texts(
            "SELECT rolname::text FROM pg_catalog.pg_roles WHERE rolname LIKE $1::text ORDER BY 1",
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
            .strip_prefix(config.account_prefix())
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
    let admin = Admin::open().await?;
    let rows = async {
        #[cfg(feature = "postgres")]
        {
            let rows = admin
                .0
                .query(
                    "SELECT d.datname::text, CASE WHEN a.grantee = 0 THEN 'PUBLIC' \
                 ELSE pg_catalog.pg_get_userbyid(a.grantee)::text END \
                 FROM pg_catalog.pg_database d, \
                 LATERAL aclexplode(coalesce(d.datacl, acldefault('d', d.datdba))) a \
                 WHERE d.datallowconn AND a.privilege_type = 'CONNECT' \
                 AND (a.grantee = 0 OR pg_catalog.pg_get_userbyid(a.grantee) LIKE $1::text) \
                 ORDER BY 1, 2",
                )
                .bind(pattern)
                .select()
                .await?;
            rows.iter()
                .map(|row| Ok((row.try_get::<String>(0)?, row.try_get::<String>(1)?)))
                .collect::<laravel::Result<Vec<_>>>()
        }
        #[cfg(not(feature = "postgres"))]
        {
            let _ = (pattern, &admin);
            laravel::Result::<Vec<(String, String)>>::Ok(Vec::new())
        }
    }
    .await;
    admin.close().await;
    // A tenant group's grant on its own database is expected.
    let mut own = std::collections::HashMap::new();
    let places = match laravel::container::resolve::<crate::Tenants>().await {
        Ok(tenants) => crate::placement::places(&tenants).await?,
        Err(_) => crate::placement::Places::default(),
    };
    let chosen: std::collections::HashMap<TenantKey, String> = places
        .databases
        .into_iter()
        .map(|(name, key)| (key, name))
        .collect();
    for (key, login) in listed().await? {
        if let (Ok(parsed), Ok((group, _))) = (TenantKey::parse(&key), group_and_sibling(&login)) {
            let database = match chosen.get(&parsed) {
                _ if places.in_schemas.contains(&parsed) => {
                    crate::schemas::central(&config, &parsed)?
                }
                Some(name) => name.clone(),
                None => crate::driver::database_name(&config, &parsed)?,
            };
            own.insert(group, database);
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
            .account_prefix()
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
             AND (m.inherit_option OR m.set_option) AND r.rolname LIKE $1::text ORDER BY 1",
            &prefix_pattern(&config),
        )
        .await;
    admin.close().await;
    found
}

/// Revoke the admin's `INHERIT` or `SET` memberships in `roles`, each under its tenant's lock
/// (or, for a role no stored credential names, a lock of its group's own).
pub(crate) async fn revoke_admin_memberships(roles: &[String]) -> laravel::Result<()> {
    let tenants: Vec<(String, String)> = listed().await?;
    for role in roles {
        let role = checked_role(role.clone())?;
        let group = group_and_sibling(&role).map_or_else(|_| role.clone(), |(group, _)| group);
        let owner = tenants.iter().find_map(|(key, login)| {
            group_and_sibling(login)
                .ok()
                .filter(|(stored, _)| *stored == group)
                .and_then(|_| TenantKey::parse(key).ok())
        });
        let lock = match &owner {
            Some(key) => lock(key).await?,
            None => {
                lock_named(
                    format!("roles-unstored:{group}"),
                    &format!("the roles `{group}…`"),
                )
                .await?
            }
        };
        let revoked = async {
            let mut admin = Admin::open().await?;
            let revoked = admin.disinherit(&[&role]).await;
            admin.close().await;
            revoked
        }
        .await;
        if owner.is_some() {
            lock.release().await;
        } else {
            lock.release_forgetting(&[]).await;
        }
        revoked?;
    }
    Ok(())
}

/// Every per-role setting on a role under the prefix, as `(role, where, settings)`: what
/// `ALTER ROLE CURRENT_USER SET` from inside a tenant leaves. `where` is a database, or `every
/// database`. `tenants:db-users --rotate` resets them.
pub(crate) async fn role_settings() -> laravel::Result<Vec<(String, String, String)>> {
    let config = with_config(Clone::clone)?;
    let admin = Admin::open().await?;
    let found = async {
        #[cfg(feature = "postgres")]
        {
            let rows = admin
                .0
                .query(
                    "SELECT r.rolname::text, coalesce(d.datname::text, 'every database'), \
                 array_to_string(s.setconfig, ', ') \
                 FROM pg_catalog.pg_db_role_setting s \
                 JOIN pg_catalog.pg_roles r ON r.oid = s.setrole \
                 LEFT JOIN pg_catalog.pg_database d ON d.oid = s.setdatabase \
                 WHERE r.rolname LIKE $1::text ORDER BY 1, 2",
                )
                .bind(prefix_pattern(&config))
                .select()
                .await?;
            rows.iter()
                .map(|row| {
                    Ok((
                        row.try_get::<String>(0)?,
                        row.try_get::<String>(1)?,
                        row.try_get::<String>(2)?,
                    ))
                })
                .collect::<laravel::Result<Vec<_>>>()
        }
        #[cfg(not(feature = "postgres"))]
        {
            let _ = (&config, &admin);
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
             WHERE d.datname = $1::text AND EXISTS (SELECT 1 FROM \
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

/// Revoke `PUBLIC`'s `CONNECT` on the central database, which the admin account owns, and grant
/// it to the admin account and to the central connection's role: the step `tenants:db-users`
/// takes, and every provisioning run on the default server with tenant roles. One implicit
/// transaction: closed with both grants, or unchanged.
pub(crate) async fn revoke_central_connect(central: &CentralConnect) -> laravel::Result<()> {
    crate::database::check_database_name(&central.database, Driver::Postgres)?;
    if !central.owned() {
        return Err(refusal(format!(
            "the central database {} is owned by `{}`, not the admin account `{}`",
            central.database, central.owner, central.admin
        )));
    }
    let database = &central.database;
    #[cfg_attr(not(feature = "postgres"), allow(unused_mut))]
    let mut sql = format!(
        "{SHARED_TURN}; {}; GRANT CONNECT ON DATABASE \"{database}\" TO CURRENT_USER",
        central.statement()
    );
    // The central connection's role too, when it's another role that exists.
    #[cfg(feature = "postgres")]
    if let Some(user) = with_config(crate::driver::central_connection_name)
        .ok()
        .and_then(|name| crate::connections::postgres_user_of(&name))
    {
        // Its name on the server, without what a proxy in front needs.
        let suffix = with_config(|config| config.postgres_login_suffix.clone())?;
        let user = user.strip_suffix(&suffix).unwrap_or(&user).to_owned();
        sql.push_str("; ");
        sql.push_str(&crate::database::grant_if_role_exists(
            "CONNECT", database, &user,
        ));
    }
    let mut admin = Admin::open().await?;
    let revoked = admin.run(sql).await;
    admin.close().await;
    revoked
}

/// Before a provisioning run makes a tenant's roles on the default server: close the central
/// database to them, as `tenants:doctor` and `tenants:db-users` would, when the admin account
/// owns it and `PUBLIC` may connect. When another role owns it, it's left as it is (only its
/// owner can close it) and a warning names the statement; `tenants:doctor` reports it too.
async fn close_central_for_provisioning() -> laravel::Result<()> {
    if crate::servers::current().is_some() {
        // The central database is on the default server, not this one.
        return Ok(());
    }
    let Some(central) = central_connect().await? else {
        return Ok(());
    };
    if central.owned() {
        revoke_central_connect(&central).await?;
        tracing::warn!(
            target: "laravel_rust_tenancy",
            "closed the central database {} to tenant roles: {}; only the admin account and the \
             central connection's role were granted CONNECT back, so grant it to any other role \
             that needs it",
            central.database,
            central.statement()
        );
        Ok(())
    } else {
        tracing::warn!(
            target: "laravel_rust_tenancy",
            "tenant roles can connect to the central database {}: it's owned by `{}`, not the \
             admin account `{}`, so as `{}` or a superuser run: {}",
            central.database,
            central.owner,
            central.admin,
            central.owner,
            central.statement()
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "postgres")]
    use super::base64;
    use super::split_password_statements;
    #[cfg(feature = "postgres")]
    use super::{judge_connection, password_literal, redacted};

    /// Statements that set a password are sent apart from the rest, in order.
    /// Nothing a schema's tenant is checked or granted by looks past its schema.
    #[cfg(feature = "postgres")]
    #[test]
    fn questions_about_a_schema_stay_in_it() {
        for sql in [
            granted_schema!(),
            super::NOT_SYSTEM,
            super::DEFINERS,
            package_objects!(),
        ] {
            let asked = super::within(sql, "tenant_acme");
            assert!(asked.contains("tenant_acme"), "{asked}");
            assert!(
                !asked.contains("public") && !asked.contains("information_schema"),
                "{asked}"
            );
        }
    }

    #[test]
    fn password_statements_are_split_from_the_rest() {
        let (passwords, rest) = split_password_statements(
            "CREATE ROLE \"g\" NOLOGIN; CREATE ROLE \"g_1\" LOGIN PASSWORD 'abc'; \
             GRANT CONNECT ON DATABASE \"d\" TO \"g\"; ",
        );
        assert_eq!(passwords, "CREATE ROLE \"g_1\" LOGIN PASSWORD 'abc'; ");
        assert_eq!(
            rest,
            "CREATE ROLE \"g\" NOLOGIN; GRANT CONNECT ON DATABASE \"d\" TO \"g\"; "
        );
    }

    /// Plaintext passwords are sent only where nobody between can read them: loopback, a Unix
    /// socket, or TLS that verifies the server.
    #[cfg(feature = "postgres")]
    #[test]
    fn plaintext_passwords_need_a_verified_or_local_transport() {
        use laravel::config::database::{ConnectionConfig, Endpoint};
        let judged = |url: &str| judge_connection("pgsql", &ConnectionConfig::new(url));
        for allowed in [
            "postgres://u:p@127.0.0.1/app?sslmode=disable",
            "postgres://u:p@localhost/app?sslmode=prefer",
            "postgres://u:p@[::1]/app",
            "postgres://u:p@db.example.com/app?host=/tmp",
            "postgres://u:p@db.example.com/app?sslmode=verify-full",
            "postgresql://u:p@db.example.com/app?sslmode=verify-full&sslrootcert=/etc/ssl/cert.pem",
            "postgres://u:p@db.example.com/app?sslmode=disable&ssl-mode=verify-full",
        ] {
            judged(allowed).unwrap_or_else(|error| panic!("{allowed}: {error}"));
        }
        for refused in [
            "postgres://u:p@db.example.com/app",
            "postgres://u:p@db.example.com/app?sslmode=disable",
            "postgres://u:p@db.example.com/app?sslmode=prefer",
            "postgres://u:p@db.example.com/app?sslmode=require",
            "postgres://u:p@db.example.com/app?sslmode=verify-ca",
            // The last value wins, in the framework's reading as in this one.
            "postgres://u:p@db.example.com/app?sslmode=verify-full&sslmode=require",
            // A host parameter overrides the URL's host.
            "postgres://u:p@127.0.0.1/app?host=db.example.com",
        ] {
            let error = judged(refused).unwrap_err().to_string();
            assert!(error.contains("sslmode=verify-full"), "{refused}: {error}");
            assert!(error.contains("`pgsql`"), "{error}");
            assert!(error.contains("no override"), "{error}");
        }
        // What the framework would refuse to parse isn't judged safe.
        assert!(judged("postgres://u:p@db.example.com/app?sslmode=verify-fully").is_err());
        assert!(judged("mysql://u:p@127.0.0.1/app").is_err());
        // A write endpoint would connect somewhere else.
        let mut split = ConnectionConfig::new("postgres://u:p@127.0.0.1/app");
        split.write = Some(Endpoint::new("postgres://u:p@db.example.com/app"));
        assert!(judge_connection("pgsql", &split).is_err());
    }

    /// Scram mode sends a verifier, never the password; plaintext mode sends the password. A
    /// password that could close its quote is refused either way.
    #[cfg(feature = "postgres")]
    #[test]
    fn the_literal_is_a_verifier_or_the_password() {
        use crate::TenantUserPasswords;
        let password = "Abc123xyz789Abc123xyz789Abc123xy";
        let scram = password_literal(password, TenantUserPasswords::Scram).unwrap();
        assert!(scram.starts_with("SCRAM-SHA-256$4096:"), "{scram}");
        assert!(!scram.contains(password));
        assert_eq!(
            password_literal(password, TenantUserPasswords::Plaintext).unwrap(),
            password
        );
        for mode in [TenantUserPasswords::Scram, TenantUserPasswords::Plaintext] {
            let error = password_literal("x' ; DROP", mode).unwrap_err().to_string();
            assert!(!error.contains("DROP"), "{error}");
        }
    }

    /// Every secret is redacted from a server's message, and Neon's refusal names the setting.
    #[cfg(feature = "postgres")]
    #[test]
    fn server_messages_are_redacted_and_neons_refusal_names_the_setting() {
        let secrets = vec![
            "Secret1".to_owned(),
            "SCRAM-SHA-256$4096:abc".to_owned(),
            String::new(),
        ];
        let message = redacted(
            "CREATE ROLE x PASSWORD 'SCRAM-SHA-256$4096:abc' failed near Secret1 and Secret1",
            &secrets,
        );
        assert!(
            !message.contains("Secret1") && !message.contains("SCRAM-SHA-256$"),
            "{message}"
        );
        assert_eq!(message.matches("[redacted]").count(), 3, "{message}");
        assert!(!message.contains("tenant_user_passwords"));

        let neon = redacted(
            "Received HTTP code 400 from control plane: {\"error\":\"Neon only supports being \
             given plaintext passwords\"}",
            &secrets,
        );
        assert!(
            neon.contains("set `tenant_user_passwords = TenantUserPasswords::Plaintext`"),
            "{neon}"
        );
        assert!(neon.contains("sslmode=verify-full"), "{neon}");
        assert!(!neon.contains("  "), "{neon}");
    }
    use super::group_and_sibling;
    use super::{pins_pg_temp_last, split_identifiers};

    /// V7-1: the setting as `pg_proc.proconfig` stores it (after `search_path=`), split as the
    /// server splits it.
    #[test]
    fn a_search_path_pins_pg_temp_only_as_its_own_last_element() {
        for pinned in [
            "public, pg_temp",
            "public,pg_temp",
            "  public ,  pg_temp  ",
            "pg_temp",
            "public, PG_TEMP",
            "\"public\", \"pg_temp\"",
            "\"my, schema\", pg_temp",
            "\"$user\", public, pg_temp",
        ] {
            assert!(pins_pg_temp_last(pinned), "{pinned}");
        }
        for unpinned in [
            // One quoted element: a schema named `public, pg_temp`.
            "\"public, pg_temp\"",
            "public, \"x,pg_temp\"",
            "public",
            "pg_temp, public",
            "pg_temp, public, pg_temp",
            "public, pg_temp_3, pg_temp",
            "public, pg_temp, \"\"",
            "public, pg_temp_3",
            "public, \"pg_temp ",
            "public pg_temp",
            "public,, pg_temp",
            "",
            "\"\"",
            "\"PG_TEMP\"",
        ] {
            assert!(!pins_pg_temp_last(unpinned), "{unpinned}");
        }
    }

    #[test]
    fn identifiers_split_as_the_server_splits_them() {
        assert_eq!(
            split_identifiers(" A ,\"b \"\"c\"\"\" , d"),
            Some(vec!["a".to_owned(), "b \"c\"".to_owned(), "d".to_owned()])
        );
        assert_eq!(split_identifiers("  "), Some(Vec::new()));
        assert_eq!(split_identifiers("a,"), None);
        assert_eq!(split_identifiers("a b"), None);
    }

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

    /// The boot refusals, fed what the server would say: no old server or role needed.
    #[cfg(feature = "postgres")]
    #[test]
    fn boot_refuses_an_old_server_or_a_role_without_createrole() {
        use super::judge_server;
        let refused = |found: &str| {
            let error = judge_server(found).expect_err(found);
            assert!(
                error
                    .downcast_ref::<crate::TenancyError>()
                    .is_some_and(|error| matches!(
                        error,
                        crate::TenancyError::PostgresTenantRoles { .. }
                    )),
                "{error}"
            );
            error.to_string()
        };
        let old = refused("150008|15.8|app|yes|yes");
        assert!(
            old.contains("PostgreSQL 16 or later") && old.contains("15.8"),
            "{old}"
        );
        let older = refused("120022|12.22|app|yes|yes");
        assert!(older.contains("12.22"), "{older}");
        let no_createrole = refused("160004|16.4|app|no|yes");
        assert!(
            no_createrole.contains("CREATEROLE") && no_createrole.contains("`app`"),
            "{no_createrole}"
        );
        let no_createdb = refused("180001|18.1|app|yes|no");
        assert!(no_createdb.contains("CREATEDB"), "{no_createdb}");
        assert!(refused("").contains("couldn't be read"));
        judge_server("160000|16.0|app|yes|yes").unwrap();
        judge_server("180006|18.6|app|yes|yes").unwrap();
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
