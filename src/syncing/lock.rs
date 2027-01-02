//! The lock around one copy of a synced row: a resource, a global id and a tenant.
//!
//! Writing a copy is two steps in two databases, so no transaction covers it: the central row is
//! read, and the copy written. Without a lock a push that read the row before it changed could
//! write last and undo a newer one, or bring back a copy that was detached meanwhile. So whoever
//! writes or deletes a copy holds its lock, and reads the central row and the copy's record once
//! it has it.
//!
//! It's held for one copy at a time, so a slow tenant holds up nobody else's copies:
//!
//! - **PostgreSQL and MySQL**: `pg_advisory_lock` or `GET_LOCK`, on a session of its own to the
//!   central database, which every copy of one push shares. The name is a digest under `APP_KEY`.
//!   A tenant whose own SQL can see it (on PostgreSQL, one with a schema in the central database)
//!   could take it, and then the copy isn't written and the push says so: nothing is written
//!   without the lock.
//! - **SQLite**: a file beside the central database, there only while it's held, or for a database
//!   in memory, which no other process has, a name kept in this one.

use laravel::db::{Connection, Driver};

use crate::TenantKey;
use crate::config::with_config;

/// Takes the locks of the copies one call writes, one at a time.
pub(super) struct CopyLocks {
    /// On PostgreSQL and MySQL the session that holds them; the central connection on SQLite.
    connection: Connection,
}

impl CopyLocks {
    /// Nothing connects until the first lock is taken.
    pub(super) fn open() -> laravel::Result<Self> {
        let name = with_config(crate::driver::central_connection_name)?;
        let central = laravel::db::connection(&name)?.outside_transaction();
        #[cfg(any(feature = "postgres", feature = "mysql"))]
        if central.driver() != Driver::Sqlite {
            return Ok(Self {
                connection: crate::session::dedicated(central.configuration().clone())?,
            });
        }
        Ok(Self {
            connection: central,
        })
    }

    /// Take the lock on the tenant `key`'s copy of `resource`'s row `global_id`, waiting at most
    /// [`migration_lock_timeout`](crate::TenancyConfig::migration_lock_timeout).
    pub(super) async fn take(
        &self,
        resource: &str,
        global_id: &str,
        key: &TenantKey,
    ) -> laravel::Result<CopyLock<'_>> {
        let copy = format!("tenant `{key}`'s copy of `{resource}` `{global_id}`");
        let digest = digest(resource, global_id, key);
        let held = match self.connection.driver() {
            #[cfg(feature = "postgres")]
            Driver::Postgres => {
                let mut bytes = [0; 8];
                bytes.copy_from_slice(&digest[..8]);
                let id = i64::from_be_bytes(bytes);
                let taken = crate::migrations::lock::postgres_take(&self.connection, Some(id));
                if let Err(held) = taken.await? {
                    return Err(busy(&copy, &held.blocking, held.waited));
                }
                Held::Postgres(id)
            }
            #[cfg(feature = "mysql")]
            Driver::MySql => {
                let name = format!("'tenancy_sync:{}'", hex(&digest[..20]));
                let taken = crate::migrations::lock::mysql_take(&self.connection, &name);
                if let Err(held) = taken.await? {
                    return Err(busy(&copy, &held.blocking, held.waited));
                }
                Held::MySql(name)
            }
            #[cfg(feature = "sqlite")]
            Driver::Sqlite => sqlite::take(&self.connection, &hex(&digest[..20]), &copy).await?,
            other => {
                return Err(laravel::Error::msg(format!(
                    "resource syncing has no lock on {other}"
                )));
            }
        };
        Ok(CopyLock {
            #[cfg(any(feature = "postgres", feature = "mysql"))]
            connection: &self.connection,
            copy,
            held,
            locks: std::marker::PhantomData,
        })
    }

    /// Close the session, when it's the locks' own.
    pub(super) async fn close(self) {
        if self.connection.driver() != Driver::Sqlite {
            self.connection.close().await;
        }
    }
}

/// How a lock is held.
enum Held {
    #[cfg(feature = "postgres")]
    Postgres(i64),
    #[cfg(feature = "mysql")]
    MySql(String),
    #[cfg(feature = "sqlite")]
    File(#[allow(dead_code, reason = "held until it's dropped")] crate::drop_lock::LockFile),
    #[cfg(feature = "sqlite")]
    Memory(#[allow(dead_code, reason = "held until it's dropped")] sqlite::InProcess),
}

/// A held lock. [`release`](Self::release) it: on PostgreSQL and MySQL one that's only dropped
/// stays until its [`CopyLocks`] goes.
pub(super) struct CopyLock<'a> {
    #[cfg(any(feature = "postgres", feature = "mysql"))]
    connection: &'a Connection,
    copy: String,
    held: Held,
    locks: std::marker::PhantomData<&'a CopyLocks>,
}

impl CopyLock<'_> {
    /// Whether the lock is still held, or why not: its session may have been lost since.
    #[cfg_attr(
        not(any(feature = "postgres", feature = "mysql")),
        allow(
            clippy::unused_async,
            clippy::unused_async_trait_impl,
            reason = "a file's lock isn't lost"
        )
    )]
    async fn held(&self) -> Result<(), String> {
        match &self.held {
            #[cfg(feature = "postgres")]
            Held::Postgres(id) => {
                crate::migrations::lock::postgres_held(self.connection, *id).await
            }
            #[cfg(feature = "mysql")]
            Held::MySql(name) => crate::migrations::lock::mysql_held(self.connection, name).await,
            #[cfg(feature = "sqlite")]
            Held::File(_) | Held::Memory(_) => Ok(()),
        }
    }

    /// Fail unless the lock is still held, before the copy is changed.
    pub(super) async fn check(&self) -> laravel::Result<()> {
        self.held().await.map_err(|why| {
            laravel::Error::msg(format!(
                "the lock on {} was lost ({why}), so it wasn't changed; run it again",
                self.copy
            ))
        })
    }

    /// Fail unless the lock was still held once the copy was changed: without it, another process
    /// may have written a newer one in between.
    pub(super) async fn check_after(&self) -> laravel::Result<()> {
        self.held().await.map_err(|why| {
            laravel::Error::msg(format!(
                "the lock on {} was lost while it was written ({why}), so it may be out of date; \
                 run it again",
                self.copy
            ))
        })
    }

    /// Let the lock go. Best effort: closing its session does it too.
    #[cfg_attr(
        not(any(feature = "postgres", feature = "mysql")),
        allow(
            clippy::unused_async,
            clippy::unused_async_trait_impl,
            reason = "a file's lock goes with the file"
        )
    )]
    pub(super) async fn release(self) {
        #[cfg(any(feature = "postgres", feature = "mysql"))]
        {
            let sql = match &self.held {
                #[cfg(feature = "postgres")]
                Held::Postgres(id) => format!("SELECT pg_catalog.pg_advisory_unlock({id})"),
                #[cfg(feature = "mysql")]
                Held::MySql(name) => format!("SELECT RELEASE_LOCK({name})"),
                #[cfg(feature = "sqlite")]
                Held::File(_) | Held::Memory(_) => return,
            };
            let _ = crate::session::rows_once(self.connection, sql).await;
        }
    }
}

fn busy(copy: &str, blocking: &str, waited: std::time::Duration) -> laravel::Error {
    laravel::Error::msg(format!(
        "another process is writing {copy} (held by {blocking}); it wasn't done within \
         {waited:?}, so the copy wasn't changed"
    ))
}

/// What names a copy's lock. Neither a resource's name nor a global id holds a control character,
/// so the parts can't run into each other.
fn digest(resource: &str, global_id: &str, key: &TenantKey) -> [u8; 32] {
    use sha2::Digest as _;
    let secret = laravel::config().app.key.clone().unwrap_or_default();
    let mut hash = sha2::Sha256::new();
    for part in [secret.as_str(), resource, global_id, key.as_str()] {
        hash.update(part.as_bytes());
        hash.update([0]);
    }
    hash.finalize().into()
}

#[cfg(any(feature = "mysql", feature = "sqlite"))]
fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

#[cfg(feature = "sqlite")]
mod sqlite {
    use std::collections::BTreeSet;
    use std::path::PathBuf;
    use std::sync::{Mutex, PoisonError};
    use std::time::{Duration, Instant};

    use laravel::db::Connection;

    use super::Held;
    use crate::drop_lock::LockFile;

    /// The locks this process holds for databases in memory.
    static HELD: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

    /// A name in [`HELD`], until it's dropped.
    pub(super) struct InProcess(String);

    impl Drop for InProcess {
        fn drop(&mut self) {
            HELD.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.0);
        }
    }

    /// The central database's file, or `None` when it's in memory.
    async fn file(central: &Connection) -> laravel::Result<Option<PathBuf>> {
        let file = central
            .query("SELECT file FROM pragma_database_list WHERE name = 'main'")
            .scalar::<Option<String>>()
            .await?
            .flatten();
        Ok(file.filter(|file| !file.is_empty()).map(PathBuf::from))
    }

    pub(super) async fn take(
        central: &Connection,
        name: &str,
        copy: &str,
    ) -> laravel::Result<Held> {
        let path = file(central).await?.map(|file| {
            let mut path = file.into_os_string();
            path.push(format!("-sync-{name}"));
            PathBuf::from(path)
        });
        let timeout = crate::tenant_lock::timeout();
        let deadline = Instant::now() + timeout;
        loop {
            let taken = match &path {
                Some(path) => LockFile::take(path)
                    .map_err(|error| {
                        laravel::Error::msg(format!("the lock file {}: {error}", path.display()))
                    })?
                    .map(Held::File),
                None => HELD
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(name.to_owned())
                    .then(|| Held::Memory(InProcess(name.to_owned()))),
            };
            if let Some(held) = taken {
                return Ok(held);
            }
            if Instant::now() >= deadline {
                return Err(super::busy(copy, "SQLite doesn't say which", timeout));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}
