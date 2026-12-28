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

use laravel::db::Connection;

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

/// The lock around dropping `database`, where it's a central row: see
/// [`drop_lock`](crate::drop_lock).
#[cfg(any(feature = "postgres", feature = "mysql"))]
pub(crate) fn dropping(database: &str) -> String {
    format!("drop:{database}")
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
pub(crate) async fn postgres_blockers(probe: &Connection, pid: i32) -> String {
    let found = probe
        .query(
            "SELECT coalesce(string_agg(format('session %s (role `%s`, database %s%s)', b.pid, \
             coalesce(a.usename::text, '?'), coalesce(a.datname::text, '?'), \
             CASE WHEN coalesce(a.application_name, '') <> '' \
             THEN ', application ' || a.application_name ELSE '' END), '; ' ORDER BY b.pid), '') \
             FROM unnest(pg_catalog.pg_blocking_pids($1::integer)) AS b(pid) \
             LEFT JOIN pg_catalog.pg_stat_activity a ON a.pid = b.pid",
        )
        .bind(pid)
        .scalar::<String>()
        .await;
    match found {
        Ok(Some(text)) if !text.is_empty() => text,
        Ok(_) => UNNAMED.to_owned(),
        Err(error) => format!("{UNNAMED} ({})", crate::session::message(&error)),
    }
}

/// The sessions blocking MySQL connection `id`, from `performance_schema`, which the account may
/// not be able to read; then [`UNNAMED`].
#[cfg(feature = "mysql")]
pub(crate) async fn mysql_blockers(probe: &Connection, id: u64) -> String {
    let found = probe
        .query(
            "SELECT COALESCE(GROUP_CONCAT(DISTINCT CONCAT('session ', t.PROCESSLIST_ID, ' (user `', \
             COALESCE(t.PROCESSLIST_USER, '?'), '`)') SEPARATOR '; '), '') \
             FROM performance_schema.data_lock_waits w \
             JOIN performance_schema.threads r ON r.THREAD_ID = w.REQUESTING_THREAD_ID \
             JOIN performance_schema.threads t ON t.THREAD_ID = w.BLOCKING_THREAD_ID \
             WHERE r.PROCESSLIST_ID = ?",
        )
        .bind(id)
        .scalar::<String>()
        .await;
    match found {
        Ok(Some(text)) if !text.is_empty() => text,
        Ok(_) => UNNAMED.to_owned(),
        Err(error) => format!("{UNNAMED} ({})", crate::session::message(&error)),
    }
}

/// A second session to `session`'s server, to ask who holds a lock it waits for. Closed by the
/// caller.
#[cfg(any(feature = "postgres", feature = "mysql"))]
pub(crate) fn probe(session: &Connection) -> laravel::Result<Connection> {
    crate::session::dedicated(session.configuration().clone())
}

/// A held central lock: a transaction holding its row `FOR UPDATE`, on a session of its own (see
/// [`session`](crate::session)). Released by [`release`](Self::release), or when its connection
/// closes. Dropped without being released, the transaction rolls back and the lock goes.
pub(crate) struct CentralLock {
    #[cfg_attr(
        not(any(feature = "postgres", feature = "mysql")),
        allow(dead_code, reason = "never made without PostgreSQL or MySQL")
    )]
    connection: Connection,
    #[cfg_attr(
        not(any(feature = "postgres", feature = "mysql")),
        allow(dead_code, reason = "never made without PostgreSQL or MySQL")
    )]
    transaction: laravel::db::Transaction<'static>,
    name: String,
}

/// The central connection.
fn central() -> laravel::Result<Connection> {
    let name = with_config(crate::driver::central_connection_name)?;
    Ok(laravel::db::connection(&name)?.outside_transaction())
}

/// Whether `error` is the server saying the lock table doesn't exist: SQLSTATE `42P01`
/// (PostgreSQL) or `42S02` (MySQL), naming it. Not any error whose text holds its name, such as
/// one quoting a statement that uses it.
#[cfg(any(feature = "postgres", feature = "mysql"))]
fn is_missing_table(error: &laravel::Error) -> bool {
    crate::session::server_error(error).is_some_and(|server| {
        matches!(server.code.as_deref(), Some("42P01" | "42S02")) && server.message.contains(TABLE)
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
    Some(match crate::session::code(&error) {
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
        let _ = self.end(&[]).await;
    }

    /// The transaction that holds the lock: what's written in it is written only if the lock is
    /// still held when it's [committed](Self::commit_forgetting).
    pub(crate) fn transaction(&mut self) -> &mut laravel::db::Transaction<'static> {
        &mut self.transaction
    }

    /// [`release_forgetting`](Self::release_forgetting), failing when nothing was committed, or
    /// when that isn't known.
    pub(crate) async fn commit_forgetting(self, also: &[String]) -> laravel::Result<()> {
        let mut names = also.to_vec();
        names.push(self.name.clone());
        self.end(&names).await
    }

    /// Fail unless the lock's session and transaction are still alive. A transaction never moves
    /// to another session, so a lost one fails here.
    pub(crate) async fn check(&mut self) -> laravel::Result<()> {
        self.transaction
            .query("SELECT 1")
            .select_one()
            .await
            .map(drop)
    }

    /// Delete the rows `also` names and this lock's own, then release it: the tenant is gone.
    /// Best effort: a row left behind is only a row.
    pub(crate) async fn release_forgetting(self, also: &[String]) {
        let _ = self.commit_forgetting(also).await;
    }

    /// Delete the rows `forget` names, all or none, and commit, which releases the lock; then
    /// close the session.
    async fn end(self, forget: &[String]) -> laravel::Result<()> {
        let Self {
            connection,
            mut transaction,
            ..
        } = self;
        let delete = if transaction.driver() == laravel::db::Driver::Postgres {
            "DELETE FROM tenant_database_user_locks WHERE name = $1::text"
        } else {
            "DELETE FROM tenant_database_user_locks WHERE name = ?"
        };
        let mut deleted = Ok(());
        for name in forget {
            deleted = transaction
                .query(delete)
                .bind(name.clone())
                .statement()
                .await
                .map(drop);
            if deleted.is_err() {
                break;
            }
        }
        let ended = if deleted.is_ok() {
            transaction.commit().await
        } else {
            let _ = transaction.rollback().await;
            deleted
        };
        connection.close().await;
        ended
    }
}

#[cfg(feature = "postgres")]
mod postgres {
    use std::time::{Duration, Instant};

    use laravel::db::{AssertSqlSafe, Connection, Transaction};

    use super::{CentralLock, LockError, missing_table, naming, postgres_blockers, probe};

    pub(super) async fn acquire(
        central: &Connection,
        name: String,
        timeout: Duration,
    ) -> Result<CentralLock, LockError> {
        let connection = crate::session::dedicated(central.configuration().clone())?;
        let pid = match connection
            .query("SELECT pg_catalog.pg_backend_pid()")
            .scalar::<i32>()
            .await
        {
            Ok(pid) => pid.unwrap_or_default(),
            Err(error) => {
                connection.close().await;
                return Err(error.into());
            }
        };
        let deadline = Instant::now() + timeout;
        let (locked, blocking) = naming(lock(&connection, &name, deadline), timeout, || async {
            match probe(&connection) {
                Ok(probe) => {
                    let blocking = postgres_blockers(&probe, pid).await;
                    probe.close().await;
                    blocking
                }
                Err(error) => format!("{} ({error})", super::UNNAMED),
            }
        })
        .await;
        match locked {
            Ok(transaction) => Ok(CentralLock {
                connection,
                transaction,
                name,
            }),
            Err(error) => {
                connection.close().await;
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

    impl From<laravel::Error> for Waited {
        fn from(error: laravel::Error) -> Self {
            // 55P03: lock_not_available, what `lock_timeout` raises.
            if crate::session::code(&error) == Some("55P03") {
                Self::TimedOut
            } else {
                Self::Failed(error)
            }
        }
    }

    /// In a transaction: make the row if it's missing, then lock it. A row deleted by the
    /// holder (its tenant deprovisioned) is made again.
    async fn lock(
        connection: &Connection,
        name: &str,
        deadline: Instant,
    ) -> Result<Transaction<'static>, Waited> {
        let mut transaction = connection.begin().await?;
        match lock_in(&mut transaction, name, deadline).await {
            Ok(()) => Ok(transaction),
            Err(error) => {
                let _ = transaction.rollback().await;
                Err(error)
            }
        }
    }

    async fn lock_in(
        transaction: &mut Transaction<'static>,
        name: &str,
        deadline: Instant,
    ) -> Result<(), Waited> {
        // The transaction sits idle while the change runs on other connections: a server
        // setting must not end it, and the lock with it.
        transaction
            .query("SET LOCAL idle_in_transaction_session_timeout = 0")
            .unprepared()
            .await?;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Waited::TimedOut);
            }
            transaction
                .query(AssertSqlSafe(format!(
                    "SET LOCAL lock_timeout = {}",
                    left.as_millis().max(1)
                )))
                .unprepared()
                .await?;
            transaction
                .query(
                    "INSERT INTO tenant_database_user_locks (name) VALUES ($1::text) \
                     ON CONFLICT (name) DO NOTHING",
                )
                .bind(name.to_owned())
                .statement()
                .await?;
            let held = transaction
                .query(
                    "SELECT name FROM tenant_database_user_locks WHERE name = $1::text FOR UPDATE",
                )
                .bind(name.to_owned())
                .select_one()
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

    use laravel::db::{AssertSqlSafe, Connection, Transaction};

    use super::{CentralLock, LockError, missing_table, mysql_blockers, naming, probe};

    pub(super) async fn acquire(
        central: &Connection,
        name: String,
        timeout: Duration,
    ) -> Result<CentralLock, LockError> {
        let connection = crate::session::dedicated(central.configuration().clone())?;
        let id = match connection
            .query("SELECT CONNECTION_ID()")
            .scalar::<i64>()
            .await
        {
            Ok(id) => u64::try_from(id.unwrap_or_default()).unwrap_or_default(),
            Err(error) => {
                connection.close().await;
                return Err(error.into());
            }
        };
        let deadline = Instant::now() + timeout;
        let (locked, blocking) = naming(lock(&connection, &name, deadline), timeout, || async {
            match probe(&connection) {
                Ok(probe) => {
                    let blocking = mysql_blockers(&probe, id).await;
                    probe.close().await;
                    blocking
                }
                Err(error) => format!("{} ({error})", super::UNNAMED),
            }
        })
        .await;
        match locked {
            Ok(transaction) => Ok(CentralLock {
                connection,
                transaction,
                name,
            }),
            Err(error) => {
                connection.close().await;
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

    impl From<laravel::Error> for Waited {
        fn from(error: laravel::Error) -> Self {
            if is_wait_timeout(&error) {
                Self::TimedOut
            } else {
                Self::Failed(error)
            }
        }
    }

    /// 1205, `ER_LOCK_WAIT_TIMEOUT`.
    pub(crate) fn is_wait_timeout(error: &laravel::Error) -> bool {
        crate::session::mysql_errno(error) == Some(1205)
    }

    /// Make the row `name` if it's missing, waiting at most `seconds` for another process that is
    /// making it too.
    async fn make(connection: &Connection, name: &str, seconds: f64) -> Result<(), Waited> {
        // Read without a lock first: waiting to insert a row that's there would hold its gap.
        let found = connection
            .query("SELECT 1 FROM tenant_database_user_locks WHERE name = ?")
            .bind(name.to_owned())
            .select_one()
            .await?;
        if found.is_some() {
            return Ok(());
        }
        let mut transaction = connection.begin().await?;
        let made = async {
            transaction
                .query(AssertSqlSafe(format!(
                    "SET SESSION innodb_lock_wait_timeout = {seconds:.0}"
                )))
                .unprepared()
                .await?;
            transaction
                .query("INSERT IGNORE INTO tenant_database_user_locks (name) VALUES (?)")
                .bind(name.to_owned())
                .statement()
                .await
        }
        .await;
        match made {
            Ok(_) => Ok(transaction.commit().await?),
            Err(error) => {
                let _ = transaction.rollback().await;
                Err(error.into())
            }
        }
    }

    /// Make the row if it's missing, in a transaction of its own, then lock it in another, each
    /// waiting at most what's left (`innodb_lock_wait_timeout` counts whole seconds).
    ///
    /// Not in one transaction: an insert that finds its row there locks the gap before it too, and
    /// until the lock's release no other tenant could make a row in that gap. A locking read of a
    /// row that exists locks that row only.
    async fn lock(
        connection: &Connection,
        name: &str,
        deadline: Instant,
    ) -> Result<Transaction<'static>, Waited> {
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Waited::TimedOut);
            }
            let seconds = left.as_secs_f64().ceil().max(1.0);
            make(connection, name, seconds).await?;
            let mut transaction = connection.begin().await?;
            let attempt = async {
                // In the transaction, which stays on its session. Before it, a connection lost in
                // between would leave the wait at the server's own timeout.
                transaction
                    .query(AssertSqlSafe(format!(
                        "SET SESSION innodb_lock_wait_timeout = {seconds:.0}"
                    )))
                    .unprepared()
                    .await?;
                transaction
                    .query("SELECT name FROM tenant_database_user_locks WHERE name = ? FOR UPDATE")
                    .bind(name.to_owned())
                    .select_one()
                    .await
            }
            .await;
            match attempt {
                Ok(Some(_)) => return Ok(transaction),
                // Deleted by its holder after it was seen: try again.
                Ok(None) => {
                    transaction.rollback().await?;
                }
                Err(error) => {
                    let _ = transaction.rollback().await;
                    return Err(error.into());
                }
            }
        }
    }
}
