//! Connections of the package's own: one physical session each, from a database manager the
//! application never sees, and helpers for reading the database's errors.
//!
//! The package's admin statements (roles, accounts, passwords, grants) and its lock sessions run
//! here rather than on the application's connections:
//!
//! - **No listener or hook sees them.** Laravel Rust's query listeners (`db::listen`) and
//!   `before_executing` guards belong to a database manager, and this manager has none. A role
//!   statement holds a password or a SCRAM verifier in its text, which a listener would receive
//!   whole. The framework's `db_query` tracing span does carry the statement, with every literal
//!   replaced by `?` (or left out when it can't be parsed), so a password never reaches it.
//! - **One session.** The pool holds one connection, opened on first use and never closed for
//!   being idle or old, so session state (`SET`, a session lock) stays. If the connection is
//!   lost the pool opens another: what depends on the session checks it (see the migration lock),
//!   and what must be one transaction runs in a [`Transaction`](laravel::db::Transaction), which
//!   pins its connection and fails rather than move. A check can't help a `DROP DATABASE`, which
//!   can't be in a transaction: the session can be lost between the two. That one runs on a
//!   [`Sealed`] session, which nothing replaces.
//! - **No statement cache.** `statement_cache_capacity` is 0, so nothing is prepared under a
//!   name and kept: the framework's retry of a statement whose cached plan went stale (PostgreSQL
//!   `0A000`, `26000`) applies only to cached statements, and on MySQL no prepared statement is
//!   executed again (see `tenant_users`).
//!
//! A statement can still run twice. After a lost connection the framework sends it once more, on
//! a new session, unless it's in a transaction, and the first may have run with only its reply
//! lost. Most of the package's statements don't mind (`GRANT`, `DROP … IF EXISTS`, `SET x = y`).
//! The ones that do run in a transaction, or go through [`send`], [`rows_once`] or
//! [`drop_database`], which never let a repeat pass unnoticed. `tests/lost_lifecycle.rs` loses the reply of every statement in turn.
//!
//! Close a connection with [`Connection::close`](laravel::db::Connection::close) when done.

use laravel::config::database::{ConnectionConfig, Source};
use laravel::db::{Connection, DatabaseError, DatabaseManager, ServerError};

/// A connection of its own to what `config` describes: one session, outside every pool of the
/// application, with no listener, no hook and no statement cache.
///
/// # Errors
///
/// When the configuration's driver isn't enabled, or its URL can't be read.
pub(crate) fn dedicated(mut config: ConnectionConfig) -> laravel::Result<Connection> {
    config.max_connections = 1;
    config.idle_timeout = None;
    config.max_lifetime = None;
    // Reads go where writes go: a reader endpoint is another session.
    config.read = None;
    config.sticky = false;
    config.source = without_statement_cache(config.source)?;
    if let Some(write) = config.write.as_mut() {
        // Writer hosts are tried in random order, a pool each: one, so it stays one session.
        write.hosts.truncate(1);
        for host in &mut write.hosts {
            if let laravel::config::database::Host::Url(url) = host {
                *url = url_without_statement_cache(url)?;
            }
        }
    }
    // Relative SQLite paths resolve as the application's manager resolves them. The package
    // passes absolute ones; outside the application (a unit test) there is no base path.
    let base_path = laravel::context::Context::current().map_or_else(Default::default, |_| {
        laravel::config().app.base_path.clone()
    });
    let manager = DatabaseManager::new(&laravel::config::database::Database::default(), base_path);
    manager.connect(config)
}

/// A [`dedicated`] connection that can be kept to the session it has. The pool opens another one
/// in place of a session it finds closed, before it sends the next statement, and nothing tells.
#[cfg(any(feature = "postgres", feature = "mysql"))]
pub(crate) struct Sealed {
    connection: Connection,
    sealed: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(any(feature = "postgres", feature = "mysql"))]
impl Sealed {
    /// A session to what `config` describes, not sealed yet.
    pub(crate) fn open(mut config: ConnectionConfig) -> laravel::Result<Self> {
        use std::sync::atomic::{AtomicBool, Ordering};

        let sealed = std::sync::Arc::new(AtomicBool::new(false));
        // The pool asks its password provider before every login, so that's where it's stopped.
        let configured = config.password_provider.take();
        let password = login_password(&config).unwrap_or_default();
        let shut = std::sync::Arc::clone(&sealed);
        let config = config.password_provider(move |request| {
            let shut = shut.load(Ordering::SeqCst);
            let asked = configured.as_ref().map(|theirs| theirs.password(request));
            let password = password.clone();
            async move {
                if shut {
                    return Err(laravel::Error::msg(
                        "the session was lost, and no other may take its place",
                    ));
                }
                match asked {
                    Some(asked) => asked.await,
                    None => Ok(password),
                }
            }
        });
        Ok(Self {
            connection: dedicated(config)?,
            sealed,
        })
    }

    /// From now on, fail rather than open another session. Whether the one there now is the one
    /// that was meant is for the caller to look at, after this.
    pub(crate) fn seal(&self) {
        self.sealed.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

#[cfg(any(feature = "postgres", feature = "mysql"))]
impl std::ops::Deref for Sealed {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        &self.connection
    }
}

/// The password `config` logs in with, when it has one: its writer host's, if that has a URL of
/// its own, or its source's.
#[cfg(any(feature = "postgres", feature = "mysql"))]
fn login_password(config: &ConnectionConfig) -> Option<String> {
    let of_url = |url: &str| {
        let parsed = url::Url::parse(url).ok()?;
        let named = parsed
            .query_pairs()
            .filter(|(key, _)| key == "password")
            .last()
            .map(|(_, value)| value.into_owned());
        named.or_else(|| parsed.password().map(crate::connections::url_decode))
    };
    if let Some(write) = &config.write
        && let Some(laravel::config::database::Host::Url(url)) = write.hosts.first()
    {
        return of_url(url);
    }
    match &config.source {
        Source::Url(url) => of_url(url),
        #[cfg(feature = "postgres")]
        Source::Postgres(options) => options.password.clone(),
        #[cfg(feature = "mysql")]
        Source::MySql(options) | Source::MariaDb(options) => options.password.clone(),
        _ => None,
    }
}

/// How [`sqlite_file`] opens a file.
#[cfg(feature = "sqlite")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SqliteOpen {
    /// Read-only; the file must exist.
    ReadOnly,
    /// Read and write, in WAL mode; the file must exist.
    Wal,
    /// Read and write, in WAL mode, creating the file if it's missing.
    #[cfg_attr(not(test), allow(dead_code))]
    CreateWal,
}

/// A [`dedicated`] connection to the SQLite file at `path`.
#[cfg(feature = "sqlite")]
pub(crate) fn sqlite_file(path: &std::path::Path, open: SqliteOpen) -> laravel::Result<Connection> {
    use laravel::config::database::{SqliteJournalMode, SqliteOptions};
    let mut options = SqliteOptions::new().filename(path);
    options.in_memory = false;
    options.read_only = open == SqliteOpen::ReadOnly;
    options.create_if_missing = open == SqliteOpen::CreateWal;
    options.journal_mode = (open != SqliteOpen::ReadOnly).then_some(SqliteJournalMode::Wal);
    dedicated(ConnectionConfig::sqlite(options))
}

/// A writer lock on an SQLite file: a transaction that has written to `table` in it, held on a
/// [`dedicated`] connection until [`release`](Self::release). Dropped without being released,
/// the transaction rolls back and the connection closes, which releases the lock.
#[cfg(feature = "sqlite")]
pub(crate) struct SqliteFileLock {
    connection: Connection,
    transaction: laravel::db::Transaction<'static>,
}

#[cfg(feature = "sqlite")]
impl SqliteFileLock {
    /// Take the lock on the file at `path` (made if missing), writing `write` (statements that
    /// make and write the lock table) in a transaction. Another connection writing the file
    /// makes SQLite wait its busy timeout; this waits on until `deadline`, then returns `None`.
    pub(crate) async fn acquire(
        path: &std::path::Path,
        write: &[&'static str],
        deadline: std::time::Instant,
    ) -> laravel::Result<Option<Self>> {
        let connection = sqlite_file(path, SqliteOpen::CreateWal)?;
        loop {
            let attempt = async {
                let mut transaction = connection.begin().await?;
                for statement in write {
                    if let Err(error) = transaction.query(*statement).unprepared().await {
                        let _ = transaction.rollback().await;
                        return Err(error);
                    }
                }
                Ok(transaction)
            }
            .await;
            match attempt {
                Ok(transaction) => {
                    return Ok(Some(Self {
                        connection,
                        transaction,
                    }));
                }
                Err(error) if is_sqlite_busy(&error) && std::time::Instant::now() < deadline => {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                Err(error) => {
                    connection.close().await;
                    return if is_sqlite_busy(&error) {
                        Ok(None)
                    } else {
                        Err(error)
                    };
                }
            }
        }
    }

    /// Roll the transaction back and close the connection, which releases the lock.
    pub(crate) async fn release(self) -> laravel::Result<()> {
        let rolled_back = self.transaction.rollback().await;
        // Closing releases the file lock even if the rollback failed.
        self.connection.close().await;
        rolled_back
    }
}

/// Whether `error` is SQLite's `SQLITE_BUSY` or `SQLITE_LOCKED` (any extended code of either).
#[cfg(feature = "sqlite")]
pub(crate) fn is_sqlite_busy(error: &laravel::Error) -> bool {
    code(error)
        .and_then(|code| code.parse::<u32>().ok())
        .is_some_and(|code| matches!(code & 0xff, 5 | 6))
}

/// `source` with the statement cache off.
fn without_statement_cache(source: Source) -> laravel::Result<Source> {
    Ok(match source {
        Source::Url(url) => Source::Url(url_without_statement_cache(&url)?),
        #[cfg(feature = "postgres")]
        Source::Postgres(mut options) => {
            options.statement_cache_capacity = 0;
            Source::Postgres(options)
        }
        #[cfg(feature = "mysql")]
        Source::MySql(mut options) => {
            options.statement_cache_capacity = 0;
            Source::MySql(options)
        }
        other => other,
    })
}

/// A PostgreSQL or MySQL `url` with `statement_cache_capacity=0`, replacing any value it gave;
/// any other URL as it is.
fn url_without_statement_cache(url: &str) -> laravel::Result<String> {
    let networked = ["postgres:", "postgresql:", "mysql:", "mariadb:"]
        .iter()
        .any(|scheme| url.starts_with(scheme));
    if !networked {
        return Ok(url.to_owned());
    }
    let mut parsed =
        url::Url::parse(url).map_err(|_| laravel::Error::msg("a database URL can't be parsed"))?;
    let kept: Vec<(String, String)> = parsed
        .query_pairs()
        .filter(|(key, _)| {
            !matches!(
                key.as_ref(),
                "statement_cache_capacity" | "statement-cache-capacity"
            )
        })
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    parsed
        .query_pairs_mut()
        .clear()
        .extend_pairs(kept)
        .append_pair("statement_cache_capacity", "0");
    Ok(parsed.into())
}

/// Run `sql`, one statement without parameters, exactly once, and return its rows: after a lost
/// connection it isn't sent again, unlike every other query outside a transaction. Laravel Rust
/// doesn't repeat a cursor, since it may have returned rows already.
#[cfg(any(feature = "postgres", feature = "mysql"))]
pub(crate) async fn rows_once(
    connection: &Connection,
    sql: String,
) -> laravel::Result<Vec<laravel::db::Row>> {
    use futures_util::TryStreamExt as _;
    connection
        .query(laravel::db::AssertSqlSafe(sql))
        .use_write_connection()
        .cursor()
        .try_collect()
        .await
}

/// Run `sql`, the `DROP DATABASE` of `database`, exactly once. After a lost connection `exists`
/// says whether it ran. It's never sent again: once the first has run, another process may make
/// the tenant's database anew, and the second would delete that one.
#[cfg(any(feature = "postgres", feature = "mysql"))]
pub(crate) async fn drop_database(
    admin: &Connection,
    database: &str,
    sql: String,
    exists: impl Future<Output = laravel::Result<bool>>,
) -> laravel::Result<()> {
    let error = match rows_once(admin, sql).await {
        Err(error) if laravel::db::is_lost_connection(&error) => error,
        dropped => return dropped.map(drop),
    };
    // The other pooled connections were probably lost with it.
    admin.disconnect();
    if exists.await? {
        return Err(error.context(format!(
            "the connection was lost while the database {database} was dropped, and it exists: \
             it wasn't dropped, or it was made again since"
        )));
    }
    Ok(())
}

/// Run `sql`, one statement without parameters that can't be in a transaction (`CREATE
/// DATABASE`). After a lost connection it's sent once more, as the framework does, but the
/// returned flag says so: "it already exists" is then no proof that something else made it.
#[cfg(any(feature = "postgres", feature = "mysql"))]
pub(crate) async fn send(connection: &Connection, sql: String) -> (laravel::Result<()>, bool) {
    match rows_once(connection, sql.clone()).await {
        Err(error) if laravel::db::is_lost_connection(&error) => {
            // The other pooled connections were probably lost with it.
            connection.disconnect();
            let again = connection
                .query(laravel::db::AssertSqlSafe(sql))
                .unprepared()
                .await;
            (again.map(drop), true)
        }
        sent => (sent.map(drop), false),
    }
}

/// The database server's error behind `error`, if the server answered with one.
pub(crate) fn server_error(error: &laravel::Error) -> Option<&ServerError> {
    error
        .downcast_ref::<DatabaseError>()
        .and_then(DatabaseError::as_server_error)
}

/// The server's code for `error`: PostgreSQL's SQLSTATE, SQLite's extended result code, or
/// MySQL's SQLSTATE. `None` when the server didn't answer.
pub(crate) fn code(error: &laravel::Error) -> Option<&str> {
    server_error(error).and_then(|server| server.code.as_deref())
}

/// MySQL's error number for `error`, such as 1396.
#[cfg_attr(not(feature = "mysql"), allow(dead_code))]
pub(crate) fn mysql_errno(error: &laravel::Error) -> Option<u16> {
    server_error(error).and_then(|server| server.mysql_errno)
}

/// The server's message for `error` without the statement Laravel adds to it, or the error's
/// own text when the server didn't answer. A failed query's error names its SQL; a statement
/// that may hold a secret is reported with this instead.
#[cfg_attr(not(any(feature = "postgres", feature = "mysql")), allow(dead_code))]
pub(crate) fn message(error: &laravel::Error) -> String {
    match server_error(error) {
        Some(server) => server.message.clone(),
        None => match error.downcast_ref::<DatabaseError>() {
            Some(database) => database.to_string(),
            None => error.to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(feature = "postgres", feature = "mysql"))]
    #[test]
    fn the_password_is_the_one_the_framework_logs_in_with() {
        let password = |url: &str| login_password(&ConnectionConfig::new(url));
        assert_eq!(password("postgres://a@h/db"), None);
        assert_eq!(password("postgres://a:p%40ss@h/db").unwrap(), "p@ss");
        assert_eq!(password("postgres://a:x@h/db?password=y").unwrap(), "y");
        assert_eq!(password("mysql://a:p%25+s@h/db").unwrap(), "p%+s");
    }

    #[test]
    fn the_statement_cache_is_switched_off_in_urls() {
        assert_eq!(
            url_without_statement_cache("postgres://a@h/db?sslmode=verify-full").unwrap(),
            "postgres://a@h/db?sslmode=verify-full&statement_cache_capacity=0"
        );
        assert_eq!(
            url_without_statement_cache("mysql://a@h/db?statement-cache-capacity=50").unwrap(),
            "mysql://a@h/db?statement_cache_capacity=0"
        );
        assert_eq!(
            url_without_statement_cache("sqlite:///tmp/x.sqlite").unwrap(),
            "sqlite:///tmp/x.sqlite"
        );
    }
}
