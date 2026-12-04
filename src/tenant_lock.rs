//! Per-tenant locks no tenant account can take: a row of the central
//! `tenant_database_user_locks` table, locked `FOR UPDATE` in a transaction on a connection of
//! its own.
//!
//! The per-tenant database accounts ([`tenant_users`](crate::tenant_users),
//! [`postgres_roles`](crate::postgres_roles)) take `roles:{key}` around creating, rotating,
//! discarding and dropping a tenant's account, and MySQL tenant migrations take
//! `migrate:{database}` when tenants have their own users. Tenant accounts hold no privilege on
//! the central database's tables, so none can hold or block these, unlike a PostgreSQL advisory
//! lock or a MySQL `GET_LOCK` name, which any session may take.
//!
//! Every wait ends at
//! [`migration_lock_timeout`](crate::TenancyConfig::migration_lock_timeout), and the error names
//! the session holding the lock when the server says which.

use std::time::Duration;

use laravel::db::AnyConnection;

use crate::TenantKey;
use crate::config::with_config;

/// The central lock table.
#[cfg(any(feature = "postgres", feature = "mysql"))]
pub(crate) const TABLE: &str = "tenant_database_user_locks";

/// The lock around `key`'s database account.
pub(crate) fn roles(key: &TenantKey) -> String {
    format!("roles:{key}")
}

/// The lock a claim from the pending pool and a deprovision of `key` both hold, so the two
/// never interleave.
pub(crate) fn claim(key: &TenantKey) -> String {
    format!("claim:{key}")
}

/// The lock around migrating `database`, where it's a central row.
pub(crate) fn migrate(database: &str) -> String {
    format!("migrate:{database}")
}

/// Why a lock wasn't taken.
pub(crate) enum LockError {
    /// It was still held at the timeout: `blocking` names who held it.
    #[cfg(any(feature = "postgres", feature = "mysql"))]
    TimedOut {
        /// The session holding it, as far as the server said.
        blocking: String,
        /// How long it waited.
        waited: Duration,
    },
    /// Anything else.
    Failed(laravel::Error),
}

impl LockError {
    /// As a [`laravel::Error`], with `what` naming the lock for a timeout.
    pub(crate) fn into_error(
        self,
        what: impl FnOnce(&str, Duration) -> laravel::Error,
    ) -> laravel::Error {
        #[cfg(not(any(feature = "postgres", feature = "mysql")))]
        let _ = what;
        match self {
            #[cfg(any(feature = "postgres", feature = "mysql"))]
            Self::TimedOut { blocking, waited } => what(&blocking, waited),
            Self::Failed(error) => error,
        }
    }
}

impl From<laravel::Error> for LockError {
    fn from(error: laravel::Error) -> Self {
        Self::Failed(error)
    }
}

#[cfg(any(feature = "postgres", feature = "mysql"))]
impl From<laravel::db::sqlx::Error> for LockError {
    fn from(error: laravel::db::sqlx::Error) -> Self {
        Self::Failed(error.into())
    }
}

/// The configured wait.
pub(crate) fn timeout() -> Duration {
    with_config(|config| config.migration_lock_timeout).unwrap_or(Duration::from_secs(30))
}

/// The text for a lock whose holder the server didn't name.
#[cfg(any(feature = "postgres", feature = "mysql"))]
pub(crate) const UNNAMED: &str = "a session the server didn't name";

/// Await `lock`. If it's still waiting at half of `timeout`, ask `probe` which session holds it,
/// and keep waiting. Returns the lock's result and what the probe said, if it ran.
#[cfg(any(feature = "postgres", feature = "mysql"))]
pub(crate) async fn naming<T, E, P>(
    lock: impl Future<Output = Result<T, E>>,
    timeout: Duration,
    probe: impl FnOnce() -> P,
) -> (Result<T, E>, Option<String>)
where
    P: Future<Output = String>,
{
    let mut lock = std::pin::pin!(lock);
    if let Ok(done) = tokio::time::timeout(timeout / 2, &mut lock).await {
        return (done, None);
    }
    let blocking = probe().await;
    (lock.await, Some(blocking))
}

/// The sessions blocking PostgreSQL backend `pid`, described, from a connection on the same
/// server; [`UNNAMED`] when there are none or they can't be read.
#[cfg(feature = "postgres")]
pub(crate) async fn postgres_blockers(
    probe: &mut laravel::db::sqlx::PgConnection,
    pid: i32,
) -> String {
    use laravel::db::sqlx::Row as _;
    let found = laravel::db::sqlx::query(
        "SELECT coalesce(string_agg(format('session %s (role `%s`, database %s%s)', b.pid, \
         coalesce(a.usename::text, '?'), coalesce(a.datname::text, '?'), \
         CASE WHEN coalesce(a.application_name, '') <> '' \
         THEN ', application ' || a.application_name ELSE '' END), '; ' ORDER BY b.pid), '') \
         FROM unnest(pg_catalog.pg_blocking_pids($1)) AS b(pid) \
         LEFT JOIN pg_catalog.pg_stat_activity a ON a.pid = b.pid",
    )
    .bind(pid)
    .persistent(false)
    .fetch_one(probe)
    .await;
    match found.and_then(|row| row.try_get::<String, _>(0)) {
        Ok(text) if !text.is_empty() => text,
        Ok(_) => UNNAMED.to_owned(),
        Err(error) => format!("{UNNAMED} ({error})"),
    }
}

/// The sessions blocking MySQL connection `id`, from `performance_schema`, which the account may
/// not be able to read; then [`UNNAMED`].
#[cfg(feature = "mysql")]
pub(crate) async fn mysql_blockers(
    probe: &mut laravel::db::sqlx::MySqlConnection,
    id: u64,
) -> String {
    use laravel::db::sqlx::Row as _;
    let found = laravel::db::sqlx::query(
        "SELECT COALESCE(GROUP_CONCAT(DISTINCT CONCAT('session ', t.PROCESSLIST_ID, ' (user `', \
         COALESCE(t.PROCESSLIST_USER, '?'), '`)') SEPARATOR '; '), '') \
         FROM performance_schema.data_lock_waits w \
         JOIN performance_schema.threads r ON r.THREAD_ID = w.REQUESTING_THREAD_ID \
         JOIN performance_schema.threads t ON t.THREAD_ID = w.BLOCKING_THREAD_ID \
         WHERE r.PROCESSLIST_ID = ?",
    )
    .bind(id)
    .persistent(false)
    .fetch_one(probe)
    .await;
    match found.and_then(|row| row.try_get::<String, _>(0)) {
        Ok(text) if !text.is_empty() => text,
        Ok(_) => UNNAMED.to_owned(),
        Err(error) => format!("{UNNAMED} ({error})"),
    }
}

/// A held central lock. Released by [`release`](Self::release), or when its connection closes.
pub(crate) struct CentralLock {
    connection: Held,
    name: String,
}

enum Held {
    #[cfg(feature = "postgres")]
    Postgres(laravel::db::sqlx::PgConnection),
    #[cfg(feature = "mysql")]
    MySql(laravel::db::sqlx::MySqlConnection),
}

/// The central connection.
fn central() -> laravel::Result<AnyConnection> {
    let name = with_config(crate::driver::central_connection_name)?;
    Ok(laravel::db::connection(&name)?.outside_transaction())
}

/// Whether `error` is the server saying the lock table doesn't exist: SQLSTATE `42P01`
/// (PostgreSQL) or `42S02` (MySQL), naming it. Not any error whose text holds its name, such as
/// one quoting a statement that uses it.
#[cfg(any(feature = "postgres", feature = "mysql"))]
fn is_missing_table(error: &laravel::Error) -> bool {
    error
        .downcast_ref::<laravel::db::sqlx::Error>()
        .and_then(laravel::db::sqlx::Error::as_database_error)
        .is_some_and(|database| {
            matches!(database.code().as_deref(), Some("42P01" | "42S02"))
                && database.message().contains(TABLE)
        })
}

/// What a missing lock table means; any other error as it is.
#[cfg(any(feature = "postgres", feature = "mysql"))]
fn missing_table(error: &laravel::Error) -> laravel::Error {
    let text = error.to_string();
    if is_missing_table(error) {
        laravel::Error::msg(format!(
            "the central table `{TABLE}` can't be used ({text}): 0.1.0-beta.7 adds it to \
             `tenant_users::migrations()`; run `migrate`"
        ))
    } else {
        laravel::Error::msg(text)
    }
}

/// With per-tenant database accounts on, fail unless the central lock table exists: an install
/// upgraded to 0.1.0-beta.7 that hasn't run `migrate` serves no tenant, and makes or drops no
/// tenant's database or account, rather than serve tenants while every account change fails, or
/// drop a tenant's database and then fail to drop its account. One query on the central
/// connection, run when a tenant connection is registered (a tenant's first request in a
/// process, and again only after its registration is replaced: evicted while idle, forgotten
/// after a failed check or a drop), never on the requests that reuse it or at revalidation; and
/// once before each provisioning or deprovisioning.
pub(crate) async fn require_table(config: &crate::TenancyConfig) -> laravel::Result<()> {
    let mysql = crate::provisioning::uses_mysql_users(config)?;
    let postgres = crate::postgres_roles::enabled(config);
    if !mysql && !postgres {
        return Ok(());
    }
    require_table_on(postgres).await
}

#[cfg(any(feature = "postgres", feature = "mysql"))]
async fn require_table_on(postgres: bool) -> laravel::Result<()> {
    let checked = central()?
        .query("SELECT COUNT(*) FROM tenant_database_user_locks WHERE 1 = 0")
        .scalar::<i64>()
        .await;
    let reason = match checked {
        Ok(_) => match missing_server_column().await {
            None => return Ok(()),
            Some(reason) => reason,
        },
        Err(error) => lock_table_reason(&error),
    };
    Err(if postgres {
        crate::TenancyError::PostgresTenantRoles { reason }
    } else {
        crate::TenancyError::MySqlTenantUsers { reason }
    }
    .into_error())
}

/// Why `tenant_database_users` can't be used as this release reads it, if it can't: 0.2.0-beta.3
/// reads its `server` column, which a migration in `tenant_users::migrations()` adds.
#[cfg(any(feature = "postgres", feature = "mysql"))]
async fn missing_server_column() -> Option<String> {
    let checked = central()
        .ok()?
        .query("SELECT server FROM tenant_database_users WHERE 1 = 0")
        .select()
        .await;
    let error = checked.err()?;
    let code = error
        .downcast_ref::<laravel::db::sqlx::Error>()
        .and_then(laravel::db::sqlx::Error::as_database_error)
        .and_then(|database| database.code().map(std::borrow::Cow::into_owned));
    Some(match code.as_deref() {
        // PostgreSQL's undefined_column, MySQL's ER_BAD_FIELD_ERROR.
        Some("42703" | "42S22") => format!(
            "the central table `tenant_database_users` has no `server` column ({error}): this \
             release reads it, and a migration in `tenant_users::migrations()` adds it, so run \
             `migrate`. Until then, tenants are refused, and no tenant's database or account is \
             made or dropped"
        ),
        _ => format!(
            "the central table `tenant_database_users` couldn't be read ({error}). If `migrate` \
             hasn't run since upgrading, run it: `tenant_users::migrations()` adds what this \
             release reads. Until then, tenants are refused, and no tenant's database or \
             account is made or dropped"
        ),
    })
}

/// What a failed check of the lock table means.
#[cfg(any(feature = "postgres", feature = "mysql"))]
fn lock_table_reason(error: &laravel::Error) -> String {
    if is_missing_table(error) {
        format!(
            "{}. Until it exists, tenants are refused, and no tenant's database or account is \
             made or dropped",
            missing_table(error)
        )
    } else {
        format!(
            "the central table `{TABLE}` couldn't be checked ({error}). Until it can be, tenants \
             are refused, and no tenant's database or account is made or dropped"
        )
    }
}

/// Without PostgreSQL or MySQL, per-tenant accounts can't be on.
#[cfg(not(any(feature = "postgres", feature = "mysql")))]
#[allow(
    clippy::unused_async,
    reason = "without PostgreSQL or MySQL there's no table to check"
)]
async fn require_table_on(_postgres: bool) -> laravel::Result<()> {
    Ok(())
}

/// Take the central lock `name`, waiting at most
/// [`migration_lock_timeout`](crate::TenancyConfig::migration_lock_timeout).
#[cfg_attr(
    not(any(feature = "postgres", feature = "mysql")),
    allow(
        clippy::unused_async,
        reason = "without PostgreSQL or MySQL there's no lock to take"
    )
)]
pub(crate) async fn acquire(name: String) -> Result<CentralLock, LockError> {
    let central = central()?;
    let timeout = timeout();
    match central.driver() {
        #[cfg(feature = "postgres")]
        laravel::db::Driver::Postgres => postgres::acquire(&central, name, timeout).await,
        #[cfg(feature = "mysql")]
        laravel::db::Driver::MySql => mysql::acquire(&central, name, timeout).await,
        other => {
            let _ = (name, timeout);
            Err(LockError::Failed(laravel::Error::msg(format!(
                "per-tenant locks need a PostgreSQL or MySQL central database, not {other}"
            ))))
        }
    }
}

impl CentralLock {
    /// Release the lock.
    pub(crate) async fn release(self) {
        self.end(&[]).await;
    }

    /// Fail unless the lock's session and transaction are still alive: for the MySQL migration
    /// lock with per-tenant users, which is a central lock.
    #[cfg(feature = "mysql")]
    pub(crate) async fn check(&mut self) -> laravel::Result<()> {
        use laravel::db::sqlx;
        match self.connection {
            #[cfg(feature = "postgres")]
            Held::Postgres(ref mut connection) => sqlx::query("SELECT 1")
                .persistent(false)
                .execute(connection)
                .await
                .map(|_| ())
                .map_err(Into::into),
            #[cfg(feature = "mysql")]
            Held::MySql(ref mut connection) => sqlx::query("SELECT 1")
                .persistent(false)
                .execute(connection)
                .await
                .map(|_| ())
                .map_err(Into::into),
        }
    }

    /// Delete the rows `also` names and this lock's own, then release it: the tenant is gone.
    /// Best effort: a row left behind is only a row.
    pub(crate) async fn release_forgetting(self, also: &[String]) {
        let mut names = also.to_vec();
        names.push(self.name.clone());
        self.end(&names).await;
    }

    #[cfg_attr(
        not(any(feature = "postgres", feature = "mysql")),
        allow(
            clippy::unused_async,
            reason = "without PostgreSQL or MySQL there's no lock to take"
        )
    )]
    async fn end(self, forget: &[String]) {
        #[cfg(any(feature = "postgres", feature = "mysql"))]
        use laravel::db::sqlx::{self, Connection as _};
        #[cfg(not(any(feature = "postgres", feature = "mysql")))]
        let _ = forget;
        match self.connection {
            #[cfg(feature = "postgres")]
            Held::Postgres(mut connection) => {
                if !forget.is_empty() {
                    let deleted =
                        sqlx::query("DELETE FROM tenant_database_user_locks WHERE name = ANY($1)")
                            .bind(forget.to_vec())
                            .persistent(false)
                            .execute(&mut connection)
                            .await;
                    if deleted.is_err() {
                        let _ = sqlx::raw_sql("ROLLBACK").execute(&mut connection).await;
                    }
                }
                let _ = sqlx::raw_sql("COMMIT").execute(&mut connection).await;
                let _ = connection.close().await;
            }
            #[cfg(feature = "mysql")]
            Held::MySql(mut connection) => {
                for name in forget {
                    let _ = sqlx::query("DELETE FROM tenant_database_user_locks WHERE name = ?")
                        .bind(name.clone())
                        .persistent(false)
                        .execute(&mut connection)
                        .await;
                }
                let _ = sqlx::raw_sql("COMMIT").execute(&mut connection).await;
                let _ = connection.close().await;
            }
        }
    }
}

#[cfg(feature = "postgres")]
mod postgres {
    use std::time::{Duration, Instant};

    use laravel::db::AnyConnection;
    use laravel::db::sqlx::{self, Connection as _, PgConnection, Postgres, Row as _};

    use super::{CentralLock, Held, LockError, missing_table, naming, postgres_blockers};

    pub(super) async fn acquire(
        central: &AnyConnection,
        name: String,
        timeout: Duration,
    ) -> Result<CentralLock, LockError> {
        let typed = central.typed::<Postgres>()?;
        let mut connection = typed.acquire().await?.detach();
        let pid: i32 = sqlx::query("SELECT pg_catalog.pg_backend_pid()")
            .persistent(false)
            .fetch_one(&mut connection)
            .await?
            .try_get(0)?;
        let deadline = Instant::now() + timeout;
        let (locked, blocking) =
            naming(lock(&mut connection, &name, deadline), timeout, || async {
                match typed.acquire().await {
                    Ok(mut probe) => postgres_blockers(&mut probe, pid).await,
                    Err(error) => format!("{} ({error})", super::UNNAMED),
                }
            })
            .await;
        match locked {
            Ok(()) => Ok(CentralLock {
                connection: Held::Postgres(connection),
                name,
            }),
            Err(error) => {
                let _ = connection.close().await;
                Err(match error {
                    Waited::TimedOut => LockError::TimedOut {
                        blocking: blocking.unwrap_or_else(|| super::UNNAMED.to_owned()),
                        waited: timeout,
                    },
                    Waited::Failed(error) => LockError::Failed(missing_table(&error)),
                })
            }
        }
    }

    pub(super) enum Waited {
        TimedOut,
        Failed(laravel::Error),
    }

    impl From<sqlx::Error> for Waited {
        fn from(error: sqlx::Error) -> Self {
            // 55P03: lock_not_available, what `lock_timeout` raises.
            if error
                .as_database_error()
                .and_then(sqlx::error::DatabaseError::code)
                .is_some_and(|code| code == "55P03")
            {
                Self::TimedOut
            } else {
                Self::Failed(error.into())
            }
        }
    }

    /// In a transaction: make the row if it's missing, then lock it. A row deleted by the
    /// holder (its tenant deprovisioned) is made again.
    async fn lock(
        connection: &mut PgConnection,
        name: &str,
        deadline: Instant,
    ) -> Result<(), Waited> {
        // The transaction sits idle while the change runs on other connections: a server
        // setting must not end it, and the lock with it.
        sqlx::raw_sql("BEGIN; SET LOCAL idle_in_transaction_session_timeout = 0")
            .execute(&mut *connection)
            .await?;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Waited::TimedOut);
            }
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "SET LOCAL lock_timeout = {}",
                left.as_millis().max(1)
            )))
            .execute(&mut *connection)
            .await?;
            sqlx::query(
                "INSERT INTO tenant_database_user_locks (name) VALUES ($1) \
                 ON CONFLICT (name) DO NOTHING",
            )
            .bind(name)
            .persistent(false)
            .execute(&mut *connection)
            .await?;
            let held = sqlx::query(
                "SELECT name FROM tenant_database_user_locks WHERE name = $1 FOR UPDATE",
            )
            .bind(name)
            .persistent(false)
            .fetch_optional(&mut *connection)
            .await?;
            if held.is_some() {
                return Ok(());
            }
        }
    }
}

#[cfg(feature = "mysql")]
mod mysql {
    use std::time::{Duration, Instant};

    use laravel::db::AnyConnection;
    use laravel::db::sqlx::{self, Connection as _, MySql, MySqlConnection, Row as _};

    use super::{CentralLock, Held, LockError, missing_table, mysql_blockers, naming};

    pub(super) async fn acquire(
        central: &AnyConnection,
        name: String,
        timeout: Duration,
    ) -> Result<CentralLock, LockError> {
        let typed = central.typed::<MySql>()?;
        let mut connection = typed.acquire().await?.detach();
        let id: u64 = sqlx::query("SELECT CONNECTION_ID()")
            .persistent(false)
            .fetch_one(&mut connection)
            .await?
            .try_get(0)?;
        let deadline = Instant::now() + timeout;
        let (locked, blocking) =
            naming(lock(&mut connection, &name, deadline), timeout, || async {
                match typed.acquire().await {
                    Ok(mut probe) => mysql_blockers(&mut probe, id).await,
                    Err(error) => format!("{} ({error})", super::UNNAMED),
                }
            })
            .await;
        match locked {
            Ok(()) => Ok(CentralLock {
                connection: Held::MySql(connection),
                name,
            }),
            Err(error) => {
                let _ = connection.close().await;
                Err(match error {
                    Waited::TimedOut => LockError::TimedOut {
                        blocking: blocking.unwrap_or_else(|| super::UNNAMED.to_owned()),
                        waited: timeout,
                    },
                    Waited::Failed(error) => LockError::Failed(missing_table(&error)),
                })
            }
        }
    }

    pub(super) enum Waited {
        TimedOut,
        Failed(laravel::Error),
    }

    impl From<sqlx::Error> for Waited {
        fn from(error: sqlx::Error) -> Self {
            if is_wait_timeout(&error) {
                Self::TimedOut
            } else {
                Self::Failed(error.into())
            }
        }
    }

    /// 1205, `ER_LOCK_WAIT_TIMEOUT`.
    pub(crate) fn is_wait_timeout(error: &sqlx::Error) -> bool {
        error
            .as_database_error()
            .and_then(|database| database.try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>())
            .is_some_and(|database| database.number() == 1205)
    }

    /// In a transaction: make the row if it's missing, then lock it, each statement waiting at
    /// most what's left (`innodb_lock_wait_timeout` counts whole seconds).
    async fn lock(
        connection: &mut MySqlConnection,
        name: &str,
        deadline: Instant,
    ) -> Result<(), Waited> {
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Waited::TimedOut);
            }
            let seconds = left.as_secs_f64().ceil().max(1.0);
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "SET SESSION innodb_lock_wait_timeout = {seconds:.0}"
            )))
            .execute(&mut *connection)
            .await?;
            sqlx::raw_sql("START TRANSACTION")
                .execute(&mut *connection)
                .await?;
            let attempt = async {
                sqlx::query("INSERT IGNORE INTO tenant_database_user_locks (name) VALUES (?)")
                    .bind(name)
                    .persistent(false)
                    .execute(&mut *connection)
                    .await?;
                sqlx::query("SELECT name FROM tenant_database_user_locks WHERE name = ? FOR UPDATE")
                    .bind(name)
                    .persistent(false)
                    .fetch_optional(&mut *connection)
                    .await
            }
            .await;
            match attempt {
                Ok(Some(_)) => return Ok(()),
                // Deleted by its holder after the insert was skipped: try again.
                Ok(None) => {
                    sqlx::raw_sql("ROLLBACK").execute(&mut *connection).await?;
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
}
