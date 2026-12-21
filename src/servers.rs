//! Tenants on database servers of their own: a central registry of approved servers, which a
//! tenant names through [`Tenant::database_server`](crate::Tenant::database_server).
//!
//! # The registry
//!
//! `tenant_database_servers` ([`migrations`]) holds each approved server: its name, driver,
//! host and port, the **admin account** the package uses on it (its password encrypted with the
//! application key, as tenant account passwords are), the database the admin account connects
//! to, and the server fingerprints it accepts. `tenants:server-add`, `-list`, `-check`,
//! `-trust` and `-remove` manage it. Passwords come from a prompt or an environment variable,
//! never a command-line argument, and never appear in logs, events or errors.
//!
//! # How a tenant uses one
//!
//! A tenant whose `database_server()` returns a name is served, provisioned, migrated and
//! removed on that server. Every operation for it runs in a **server scope**: inside it, the
//! template connection's settings are pointed at the server (host, port, account, TLS), the
//! database managers and account statements use its admin account, and tenant connections log
//! in as the tenant's own account. A name the registry doesn't hold fails closed with
//! [`TenancyError::ServerNotApproved`].
//!
//! - **Runtime accounts are per tenant on every registered server**: PostgreSQL roles or MySQL
//!   users, made by the server's admin account, with credentials in `tenant_database_users`
//!   under the server's name. A server that can't hold them (PostgreSQL before 16, or an admin
//!   without `CREATEROLE`) is registered only with `--insecure-shared-admin-account`, which names the
//!   risk: its tenants connect as the admin account. `tenants:doctor` reports it on every run.
//! - **An admin account that is a superuser** is registered only with
//!   `--insecure-superuser-admin-account`. The admin account owns what tenant migrations create,
//!   so a routine, view or trigger a migration makes runs with its rights: a superuser's are the
//!   whole server's. On MySQL an account counts as one when it holds `SUPER`, `SYSTEM_USER`,
//!   `SET_ANY_DEFINER`, `SET_USER_ID` or `ALLOW_NONEXISTENT_DEFINER`, or a data privilege
//!   (`SELECT`, `INSERT`, `UPDATE`, `DELETE`, `CREATE`, `DROP`, `ALTER`, `EXECUTE`,
//!   `CREATE ROUTINE`, `ALTER ROUTINE`, `TRIGGER`, `FILE`) on `*.*`. `tenants:doctor` and
//!   `tenants:server-check` look again, and warn, on every run.
//! - **TLS** is required for a server that isn't on loopback (`sslmode=verify-full`,
//!   `ssl-mode=VERIFY_IDENTITY`), unless it was registered with `--insecure-plaintext`.
//! - **Fingerprints** (PostgreSQL's `system_identifier`, MySQL's `@@server_uuid`): checked when
//!   the server's admin connection is set up, when a tenant connection is registered, and again
//!   on [`readiness_revalidate_interval`](crate::TenancyConfig::readiness_revalidate_interval).
//!   A server whose fingerprint equals the central or template server's is always refused; one
//!   whose fingerprint isn't among those accepted is refused until `tenants:server-trust`.
//! - Per-tenant locks stay in the central lock table, and the text refusal of server-wide
//!   statements stays on, on every server.
//! - **Pending databases** are made on the default server only: a tenant on another server is
//!   provisioned as usual.
//! - **Moving a tenant between servers** isn't supported.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use laravel::config::database::{ConnectionConfig, Source};
use laravel::db::AssertSqlSafe;
use laravel::db::{Connection, Driver};

use crate::config::with_config;
use crate::{Mode, TenancyConfig, TenancyError};

/// The central table.
pub(crate) const TABLE: &str = "tenant_database_servers";

/// The longest server name.
pub(crate) const MAX_NAME: usize = 32;

/// The central `tenant_database_servers` table. Register it with
/// `Application::configure().with_migrations(..)`, beside
/// [`tenant_users::migrations`](crate::tenant_users::migrations), which holds the tenants'
/// accounts and the per-tenant locks.
#[must_use]
pub fn migrations() -> laravel::db::Migrations {
    registry_migrations()
}

laravel::db::migrations!(fn registry_migrations = "src/servers/migrations");

/// An approved server, as the registry holds it, with its admin password decrypted.
#[derive(Clone)]
pub(crate) struct Server {
    pub(crate) name: String,
    pub(crate) driver: Driver,
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) username: String,
    password: String,
    pub(crate) admin_database: String,
    pub(crate) fingerprints: Vec<String>,
    /// Registered with `--insecure-plaintext`: no TLS required off loopback.
    pub(crate) plaintext: bool,
    /// Registered with `--insecure-shared-admin-account`: tenants connect as the admin account.
    pub(crate) shared_account: bool,
}

impl std::fmt::Debug for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Server")
            .field("name", &self.name)
            .field("driver", &self.driver)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .finish_non_exhaustive()
    }
}

impl Server {
    /// Whether tenants on it have accounts of their own.
    pub(crate) const fn tenant_accounts(&self) -> bool {
        !self.shared_account
    }

    /// Whether TLS is required to reach it.
    pub(crate) fn requires_tls(&self) -> bool {
        !self.plaintext && !is_loopback(&self.host)
    }
}

fn refusal(reason: impl Into<String>) -> laravel::Error {
    TenancyError::DatabaseServers {
        reason: reason.into(),
    }
    .into_error()
}

/// Whether `host` is this machine: `localhost`, or a loopback address.
pub(crate) fn is_loopback(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

/// A server name: 1 to 32 lowercase letters, digits, `_` or `-`.
pub(crate) fn check_name(name: &str) -> laravel::Result<()> {
    if (1..=MAX_NAME).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
    {
        Ok(())
    } else {
        Err(refusal(format!(
            "a server name is 1 to {MAX_NAME} lowercase letters, digits, `_` or `-`"
        )))
    }
}

/// A host: letters, digits, `.`, `-`, `:` and brackets (for IPv6), lowercased, without a
/// trailing dot.
pub(crate) fn normalised_host(host: &str) -> laravel::Result<String> {
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty()
        || host.len() > 253
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-:[]".contains(&b))
    {
        return Err(refusal("the host must be a host name or an IP address"));
    }
    Ok(match host.parse::<std::net::IpAddr>() {
        Ok(address) => address.to_string(),
        Err(_) => host,
    })
}

// The server scope -------------------------------------------------------------------------------

tokio::task_local! {
    /// The server the work in this task is for: `None` for the default server.
    static SERVER: Option<Arc<Server>>;
}

/// The server the current work is for, or `None` for the default server (also outside any
/// server scope).
pub(crate) fn current() -> Option<Arc<Server>> {
    SERVER.try_with(Clone::clone).ok().flatten()
}

/// The current server's name, or `None` for the default server.
pub(crate) fn current_name() -> Option<String> {
    current().map(|server| server.name.clone())
}

/// Run `future` for the server `name` (`None`: the default server): load it from the registry
/// (checking its fingerprint when due) and set it as the current server.
///
/// # Errors
///
/// [`TenancyError::ServerNotApproved`] for a name the registry doesn't hold; refusals for a
/// server outside database-per-tenant mode, on SQLite, or of another driver than the template's;
/// [`TenancyError::ServerFingerprintMismatch`] when its fingerprint isn't accepted.
pub(crate) async fn scoped<F: Future>(name: Option<&str>, future: F) -> laravel::Result<F::Output> {
    let server = match name {
        None => None,
        Some(name) => Some(Box::pin(load(name)).await?),
    };
    Ok(SERVER.scope(server, future).await)
}

/// What the process knows of each server: the server, its admin connection's registered name,
/// and when its fingerprint was last checked.
struct Known {
    server: Arc<Server>,
    admin: String,
    checked: Instant,
}

static KNOWN: Mutex<Option<HashMap<String, Known>>> = Mutex::new(None);
static NEXT_ADMIN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn known<R>(f: impl FnOnce(&mut HashMap<String, Known>) -> R) -> R {
    let mut guard = KNOWN.lock().unwrap_or_else(PoisonError::into_inner);
    f(guard.get_or_insert_with(HashMap::new))
}

/// Forget what this process knows of `name`, closing its admin connection: after it was
/// trusted, changed or removed.
pub(crate) fn forget(name: &str) {
    if let Some(known) = known(|map| map.remove(name)) {
        let manager = laravel::db::manager();
        manager.disconnect(&known.admin);
        manager.remove_connection(&known.admin);
    }
}

/// `name` from the registry, its fingerprint checked when this process hasn't checked it within
/// the revalidation interval.
async fn load(name: &str) -> laravel::Result<Arc<Server>> {
    let config = with_config(Clone::clone)?;
    let registered = laravel::db::manager().connection_names();
    let fresh = known(|map| {
        map.get(name)
            .filter(|known| known.checked.elapsed() < config.readiness_revalidate_interval)
            // Registered in this application's connection manager, not only another's.
            .filter(|known| registered.contains(&known.admin))
            .map(|known| Arc::clone(&known.server))
    });
    if let Some(server) = fresh {
        return Ok(server);
    }
    check_settings(&config)?;
    let server = Arc::new(read(name).await?.ok_or_else(|| {
        TenancyError::ServerNotApproved {
            server: name.to_owned(),
        }
        .into_error()
    })?);
    let template = crate::driver::tenant_driver(&config)?;
    if server.driver != template {
        return Err(refusal(format!(
            "the server `{name}` is {}, but tenants are on {template}",
            server.driver
        )));
    }
    let fingerprint = fingerprint_of(&admin_config(&server, &config)?).await?;
    check_fingerprint(&server, &fingerprint).await?;
    // The admin connection, registered afresh with what the registry holds now.
    let admin = format!(
        "tenancy_server__{name}__{}",
        NEXT_ADMIN.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    laravel::db::manager().add_connection(&admin, admin_config(&server, &config)?);
    let previous = known(|map| {
        map.insert(
            name.to_owned(),
            Known {
                server: Arc::clone(&server),
                admin,
                checked: Instant::now(),
            },
        )
    });
    if let Some(previous) = previous {
        let manager = laravel::db::manager();
        manager.disconnect(&previous.admin);
        manager.remove_connection(&previous.admin);
    }
    Ok(server)
}

/// Fail unless servers can be used as configured: database-per-tenant mode, and a server driver.
pub(crate) fn check_settings(config: &TenancyConfig) -> laravel::Result<()> {
    if config.mode != Mode::Database {
        return Err(refusal(
            "they need database-per-tenant mode (`Mode::Database`)",
        ));
    }
    match crate::driver::tenant_driver(config)? {
        Driver::Sqlite => Err(refusal(
            "SQLite tenants have no database server; a tenant on SQLite can't name one",
        )),
        _ => Ok(()),
    }
}

/// The refusal for tenant `key`, whose database or account is on `was` (`None`: the default
/// server) while the tenant now names `now`. Moving a tenant between servers isn't supported.
pub(crate) fn moved(
    key: &crate::TenantKey,
    was: Option<&str>,
    now: Option<&str>,
) -> laravel::Error {
    let place = |server: Option<&str>| match server {
        Some(name) => format!("the server `{name}`"),
        None => "the default server".to_owned(),
    };
    refusal(format!(
        "tenant `{key}` is on {}, but the tenant names {}: moving a tenant between servers isn't \
         supported",
        place(was),
        place(now)
    ))
}

/// Fail unless a tenant's stored account (`stored`: the server its credentials row names, `None`
/// for the default) is on the current server.
pub(crate) fn check_account_server(
    key: &crate::TenantKey,
    stored: Option<&str>,
) -> laravel::Result<()> {
    let current = current_name();
    if stored == current.as_deref() {
        return Ok(());
    }
    Err(moved(key, stored, current.as_deref()))
}

// The registry -----------------------------------------------------------------------------------

fn central() -> laravel::Result<Connection> {
    let name = with_config(crate::driver::central_connection_name)?;
    Ok(laravel::db::connection(&name)?.outside_transaction())
}

/// `sql`, written with `?` placeholders, in `driver`'s.
fn sql(driver: Driver, sql: &str) -> AssertSqlSafe<String> {
    if driver != Driver::Postgres {
        return AssertSqlSafe(sql.to_owned());
    }
    let mut out = String::with_capacity(sql.len() + 8);
    let mut n = 0;
    for c in sql.chars() {
        if c == '?' {
            n += 1;
            out.push('$');
            out.push_str(&n.to_string());
        } else {
            out.push(c);
        }
    }
    AssertSqlSafe(out)
}

/// A missing central table, named, with what to do.
fn missing_table(error: laravel::Error) -> laravel::Error {
    let text = error.to_string();
    if text.contains(TABLE) || text.contains("no such table") || text.contains("doesn't exist") {
        refusal(format!(
            "the central table `{TABLE}` can't be used: register `servers::migrations()` and run \
             `migrate`"
        ))
    } else {
        error
    }
}

const COLUMNS: &str = "name, driver, host, port, username, password, admin_database, \
                       fingerprints, plaintext, shared_account";

fn parse_driver(driver: &str) -> laravel::Result<Driver> {
    match driver {
        "postgres" => Ok(Driver::Postgres),
        "mysql" => Ok(Driver::MySql),
        other => Err(refusal(format!(
            "a stored server driver, `{other}`, isn't one the package makes"
        ))),
    }
}

pub(crate) const fn driver_name(driver: Driver) -> &'static str {
    match driver {
        Driver::Postgres => "postgres",
        _ => "mysql",
    }
}

fn server_from(row: &laravel::db::Row) -> laravel::Result<Server> {
    let name: String = row.try_get("name")?;
    let encrypted: String = row.try_get("password")?;
    let password = laravel::crypt::decrypt_string(&encrypted).map_err(|error| {
        refusal(format!(
            "the server `{name}`'s admin password can't be decrypted: {error}"
        ))
    })?;
    Ok(Server {
        driver: parse_driver(&row.try_get::<String>("driver")?)?,
        host: row.try_get("host")?,
        port: u16::try_from(row.try_get::<i64>("port")?)
            .map_err(|_| refusal(format!("the server `{name}`'s port isn't one")))?,
        username: row.try_get("username")?,
        password,
        admin_database: row.try_get("admin_database")?,
        fingerprints: row
            .try_get::<String>("fingerprints")?
            .lines()
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect(),
        plaintext: row.try_get::<i64>("plaintext")? != 0,
        shared_account: row.try_get::<i64>("shared_account")? != 0,
        name,
    })
}

/// The server `name`, exactly, or `None`.
pub(crate) async fn read(name: &str) -> laravel::Result<Option<Server>> {
    check_name(name).map_err(|_| {
        TenancyError::ServerNotApproved {
            server: name.chars().take(64).collect(),
        }
        .into_error()
    })?;
    let central = central()?;
    let row = central
        .query(sql(
            central.driver(),
            &format!("SELECT {COLUMNS} FROM tenant_database_servers WHERE name = ?"),
        ))
        .bind(name)
        .select_one()
        .await
        .map_err(missing_table)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let server = server_from(&row)?;
    // Exactly this name's row, whatever the column's collation.
    Ok((server.name == name).then_some(server))
}

/// Every registered server, by name.
pub(crate) async fn all() -> laravel::Result<Vec<Server>> {
    let central = central()?;
    central
        .query(AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM tenant_database_servers ORDER BY name"
        )))
        .select()
        .await
        .map_err(missing_table)?
        .iter()
        .map(server_from)
        .collect()
}

/// Every registered server's name, for `tenants:doctor`: empty when the table doesn't exist.
pub(crate) async fn names_if_set_up() -> Vec<String> {
    match central() {
        Ok(central) => central
            .query("SELECT name FROM tenant_database_servers ORDER BY name")
            .select()
            .await
            .map_or_else(
                |_| Vec::new(),
                |rows| {
                    rows.iter()
                        .filter_map(|row| row.try_get::<String>("name").ok())
                        .collect()
                },
            ),
        Err(_) => Vec::new(),
    }
}

/// What `tenants:server-add` stores.
pub(crate) struct NewServer {
    pub(crate) name: String,
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) username: String,
    pub(crate) password: String,
    pub(crate) admin_database: Option<String>,
    pub(crate) plaintext: bool,
    pub(crate) shared_account: bool,
    /// `--insecure-superuser-admin-account`: accept an admin account that is a superuser.
    pub(crate) superuser: bool,
}

/// What `tenants:server-add` found, to say.
pub(crate) struct Added {
    pub(crate) fingerprint: String,
    pub(crate) warnings: Vec<String>,
}

/// What `tenants:server-add` refuses, and what it warns about, given what it found on `server`.
fn judge(
    server: &Server,
    inspected: &Inspected,
    accept_superuser: bool,
) -> laravel::Result<Vec<String>> {
    let mut warnings = Vec::new();
    if let Some(rights) = &inspected.superuser {
        if !accept_superuser {
            return Err(refusal(format!(
                "the admin account `{}` on the server `{}` {rights}. It owns what tenant \
                 migrations create, so a routine, view or trigger a migration makes runs with \
                 its rights, which reach the whole server. Register an account that can only \
                 create databases and accounts ({}), or pass `--insecure-superuser-admin-account` \
                 to accept that",
                server.username,
                server.name,
                if server.driver == Driver::Postgres {
                    "CREATEDB and CREATEROLE"
                } else {
                    "CREATE USER, and privileges on the tenant databases' names only"
                }
            )));
        }
        warnings.push(superuser_warning(server, rights));
    }
    if server.driver == Driver::Postgres && !inspected.holds_tenant_accounts {
        if !server.shared_account {
            return Err(refusal(format!(
                "the server `{}` can't hold a role per tenant ({}). Its tenants would connect as \
                 the admin account, which can manage the server: every tenant there could reach \
                 every other tenant's database. Upgrade it or grant the account CREATEROLE, or \
                 register it with `--insecure-shared-admin-account` to accept that",
                server.name, inspected.why_not
            )));
        }
        warnings.push(format!(
            "the server `{}` can't hold a role per tenant ({}): its tenants connect as the admin \
             account, which can manage the server",
            server.name, inspected.why_not
        ));
    } else if server.shared_account {
        warnings.push(format!(
            "the server `{}` is registered without tenant accounts: its tenants connect as the \
             admin account, which can manage the server",
            server.name
        ));
    }
    if server.plaintext && !is_loopback(&server.host) {
        warnings.push(format!(
            "the server `{}` is reached without TLS: its passwords and tenants' data cross the \
             network in clear text",
            server.name
        ));
    }
    Ok(warnings)
}

/// `tenants:server-add`: connect as the admin account, check the server, and record it.
pub(crate) async fn add(new: NewServer) -> laravel::Result<Added> {
    let config = with_config(Clone::clone)?;
    check_settings(&config)?;
    check_name(&new.name)?;
    let host = normalised_host(&new.host)?;
    let driver = crate::driver::tenant_driver(&config)?;
    if read(&new.name).await?.is_some() {
        return Err(refusal(format!(
            "the server `{}` is already registered",
            new.name
        )));
    }
    let server = Server {
        name: new.name.clone(),
        driver,
        host,
        port: new.port,
        username: new.username.clone(),
        password: new.password.clone(),
        admin_database: new.admin_database.clone().unwrap_or_else(|| {
            if driver == Driver::Postgres {
                "postgres"
            } else {
                "information_schema"
            }
            .to_owned()
        }),
        fingerprints: Vec::new(),
        plaintext: new.plaintext,
        shared_account: new.shared_account,
    };
    if server.username.is_empty() || server.username.len() > 128 {
        return Err(refusal("the admin user name must be 1 to 128 characters"));
    }
    refuse_plaintext_passwords(&server, &config)?;
    let admin_config = admin_config(&server, &config)?;
    let admin = laravel::db::manager().connect(admin_config)?;
    let inspected = Box::pin(inspect(&admin, driver)).await;
    admin.close().await;
    let inspected = inspected?;
    refuse_reference_fingerprint(&server.name, &inspected.fingerprint).await?;
    let warnings = judge(&server, &inspected, new.superuser)?;
    let central = central()?;
    let encrypted = laravel::crypt::encrypt_string(&server.password)?;
    central
        .query(sql(
            central.driver(),
            "INSERT INTO tenant_database_servers (name, driver, host, port, username, password, \
             admin_database, fingerprints, plaintext, shared_account, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, CURRENT_TIMESTAMP)",
        ))
        .bind(server.name.as_str())
        .bind(driver_name(driver))
        .bind(server.host.as_str())
        .bind(i64::from(server.port))
        .bind(server.username.as_str())
        .bind(encrypted)
        .bind(server.admin_database.as_str())
        .bind(inspected.fingerprint.as_str())
        .bind(i64::from(server.plaintext))
        .bind(i64::from(server.shared_account))
        .statement()
        .await
        .map_err(missing_table)?;
    forget(&server.name);
    Ok(Added {
        fingerprint: inspected.fingerprint,
        warnings,
    })
}

/// `tenants:server-trust`: accept the fingerprint `name` reports now, beside those accepted.
/// Returns it, and whether it was new.
pub(crate) async fn trust(name: &str) -> laravel::Result<(String, bool)> {
    let config = with_config(Clone::clone)?;
    check_settings(&config)?;
    let server = read(name).await?.ok_or_else(|| {
        TenancyError::ServerNotApproved {
            server: name.to_owned(),
        }
        .into_error()
    })?;
    let fingerprint = fingerprint_of(&admin_config(&server, &config)?).await?;
    refuse_reference_fingerprint(name, &fingerprint).await?;
    if server.fingerprints.contains(&fingerprint) {
        return Ok((fingerprint, false));
    }
    let mut fingerprints = server.fingerprints.clone();
    fingerprints.push(fingerprint.clone());
    let central = central()?;
    central
        .query(sql(
            central.driver(),
            "UPDATE tenant_database_servers SET fingerprints = ? WHERE name = ?",
        ))
        .bind(fingerprints.join("\n"))
        .bind(name)
        .statement()
        .await?;
    forget(name);
    Ok((fingerprint, true))
}

/// What `tenants:server-check` found on a reachable server with an accepted fingerprint.
pub(crate) struct Checked {
    pub(crate) fingerprint: String,
    /// What makes the admin account a superuser, if it is one: looked at on every check, since
    /// the account's rights can change after registration.
    pub(crate) superuser: Option<String>,
}

/// `tenants:server-check`: reach `server` as its admin account and say what's wrong, if
/// anything.
pub(crate) async fn check(server: &Server) -> Result<Checked, String> {
    let config = with_config(Clone::clone).map_err(|error| error.to_string())?;
    let admin_config = admin_config(server, &config).map_err(|error| error.to_string())?;
    let admin = laravel::db::manager()
        .connect(admin_config)
        .map_err(|error| format!("unreachable: {error}"))?;
    let read = async {
        let fingerprint = read_fingerprint(&admin)
            .await
            .map_err(|error| format!("unreachable: {error}"))?;
        check_fingerprint(server, &fingerprint)
            .await
            .map_err(|error| error.to_string())?;
        let superuser = superuser_rights(&admin, server.driver)
            .await
            .map_err(|error| format!("its admin account's rights couldn't be read: {error}"))?;
        Ok(Checked {
            fingerprint,
            superuser,
        })
    }
    .await;
    admin.close().await;
    read
}

/// `tenants:server-remove`: delete `name`'s row. The caller has checked no tenant uses it.
pub(crate) async fn remove(name: &str) -> laravel::Result<bool> {
    let central = central()?;
    let removed = central
        .query(sql(
            central.driver(),
            "DELETE FROM tenant_database_servers WHERE name = ?",
        ))
        .bind(name)
        .update()
        .await
        .map_err(missing_table)?;
    forget(name);
    Ok(removed > 0)
}

/// How many tenant accounts the credentials table records on `name`; `0` when the table doesn't
/// exist.
pub(crate) async fn accounts_on(name: &str) -> laravel::Result<i64> {
    let central = central()?;
    match central
        .query(sql(
            central.driver(),
            "SELECT COUNT(*) FROM tenant_database_users WHERE server = ?",
        ))
        .bind(name)
        .scalar::<i64>()
        .await
    {
        Ok(count) => Ok(count.unwrap_or_default()),
        Err(error) if error.to_string().contains("tenant_database_users") => Ok(0),
        Err(error) => Err(error),
    }
}

// Fingerprints -----------------------------------------------------------------------------------

/// What `tenants:server-add` learns of a server.
struct Inspected {
    fingerprint: String,
    holds_tenant_accounts: bool,
    why_not: String,
    /// What makes the admin account a superuser, if it is one.
    superuser: Option<String>,
}

/// MySQL privileges that reach past the tenant databases: held globally, they make an admin
/// account a superuser for [`superuser_rights`]. The first five let an account act as, or create
/// objects for, any other account; the rest, granted on `*.*`, reach every database.
pub(crate) const MYSQL_SERVER_WIDE: [&str; 17] = [
    "SUPER",
    "SYSTEM_USER",
    "SET_ANY_DEFINER",
    "SET_USER_ID",
    "ALLOW_NONEXISTENT_DEFINER",
    "SELECT",
    "INSERT",
    "UPDATE",
    "DELETE",
    "CREATE",
    "DROP",
    "ALTER",
    "EXECUTE",
    "CREATE ROUTINE",
    "ALTER ROUTINE",
    "TRIGGER",
    "FILE",
];

/// Whether the account `admin` logs in as is a superuser: on PostgreSQL `rolsuper`, on MySQL any
/// of [`MYSQL_SERVER_WIDE`] held globally. `Some` says what it holds, as the end of a sentence
/// about the account.
pub(crate) async fn superuser_rights(
    admin: &Connection,
    driver: Driver,
) -> laravel::Result<Option<String>> {
    if driver == Driver::Postgres {
        let found = admin
            .query(
                "SELECT CASE WHEN rolsuper THEN 'yes' ELSE 'no' END \
                 FROM pg_catalog.pg_roles WHERE rolname = current_user",
            )
            .scalar::<String>()
            .await?;
        return Ok((found.as_deref() == Some("yes")).then(|| "is a superuser".to_owned()));
    }
    // The current account's global privileges, dynamic ones included. Privileges that reach it
    // through a role aren't listed here.
    let found = admin
        .query(
            "SELECT COALESCE(GROUP_CONCAT(PRIVILEGE_TYPE ORDER BY PRIVILEGE_TYPE SEPARATOR '|'), '') \
             FROM information_schema.USER_PRIVILEGES WHERE GRANTEE = CONCAT(\
             QUOTE(SUBSTRING_INDEX(CURRENT_USER(), '@', 1)), '@', \
             QUOTE(SUBSTRING_INDEX(CURRENT_USER(), '@', -1)))",
        )
        .scalar::<String>()
        .await?
        .unwrap_or_default();
    let held: Vec<&str> = found
        .split('|')
        .filter(|privilege| MYSQL_SERVER_WIDE.contains(privilege))
        .collect();
    Ok((!held.is_empty()).then(|| {
        format!(
            "holds {} on the whole server, as a superuser does",
            held.join(", ")
        )
    }))
}

/// The warning for a registered server whose admin account is a superuser.
pub(crate) fn superuser_warning(server: &Server, rights: &str) -> String {
    format!(
        "the admin account `{}` on the server `{}` {rights}: it owns what tenant migrations \
         create, so a routine, view or trigger a migration makes there runs with rights over the \
         whole server",
        server.username, server.name
    )
}

async fn inspect(admin: &Connection, driver: Driver) -> laravel::Result<Inspected> {
    let fingerprint = read_fingerprint(admin).await?;
    let superuser = superuser_rights(admin, driver).await?;
    if driver != Driver::Postgres {
        return Ok(Inspected {
            fingerprint,
            holds_tenant_accounts: true,
            why_not: String::new(),
            superuser,
        });
    }
    let found = admin
        .query(
            "SELECT current_setting('server_version_num')::int::text || '|' || \
             CASE WHEN rolcreaterole OR rolsuper THEN 'yes' ELSE 'no' END \
             FROM pg_catalog.pg_roles WHERE rolname = current_user",
        )
        .scalar::<String>()
        .await?
        .unwrap_or_default();
    let mut parts = found.split('|');
    let version = parts
        .next()
        .and_then(|version| version.parse::<u32>().ok())
        .unwrap_or_default();
    let createrole = parts.next() == Some("yes");
    let why_not = if version < 160_000 {
        "it's older than PostgreSQL 16".to_owned()
    } else if !createrole {
        "the admin account hasn't CREATEROLE".to_owned()
    } else {
        String::new()
    };
    Ok(Inspected {
        fingerprint,
        holds_tenant_accounts: why_not.is_empty(),
        why_not,
        superuser,
    })
}

/// What `connection`'s server reports as its fingerprint.
pub(crate) async fn read_fingerprint(connection: &Connection) -> laravel::Result<String> {
    let sql = match connection.driver() {
        Driver::Postgres => "SELECT system_identifier::text FROM pg_catalog.pg_control_system()",
        _ => "SELECT @@server_uuid",
    };
    connection
        .query(sql)
        .scalar::<String>()
        .await?
        .filter(|fingerprint| !fingerprint.is_empty())
        .ok_or_else(|| refusal("the server reported no fingerprint"))
}

/// Connect with `config` on its own, read the fingerprint, and close.
async fn fingerprint_of(config: &ConnectionConfig) -> laravel::Result<String> {
    let connection = laravel::db::manager().connect(config.clone())?;
    let read = read_fingerprint(&connection).await;
    connection.close().await;
    read
}

/// The central and template servers' fingerprints, as their connections report them.
async fn reference_fingerprints() -> laravel::Result<Vec<(&'static str, String)>> {
    let (central, template) = with_config(|config| {
        (
            crate::driver::central_connection_name(config),
            config.template_connection.clone(),
        )
    })?;
    let mut found = Vec::new();
    for (what, name) in [("central", central), ("template", template)] {
        let connection = laravel::db::connection(&name)?.outside_transaction();
        if matches!(connection.driver(), Driver::Postgres | Driver::MySql) {
            found.push((what, read_fingerprint(&connection).await?));
        }
    }
    Ok(found)
}

/// Fail when `fingerprint` is the central or template server's.
async fn refuse_reference_fingerprint(name: &str, fingerprint: &str) -> laravel::Result<()> {
    for (what, reference) in reference_fingerprints().await? {
        if reference == fingerprint {
            return Err(TenancyError::ServerFingerprintMismatch {
                server: name.to_owned(),
                reason: format!(
                    "it is the {what} connection's server (fingerprint {fingerprint}): a tenant \
                     server must be another server"
                ),
            }
            .into_error());
        }
    }
    Ok(())
}

/// Fail unless `fingerprint` is one `server` accepts, and not the central or template server's.
pub(crate) async fn check_fingerprint(server: &Server, fingerprint: &str) -> laravel::Result<()> {
    refuse_reference_fingerprint(&server.name, fingerprint).await?;
    if !server
        .fingerprints
        .iter()
        .any(|accepted| accepted == fingerprint)
    {
        return Err(TenancyError::ServerFingerprintMismatch {
            server: server.name.clone(),
            reason: format!(
                "it reports the fingerprint {fingerprint}, which isn't one accepted for it. A \
                 MySQL failover or a PostgreSQL major upgrade changes it; if this is still the \
                 approved server, run `tenants:server-trust {}`",
                server.name
            ),
        }
        .into_error());
    }
    Ok(())
}

// Connection settings ----------------------------------------------------------------------------

/// The template connection's settings, pointed at the current server when there is one: host,
/// port, the admin account and TLS swapped, the driver and every other option kept. The database
/// is still the template's; callers swap it.
pub(crate) fn template_config(config: &TenancyConfig) -> laravel::Result<ConnectionConfig> {
    let template = laravel::db::manager()
        .configuration(&config.template_connection)
        .map_err(|_| {
            TenancyError::UnsupportedTemplate {
                connection: config.template_connection.clone(),
                reason: "it isn't defined".to_owned(),
            }
            .into_error()
        })?;
    match current() {
        None => Ok(template),
        Some(server) => pointed_at(template, &server, config),
    }
}

/// The admin connection's settings for `server`: the template's pointed at it, in its admin
/// database.
fn admin_config(server: &Server, config: &TenancyConfig) -> laravel::Result<ConnectionConfig> {
    let template = laravel::db::manager()
        .configuration(&config.template_connection)
        .map_err(|_| refusal("the template connection isn't defined"))?;
    let mut pointed = pointed_at(template, server, config)?;
    pointed.source = match pointed.source {
        Source::Url(url) => Source::Url(
            crate::connections::with_database(&url, &server.admin_database).map_err(refusal)?,
        ),
        #[cfg(feature = "postgres")]
        Source::Postgres(options) => Source::Postgres(options.database(&server.admin_database)),
        #[cfg(feature = "mysql")]
        Source::MySql(options) => Source::MySql(options.database(&server.admin_database)),
        other => other,
    };
    Ok(pointed)
}

/// The current server's admin connection, registered by [`scoped`]: for the database manager
/// and account statements on it. `None` on the default server.
#[cfg_attr(
    not(any(feature = "postgres", feature = "mysql")),
    allow(dead_code, reason = "servers hold PostgreSQL or MySQL tenants only")
)]
pub(crate) fn admin_connection() -> laravel::Result<Option<Connection>> {
    let Some(server) = current() else {
        return Ok(None);
    };
    let name =
        known(|map| map.get(&server.name).map(|known| known.admin.clone())).ok_or_else(|| {
            refusal(format!(
                "the server `{}` isn't set up in this process",
                server.name
            ))
        })?;
    Ok(Some(laravel::db::connection(&name)?.outside_transaction()))
}

/// Refuse a PostgreSQL server whose tenants have roles, reached without TLS off loopback
/// (`--insecure-plaintext`), while role passwords are sent as written
/// ([`TenantUserPasswords::Plaintext`](crate::TenantUserPasswords::Plaintext)). There is no
/// override.
pub(crate) fn refuse_plaintext_passwords(
    server: &Server,
    config: &TenancyConfig,
) -> laravel::Result<()> {
    if config.tenant_user_passwords == crate::TenantUserPasswords::Plaintext
        && server.driver == Driver::Postgres
        && server.tenant_accounts()
        && server.plaintext
        && !is_loopback(&server.host)
    {
        return Err(refusal(format!(
            "the server `{}` is reached without TLS (`--insecure-plaintext`), and \
             `tenant_user_passwords = TenantUserPasswords::Plaintext` would send its tenants' \
             role passwords across the network as written. Register it again with TLS (without \
             `--insecure-plaintext`), or use `TenantUserPasswords::Scram`",
            server.name
        )));
    }
    Ok(())
}

/// `template` with host, port, the admin account and TLS swapped for `server`'s. A password
/// provider on the template is dropped: it's for the template's own server and user, and the
/// framework would send its answer in place of the server's stored password, to another host.
fn pointed_at(
    mut template: ConnectionConfig,
    server: &Server,
    config: &TenancyConfig,
) -> laravel::Result<ConnectionConfig> {
    if template.read.is_some() || template.write.is_some() {
        return Err(refusal(format!(
            "the template connection `{}` has read or write endpoints, which aren't supported",
            config.template_connection
        )));
    }
    let tls = server.requires_tls();
    template.password_provider = None;
    template.source = match template.source {
        Source::Url(url) => Source::Url(url_pointed_at(&url, server, tls)?),
        #[cfg(feature = "postgres")]
        Source::Postgres(options) => {
            let options = options
                .host(&server.host)
                .port(server.port)
                .username(&server.username)
                .password(&server.password);
            Source::Postgres(if tls {
                let mut options = options;
                options.ssl_mode = laravel::config::database::SslMode::VerifyFull;
                options
            } else {
                options
            })
        }
        #[cfg(feature = "mysql")]
        Source::MySql(options) => {
            let options = options
                .host(&server.host)
                .port(server.port)
                .username(&server.username)
                .password(&server.password);
            Source::MySql(if tls {
                let mut options = options;
                options.ssl_mode = laravel::config::database::SslMode::VerifyFull;
                options
            } else {
                options
            })
        }
        _ => {
            return Err(refusal(
                "only URL and typed PostgreSQL or MySQL template sources can be pointed at a server",
            ));
        }
    };
    Ok(template)
}

/// `url` with host, port, user and password replaced, and with `tls` the strictest TLS mode
/// for its driver in place of any it had. Unix-socket parameters are dropped.
pub(crate) fn url_pointed_at(url: &str, server: &Server, tls: bool) -> laravel::Result<String> {
    let mut url = url::Url::parse(url).map_err(|_| refusal("the template URL can't be parsed"))?;
    let host = if server.host.contains(':') && !server.host.starts_with('[') {
        format!("[{}]", server.host)
    } else {
        server.host.clone()
    };
    url.set_host(Some(&host))
        .map_err(|_| refusal("the template URL can't carry the server's host"))?;
    url.set_port(Some(server.port))
        .map_err(|()| refusal("the template URL can't carry a port"))?;
    url.set_username(&server.username)
        .map_err(|()| refusal("the template URL can't carry a user"))?;
    url.set_password(Some(&crate::connections::percent_encoded(&server.password)))
        .map_err(|()| refusal("the template URL can't carry a password"))?;
    let postgres = matches!(url.scheme(), "postgres" | "postgresql");
    let tls_key = if postgres { "sslmode" } else { "ssl-mode" };
    let kept: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(key, _)| {
            let key = key.to_ascii_lowercase();
            !(key == "host"
                || key == "port"
                || key == "socket"
                || key == "user"
                || key == "password"
                || (tls && (key == "sslmode" || key == "ssl-mode")))
        })
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    {
        let mut pairs = url.query_pairs_mut();
        pairs.clear();
        for (key, value) in &kept {
            pairs.append_pair(key, value);
        }
        if tls {
            pairs.append_pair(
                tls_key,
                if postgres {
                    "verify-full"
                } else {
                    "VERIFY_IDENTITY"
                },
            );
        }
    }
    if url.query() == Some("") {
        url.set_query(None);
    }
    Ok(url.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(host: &str, plaintext: bool) -> Server {
        Server {
            name: "eu".into(),
            driver: Driver::Postgres,
            host: host.into(),
            port: 6543,
            username: "admin".into(),
            password: "p@ss/w%rd".into(),
            admin_database: "postgres".into(),
            fingerprints: Vec::new(),
            plaintext,
            shared_account: false,
        }
    }

    /// Plaintext role passwords are refused for a server reached without TLS off loopback.
    #[test]
    fn plaintext_role_passwords_need_tls_to_a_registered_server() {
        let plaintext = TenancyConfig {
            tenant_user_passwords: crate::TenantUserPasswords::Plaintext,
            ..TenancyConfig::default()
        };
        let accounts = server("db.example.com", true);
        let error = refuse_plaintext_passwords(&accounts, &plaintext)
            .unwrap_err()
            .to_string();
        assert!(error.contains("--insecure-plaintext"), "{error}");
        assert!(!error.contains("p@ss"), "{error}");
        refuse_plaintext_passwords(&server("db.example.com", false), &plaintext).unwrap();
        refuse_plaintext_passwords(&server("127.0.0.1", true), &plaintext).unwrap();
        refuse_plaintext_passwords(&accounts, &TenancyConfig::default()).unwrap();
    }

    /// A registered server logs in with its own stored password, never the template's password
    /// provider, which is for the template's server and user.
    #[test]
    fn a_registered_server_drops_the_templates_password_provider() {
        let mut template = ConnectionConfig::new("postgres://app@127.0.0.1:5432/tenants");
        template.password_provider = Some(laravel::config::database::PasswordProvider::new(
            |_request| async { Ok(String::from("token")) },
        ));
        let pointed = pointed_at(
            template,
            &server("db.example.com", false),
            &TenancyConfig::default(),
        )
        .unwrap();
        assert!(pointed.password_provider.is_none());
    }

    #[test]
    fn a_remote_server_is_reached_with_tls_verified() {
        let remote = server("db.example.com", false);
        assert!(remote.requires_tls());
        let url = url_pointed_at(
            "postgres://app:secret@127.0.0.1:5432/tenants?sslmode=disable&application_name=x",
            &remote,
            remote.requires_tls(),
        )
        .unwrap();
        assert!(url.starts_with("postgres://admin:p%40ss%2Fw%25rd@db.example.com:6543/tenants?"));
        assert!(url.contains("sslmode=verify-full"), "{url}");
        assert!(!url.contains("disable"), "{url}");
        assert!(url.contains("application_name=x"), "{url}");
    }

    /// The template's trusted CA (`sslrootcert`, `ssl-ca`) is kept: with `verify-full` and
    /// `VERIFY_IDENTITY`, Laravel Rust 0.3 and the client tools trust only it.
    #[test]
    fn the_templates_trusted_ca_is_kept() {
        let remote = server("db.example.com", false);
        for (template, kept, mode) in [
            (
                "postgres://app@127.0.0.1/t?sslmode=require&sslrootcert=%2Fetc%2Fdb%2Fca.pem",
                "sslrootcert=%2Fetc%2Fdb%2Fca.pem",
                "sslmode=verify-full",
            ),
            (
                "mysql://app@127.0.0.1/t?ssl-mode=REQUIRED&ssl-ca=%2Fetc%2Fdb%2Fca.pem",
                "ssl-ca=%2Fetc%2Fdb%2Fca.pem",
                "ssl-mode=VERIFY_IDENTITY",
            ),
        ] {
            let url = url_pointed_at(template, &remote, true).unwrap();
            assert!(url.contains(kept), "{url}");
            assert!(url.contains(mode), "{url}");
            assert!(
                !url.contains("require") && !url.contains("REQUIRED"),
                "{url}"
            );
        }
    }

    #[test]
    fn loopback_and_opted_out_servers_keep_the_templates_tls() {
        for (host, plaintext) in [
            ("127.0.0.1", false),
            ("localhost", false),
            ("::1", false),
            ("10.0.0.5", true),
        ] {
            let server = server(host, plaintext);
            assert!(!server.requires_tls(), "{host}");
            let url = url_pointed_at(
                "mysql://app@127.0.0.1:3306/t?ssl-mode=PREFERRED",
                &server,
                false,
            )
            .unwrap();
            assert!(url.contains("ssl-mode=PREFERRED"), "{url}");
        }
    }

    #[test]
    fn hosts_and_names_are_checked() {
        assert_eq!(
            normalised_host("DB.Example.COM.").unwrap(),
            "db.example.com"
        );
        assert!(normalised_host("db example").is_err());
        assert!(normalised_host("db/../x").is_err());
        assert!(check_name("eu-1").is_ok());
        assert!(check_name("EU").is_err());
        assert!(check_name("").is_err());
    }
}
