//! The lock around dropping a tenant's database, held from the check that the database may go
//! until its `DROP DATABASE` is done.
//!
//! `DROP DATABASE` names a database, not the one that was checked: whichever has the name when
//! the server runs it goes. Another process that finishes the drop meanwhile and makes the
//! tenant's database anew would lose the new one. So everything that drops a tenant's database
//! holds this lock: a deprovision, `tenants:migrate-fresh`, `tenants:restore` (from its first
//! check to its end), a failed provisioning run's clean-up and a claim from the pending pool. So
//! does whatever makes one, until it has its marker.
//!
//! A lock can be lost while it's held, and nobody says so. So the statements that make, drop or
//! rename the database are sent on its session, and after it was taken again
//! ([`keep`](DropLock::keep)) each step looks at whose the tenant is now before it goes on.
//!
//! Where the lock lives:
//!
//! - **PostgreSQL and MySQL**: `pg_advisory_lock` or `GET_LOCK`, on the session that also sends
//!   the `DROP DATABASE`. It needs no table, and a statement that reaches the server after its
//!   client has given up still runs in the session that holds the lock, so nobody else gets the
//!   lock before that statement has run or gone. The session is [`Sealed`]: when it's lost, what
//!   was going to run on it fails, and never runs on another one without the lock.
//! - **With per-tenant accounts** first the row `drop:{database}` of the central lock table (see
//!   [`tenant_lock`](crate::tenant_lock)), since any account may take a named lock and keep it.
//!   What remains is a `DROP DATABASE` that arrives after its process has lost the row. On MySQL
//!   the named lock keeps the next process waiting for it: its name is an HMAC under `APP_KEY`,
//!   which no tenant can work out, and only privileged accounts are shown it. PostgreSQL shows
//!   every role the locks that are held, so there the session is marked instead, by its
//!   `application_name`, and the next process waits until the admin account has no session with
//!   that mark. A tenant can copy the mark, but not to a session of the admin account's.
//! - **SQLite**: a lock on a file of the database's own in the tenants' directory, there only while
//!   it's held: see [`LockFile`].
//!
//! Lock order: a claim's lock, then this, then the tenant's `roles:{key}` and migration locks.

#[cfg(any(feature = "postgres", feature = "mysql"))]
use std::time::Duration;

#[cfg(any(feature = "postgres", feature = "mysql"))]
use laravel::db::Connection;

use crate::TenancyConfig;
use crate::database::AnyDatabaseManager;
#[cfg(any(feature = "postgres", feature = "mysql"))]
use crate::session::Sealed;

/// How often [`DropLock::during`] looks at the lock, which keeps its idle session from being
/// closed by whatever is between it and the server.
#[cfg(any(feature = "postgres", feature = "mysql"))]
const HEARTBEAT: Duration = Duration::from_secs(30);

/// A held drop lock. Released by [`release`](Self::release), or when its connection closes.
pub(crate) struct DropLock {
    database: String,
    held: Held,
    /// Whether it was lost since it was taken, and taken again.
    lost: bool,
}

/// The tenant a restore puts a database back for.
#[derive(Clone, Copy)]
pub(crate) struct Wanted<'a> {
    pub(crate) tenants: &'a crate::Tenants,
    /// As its row was when the lock was first taken.
    pub(crate) entry: &'a crate::TenantEntry,
}

impl Wanted<'_> {
    /// Fail unless the tenant is still the one the restore began with. While the lock was lost
    /// another process may have removed it for good, or removed it and made it anew, and its old
    /// data must not come back. Its row's identity says so: a removal clears it, and a new database
    /// has a new one. A tenant type that stores none can't show it, so then a `lost` lock is
    /// reason enough.
    async fn still(self, lost: bool) -> laravel::Result<()> {
        let was = self.entry.database_identity();
        let now = self.tenants.find(self.entry.key()).await?;
        let same = now.is_some_and(|now| {
            now.database_identity() == was && now.placement() == self.entry.placement()
        });
        if same && (was.is_tracked() || !lost) {
            return Ok(());
        }
        Err(laravel::Error::msg(format!(
            "this restore lost its lock, and {} meanwhile, so the backup wasn't put in place",
            if same {
                format!(
                    "whether tenant `{}` was removed can't be told, since it stores no database \
                     identity,",
                    self.entry.key()
                )
            } else {
                format!("tenant `{}` was removed or made again", self.entry.key())
            }
        )))
    }
}

enum Held {
    /// A named lock of `session`'s, or its mark, and with per-tenant accounts a row of the
    /// central lock table.
    #[cfg(any(feature = "postgres", feature = "mysql"))]
    Session {
        session: Sealed,
        name: Name,
        row: Option<Box<crate::tenant_lock::CentralLock>>,
    },
    /// A lock on a file.
    #[cfg(feature = "sqlite")]
    File(LockFile),
    /// Released to be taken again, which failed.
    Nothing,
}

/// The marker a database must still have when it's dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Shown {
    /// The identity it was checked to have.
    pub(crate) identity: Option<String>,
    /// Whether its marker was set to `dropping`, or `failed`, first.
    pub(crate) dropping: bool,
}

impl DropLock {
    /// Take the lock on the tenant database `database`, on `manager`'s server, waiting at most
    /// [`migration_lock_timeout`](TenancyConfig::migration_lock_timeout).
    ///
    /// The future's type is erased: provisioning awaits it deep inside futures that applications
    /// spawn, and the compiler follows their types only so far (`recursion_limit`).
    pub(crate) fn take<'a>(
        config: &'a TenancyConfig,
        manager: &'a AnyDatabaseManager,
        database: &'a str,
    ) -> std::pin::Pin<Box<dyn Future<Output = laravel::Result<Self>> + Send + 'a>> {
        Box::pin(Self::take_now(config, manager, database))
    }

    async fn take_now(
        config: &TenancyConfig,
        manager: &AnyDatabaseManager,
        database: &str,
    ) -> laravel::Result<Self> {
        let held = match manager {
            #[cfg(feature = "postgres")]
            AnyDatabaseManager::Postgres(postgres) => {
                let accounts = crate::postgres_roles::enabled(config);
                session_lock(postgres.admin(), database, accounts).await?
            }
            #[cfg(feature = "mysql")]
            AnyDatabaseManager::MySql(mysql) => {
                let accounts = crate::provisioning::uses_mysql_users(config)?;
                session_lock(mysql.admin(), database, accounts).await?
            }
            #[cfg(feature = "sqlite")]
            AnyDatabaseManager::Sqlite(sqlite) => file(sqlite.directory(), database).await?,
        };
        #[cfg(not(any(feature = "postgres", feature = "mysql")))]
        let _ = config;
        Ok(Self {
            database: database.to_owned(),
            held,
            lost: false,
        })
    }

    /// Whether the lock is still held.
    pub(crate) async fn is_held(&mut self) -> bool {
        self.check().await.is_ok()
    }

    /// Fail unless the lock is still held, by the session that took it.
    #[cfg_attr(
        not(any(feature = "postgres", feature = "mysql")),
        allow(
            clippy::unused_async,
            clippy::unused_async_trait_impl,
            reason = "a lock on a file is held as long as the file is open"
        )
    )]
    pub(crate) async fn check(&mut self) -> laravel::Result<()> {
        let held: Result<(), String> = match &mut self.held {
            #[cfg(any(feature = "postgres", feature = "mysql"))]
            Held::Session { session, name, row } => {
                let row = match row {
                    Some(row) => row.check().await.map_err(|error| error.to_string()),
                    None => Ok(()),
                };
                match row {
                    Ok(()) => name.held_by(session).await,
                    lost => lost,
                }
            }
            #[cfg(feature = "sqlite")]
            Held::File(_) => Ok(()),
            Held::Nothing => Err("it couldn't be taken again".to_owned()),
        };
        held.map_err(|why| {
            laravel::Error::msg(format!(
                "the lock on dropping the database `{}` was lost ({why}), so another process may \
                 be dropping, restoring or making it too, and this one didn't go on",
                self.database
            ))
        })
    }

    /// The lock is still held, or is taken again: a session lost with nothing dropped or made
    /// since. What another process did in between, the caller's next steps must show.
    pub(crate) async fn keep(
        &mut self,
        config: &TenancyConfig,
        manager: &AnyDatabaseManager,
    ) -> laravel::Result<()> {
        if self.check().await.is_ok() {
            return Ok(());
        }
        // What's left of the old one goes first: only its row may have been lost, and then its
        // session would make the new one wait for ever.
        std::mem::replace(&mut self.held, Held::Nothing)
            .release()
            .await;
        self.lost = true;
        self.held = Self::take(config, manager, &self.database).await?.held;
        Ok(())
    }

    /// [`keep`](Self::keep), for a restore after its drop: and the tenant is still `wanted`.
    pub(crate) async fn keep_for(
        &mut self,
        config: &TenancyConfig,
        manager: &AnyDatabaseManager,
        wanted: Wanted<'_>,
    ) -> laravel::Result<()> {
        self.keep(config, manager).await?;
        if self.lost {
            wanted.still(true).await?;
        }
        Ok(())
    }

    /// Make the database, empty, for a provisioning run whose identity the tenant's row holds.
    ///
    /// Sent on the lock's session, so never by a process that lost the lock: a restore may have
    /// dropped the tenant's database since, and be about to put its own there. When the session is
    /// lost with the reply, whether this run made a database that's there then can't be told, and
    /// the error says so ([`maybe_created`](crate::database::maybe_created)).
    pub(crate) async fn create_new(
        &mut self,
        config: &TenancyConfig,
        manager: &AnyDatabaseManager,
    ) -> laravel::Result<()> {
        use crate::database::TenantDatabaseManager as _;

        #[cfg(any(feature = "postgres", feature = "mysql"))]
        if matches!(self.held, Held::Session { .. }) {
            return self.create_on_session(config, manager).await;
        }
        let _ = config;
        self.check().await?;
        manager.create(&self.database).await
    }

    /// [`create_new`](Self::create_new), where the lock is a session's.
    #[cfg(any(feature = "postgres", feature = "mysql"))]
    async fn create_on_session(
        &mut self,
        config: &TenancyConfig,
        manager: &AnyDatabaseManager,
    ) -> laravel::Result<()> {
        use crate::database::TenantDatabaseManager as _;

        let mut lost = false;
        loop {
            self.check().await?;
            let Held::Session { session, .. } = &self.held else {
                return Err(laravel::Error::msg("the lock has no session"));
            };
            let Err(error) = manager.create_on(session, &self.database).await else {
                return Ok(());
            };
            // A sealed session that was gone before anything was sent says so in its own way.
            if crate::database::left_open(&error)
                || (!laravel::db::is_lost_connection(&error) && self.is_held().await)
            {
                return Err(error);
            }
            let kept = self.keep(config, manager).await;
            if manager.exists(&self.database).await? {
                return Err(manager.maybe_made(&self.database).await);
            }
            kept?;
            if lost {
                return Err(error);
            }
            lost = true;
        }
    }

    /// Await `work`, which may take minutes, looking at the lock now and then. When it's lost,
    /// `work` is stopped.
    #[cfg(any(feature = "postgres", feature = "mysql"))]
    pub(crate) async fn during<T>(
        &mut self,
        work: impl Future<Output = laravel::Result<T>>,
    ) -> laravel::Result<T> {
        let mut work = std::pin::pin!(work);
        loop {
            match tokio::time::timeout(HEARTBEAT, &mut work).await {
                Ok(done) => return done,
                Err(_) => self.check().await?,
            }
        }
    }

    /// Await `work`: a lock file isn't lost.
    #[cfg(not(any(feature = "postgres", feature = "mysql")))]
    pub(crate) async fn during<T>(
        &mut self,
        work: impl Future<Output = laravel::Result<T>>,
    ) -> laravel::Result<T> {
        work.await
    }

    /// Drop `scratch`, a database an earlier restore of the tenant loaded a backup into and left.
    /// Under this lock no other restore of the tenant can be using it.
    #[cfg(feature = "postgres")]
    pub(crate) async fn drop_scratch(
        &mut self,
        manager: &AnyDatabaseManager,
        scratch: &str,
    ) -> laravel::Result<()> {
        use crate::database::TenantDatabaseManager as _;

        let mut waits = manager.drop_backoff().iter();
        loop {
            self.check().await?;
            match self.send_drop(manager, scratch).await {
                Err(error) if manager.is_in_use(&error) => match waits.next() {
                    Some(wait) => tokio::time::sleep(*wait).await,
                    None => return Err(error),
                },
                // The restore that made it may have sent a drop that ran only now.
                Err(error) => {
                    return match manager.exists(scratch).await {
                        Ok(false) => Ok(()),
                        _ => Err(error),
                    };
                }
                Ok(()) => return Ok(()),
            }
        }
    }

    /// One `DROP DATABASE`, on the lock's session when it has one.
    async fn send_drop(&self, manager: &AnyDatabaseManager, database: &str) -> laravel::Result<()> {
        match &self.held {
            #[cfg(any(feature = "postgres", feature = "mysql"))]
            Held::Session { session, .. } => manager.drop_on(Some(session), database).await,
            _ => manager.drop_on(None, database).await,
        }
    }

    /// Rename `scratch`, whose OID is `oid`, to the database's name.
    ///
    /// Sent on the lock's session, so never by a process that lost the lock. When the session is
    /// lost with the reply, the lock is taken again, which waits until the old session is gone and
    /// the statement with it: whether the database has the tenant's name now is then settled.
    #[cfg(feature = "postgres")]
    pub(crate) async fn rename_restored(
        &mut self,
        config: &TenancyConfig,
        manager: &AnyDatabaseManager,
        (scratch, oid): (&str, i64),
        wanted: Wanted<'_>,
    ) -> laravel::Result<()> {
        #[allow(irrefutable_let_patterns, reason = "a build with only some drivers")]
        let AnyDatabaseManager::Postgres(postgres) = manager else {
            return Err(laravel::Error::msg("only PostgreSQL restores rename"));
        };
        let mut lost = false;
        loop {
            self.check().await?;
            let Held::Session { session, .. } = &self.held else {
                return Err(laravel::Error::msg("the lock has no session"));
            };
            let renamed = postgres
                .rename_restored(session, scratch, &self.database)
                .await;
            let Err(error) = renamed else {
                return Ok(());
            };
            // A sealed session that was gone before anything was sent says so in its own way.
            if !laravel::db::is_lost_connection(&error) && self.is_held().await {
                return Err(error);
            }
            self.keep(config, manager).await?;
            if postgres.oid(&self.database).await? == Some(oid) {
                return Ok(());
            }
            if lost || postgres.oid(scratch).await? != Some(oid) {
                return Err(error);
            }
            wanted.still(self.lost).await?;
            lost = true;
        }
    }

    /// Make the database, empty, on MySQL, which can't rename one into place. Sent on the lock's
    /// session and, when the session is lost with the reply, looked at under the lock again: a
    /// database there with no table in it is the one that was sent for.
    #[cfg(feature = "mysql")]
    pub(crate) async fn create_database(
        &mut self,
        config: &TenancyConfig,
        manager: &AnyDatabaseManager,
        wanted: Wanted<'_>,
    ) -> laravel::Result<()> {
        use crate::database::TenantDatabaseManager as _;

        #[allow(irrefutable_let_patterns, reason = "a build with only some drivers")]
        let AnyDatabaseManager::MySql(mysql) = manager else {
            return Err(laravel::Error::msg("only MySQL restores load in place"));
        };
        let mut lost = false;
        loop {
            self.check().await?;
            let Held::Session { session, .. } = &self.held else {
                return Err(laravel::Error::msg("the lock has no session"));
            };
            let Err(error) = mysql.create_on(session, &self.database).await else {
                return Ok(());
            };
            if !laravel::db::is_lost_connection(&error) && self.is_held().await {
                return Err(error);
            }
            self.keep_for(config, manager, wanted).await?;
            if mysql.exists(&self.database).await? {
                if mysql.is_unused(&self.database).await? {
                    return Ok(());
                }
                return Err(error);
            }
            if lost {
                return Err(error);
            }
            lost = true;
        }
    }

    /// Give the database [`create_database`](Self::create_database) made its marker,
    /// `provisioning` with `identity`. On the lock's session too: sent on another connection and
    /// repeated after its reply was lost, it could reach the database a later restore is loading,
    /// whose own marker then wouldn't go in.
    #[cfg(feature = "mysql")]
    pub(crate) async fn mark_restoring(&mut self, identity: &str) -> laravel::Result<()> {
        self.check().await?;
        let Held::Session { session, .. } = &self.held else {
            return Err(laravel::Error::msg("the lock has no session"));
        };
        crate::provisioning::write_new_marker_in(session, &self.database, identity).await
    }

    /// `statements`, once each, on the lock's session: when that's lost, none runs any more.
    #[cfg(feature = "mysql")]
    async fn run(&mut self, statements: Vec<String>) -> laravel::Result<()> {
        self.check().await?;
        let Held::Session { session, .. } = &self.held else {
            return Err(laravel::Error::msg("the lock has no session"));
        };
        for sql in statements {
            crate::session::rows_once(session, sql).await?;
        }
        Ok(())
    }

    /// Note the tenant's maintenance `state` in the database `note` (MySQL), of the package's own,
    /// while its database is replaced.
    #[cfg(feature = "mysql")]
    pub(crate) async fn note(
        &mut self,
        note: &str,
        state: Option<&crate::maintenance::Maintenance>,
    ) -> laravel::Result<()> {
        crate::database::check_database_name(note, laravel::db::Driver::MySql)?;
        let table = format!("`{note}`.`{}`", crate::backup::NOTE);
        let columns = crate::maintenance::COLUMNS
            .map(|(column, definition)| format!("{column} {definition} NULL"))
            .join(", ");
        let values = crate::maintenance::values(state).join(", ");
        self.run(vec![
            format!("CREATE DATABASE IF NOT EXISTS `{note}`"),
            format!(
                "CREATE TABLE IF NOT EXISTS {table} (id INT NOT NULL PRIMARY KEY, {columns}) \
                 DEFAULT CHARACTER SET utf8mb4"
            ),
            format!("REPLACE INTO {table} VALUES (1, {values})"),
        ])
        .await
    }

    /// Drop the database `note`.
    #[cfg(feature = "mysql")]
    pub(crate) async fn drop_note(&mut self, note: &str) -> laravel::Result<()> {
        crate::database::check_database_name(note, laravel::db::Driver::MySql)?;
        self.run(vec![format!("DROP DATABASE IF EXISTS `{note}`")])
            .await
    }

    /// Give the marker a restore loaded into `table` the maintenance `state`, before
    /// [`swap_marker`](Self::swap_marker). A backup from before 0.1.0-beta.4 has no columns for it.
    #[cfg(feature = "mysql")]
    pub(crate) async fn put_state(
        &mut self,
        table: &str,
        state: Option<&crate::maintenance::Maintenance>,
    ) -> laravel::Result<()> {
        let there = {
            self.check().await?;
            let Held::Session { session, .. } = &self.held else {
                return Err(laravel::Error::msg("the lock has no session"));
            };
            let rows = session
                .query(
                    "SELECT LOWER(CONVERT(COLUMN_NAME USING utf8mb4)) AS name \
                     FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ?",
                )
                .bind(self.database.clone())
                .bind(table.to_owned())
                .select()
                .await?;
            rows.iter()
                .map(|row| row.try_get::<String>("name"))
                .collect::<laravel::Result<Vec<_>>>()?
        };
        let table = format!("`{}`.`{table}`", self.database);
        let mut statements = Vec::new();
        let mut set = Vec::new();
        let values = crate::maintenance::values(state);
        for ((column, definition), value) in crate::maintenance::COLUMNS.into_iter().zip(values) {
            if !there.iter().any(|there| there == column) {
                statements.push(format!(
                    "ALTER TABLE {table} ADD COLUMN {column} {definition}"
                ));
            }
            set.push(format!("{column} = {value}"));
        }
        statements.push(format!(
            "UPDATE {table} SET {} WHERE id = 1",
            set.join(", ")
        ));
        self.run(statements).await
    }

    /// Put the marker a restore loaded into `table` in the place of the database's own, which
    /// becomes `old`. On the lock's session, once: it's what makes the tenant's database ready.
    #[cfg(feature = "mysql")]
    pub(crate) async fn swap_marker(&mut self, table: &str, old: &str) -> laravel::Result<()> {
        self.check().await?;
        let Held::Session { session, .. } = &self.held else {
            return Err(laravel::Error::msg("the lock has no session"));
        };
        crate::provisioning::swap_marker_in(session, &self.database, table, old).await
    }

    /// The statement a MySQL client must begin with to load a backup into the database by name:
    /// it fails unless this lock is still held, and from then on whoever takes the lock waits for
    /// that client's session too. A client can outlive the process that started it, or its lock.
    ///
    /// `None` on the other drivers, which load a backup under a name of its own.
    #[cfg(feature = "mysql")]
    pub(crate) async fn loading(&mut self) -> laravel::Result<Option<String>> {
        self.check().await?;
        let Held::Session { session, name, .. } = &self.held else {
            return Ok(None);
        };
        if session.driver() != laravel::db::Driver::MySql {
            return Ok(None);
        }
        // The client asks for a name made up for this load, not the lock's own: it may log in as
        // the tenant, whose other sessions can read its statements.
        let run = format!("'tenancy_load:{}'", laravel::str::random(32));
        let rows = crate::session::rows_once(
            session,
            format!("SELECT GET_LOCK({run}, 0) AS locked, CONNECTION_ID() AS id"),
        )
        .await?;
        let row = rows.first().ok_or_else(|| laravel::Error::msg("no row"))?;
        let id = row.try_get::<u64>("id")?;
        if row.try_get::<Option<i64>>("locked")? != Some(1) {
            return Err(laravel::Error::msg("MySQL refused a lock for the load"));
        }
        // The client goes on after a `SELECT` that fails here, but not after a `SET` that does.
        Ok(Some(format!(
            "SET SESSION sql_mode = IF(GET_LOCK({}, 0) = 1 AND IS_USED_LOCK({run}) = {id}, \
             @@sql_mode, 'tenancy_lock_lost')",
            name.loading()
        )))
    }

    /// Drop the database, through `manager`, if it's still the one that was `shown`.
    ///
    /// Before every attempt (PostgreSQL's drop is tried again while another session is connected)
    /// its marker is read, which also catches a database replaced by something that doesn't take
    /// this lock: an older version of this package during a deploy, or a person. Then, last, the
    /// lock itself is looked at.
    pub(crate) async fn drop_database(
        &mut self,
        manager: &AnyDatabaseManager,
        shown: &Shown,
    ) -> laravel::Result<()> {
        let mut waits = manager.drop_backoff().iter();
        loop {
            self.still(shown).await?;
            self.check().await?;
            match self.send_drop(manager, &self.database).await {
                Err(error) if manager.is_in_use(&error) => match waits.next() {
                    Some(wait) => tokio::time::sleep(*wait).await,
                    None => return Err(error),
                },
                dropped => return dropped,
            }
        }
    }

    /// Fail unless the database's marker is still the one that was `shown`.
    async fn still(&self, shown: &Shown) -> laravel::Result<()> {
        let connection = crate::connections::pending_connection(&self.database)?;
        let found = Box::pin(crate::provisioning::marker(&connection)).await;
        connection.close().await;
        let found = found?;
        let dropping = found.readiness.is_going();
        if found.identity == shown.identity && (dropping || !shown.dropping) {
            return Ok(());
        }
        Err(laravel::Error::msg(format!(
            "the database `{}` isn't the one that was checked any more (its identity was {}, and \
             is {}), so it wasn't dropped",
            self.database,
            shown.identity.as_deref().unwrap_or("none"),
            found.identity.as_deref().unwrap_or("none"),
        )))
    }

    /// Release the lock. Best effort: closing its connection releases it whatever happens.
    pub(crate) async fn release(self) {
        self.held.release().await;
    }
}

impl Held {
    #[cfg_attr(
        not(any(feature = "postgres", feature = "mysql")),
        allow(
            clippy::unused_async,
            clippy::unused_async_trait_impl,
            reason = "a lock on a file goes with the file"
        )
    )]
    async fn release(self) {
        match self {
            #[cfg(any(feature = "postgres", feature = "mysql"))]
            Held::Session { session, name, row } => {
                name.let_go(&session).await;
                session.close().await;
                if let Some(row) = row {
                    row.release_forgetting(&[]).await;
                }
            }
            #[cfg(feature = "sqlite")]
            Held::File(lock) => drop(lock),
            Held::Nothing => {}
        }
    }
}

/// The error when the lock on `database` wasn't free in time.
fn busy(database: &str, blocking: &str, waited: std::time::Duration) -> laravel::Error {
    laravel::Error::msg(format!(
        "another process is making, dropping, restoring or claiming the database `{database}` \
         (held by {blocking}); it wasn't done within {waited:?}, so nothing was changed"
    ))
}

/// The lock on `database`, on a session like `admin`'s, taken once more when the first try failed
/// for another reason than the wait: taking it changes nothing, and a clean-up that gave up after
/// a lost connection would leave a database behind. Both together wait no longer than one.
#[cfg(any(feature = "postgres", feature = "mysql"))]
async fn session_lock(admin: &Connection, database: &str, accounts: bool) -> laravel::Result<Held> {
    use crate::tenant_lock::LockError;

    let timeout = crate::tenant_lock::timeout();
    let started = std::time::Instant::now();
    let taken = match Box::pin(try_session_lock(admin, database, accounts)).await {
        Err(LockError::Failed(_)) => {
            let left = timeout.saturating_sub(started.elapsed());
            let again = Box::pin(try_session_lock(admin, database, accounts));
            tokio::time::timeout(left, again).await.unwrap_or_else(|_| {
                Err(LockError::TimedOut {
                    blocking: crate::tenant_lock::UNNAMED.to_owned(),
                    waited: timeout,
                })
            })
        }
        taken => taken,
    };
    taken.map_err(|error| error.into_error(|blocking, waited| busy(database, blocking, waited)))
}

/// One try at [`session_lock`]. With per-tenant `accounts` the central row comes first: whoever
/// waits, waits there, where no tenant can be in the way.
#[cfg(any(feature = "postgres", feature = "mysql"))]
async fn try_session_lock(
    admin: &Connection,
    database: &str,
    accounts: bool,
) -> Result<Held, crate::tenant_lock::LockError> {
    use crate::tenant_lock::LockError;

    let secret = if accounts {
        // Without a key there are no accounts: their passwords are stored encrypted.
        laravel::config().app.key.clone().unwrap_or_default()
    } else {
        String::new()
    };
    let name = Name::new(&secret, database, accounts);
    let row = if accounts {
        let row = crate::tenant_lock::acquire(crate::tenant_lock::dropping(database)).await?;
        Some(Box::new(row))
    } else {
        None
    };
    let taken = async {
        let session = Sealed::open(admin.configuration().clone())?;
        let taken = name.take(&session).await;
        session.seal();
        let error = match taken {
            Ok(Ok(())) => return Ok(session),
            Ok(Err(held)) => LockError::TimedOut {
                blocking: held.blocking,
                waited: held.waited,
            },
            Err(error) => LockError::Failed(error),
        };
        // It may have the lock, and have waited in vain for a client that is still loading.
        name.let_go(&session).await;
        session.close().await;
        Err(error)
    }
    .await;
    match taken {
        Ok(session) => Ok(Held::Session { session, name, row }),
        Err(error) => {
            if let Some(row) = row {
                row.release_forgetting(&[]).await;
            }
            Err(error)
        }
    }
}

/// A named lock's name, or a session's mark: the start of a keyed digest of the database's name.
#[cfg(any(feature = "postgres", feature = "mysql"))]
struct Name {
    digest: [u8; 32],
    /// With an account per tenant: PostgreSQL sessions are marked, not locked.
    #[cfg_attr(not(feature = "postgres"), allow(dead_code))]
    accounts: bool,
}

#[cfg(any(feature = "postgres", feature = "mysql"))]
impl Name {
    fn new(secret: &str, database: &str, accounts: bool) -> Self {
        use hmac::{KeyInit as _, Mac as _};
        let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes())
            .expect("HMAC takes a key of any length");
        mac.update(b"tenancy_drop:");
        mac.update(database.as_bytes());
        Self {
            digest: mac.finalize().into_bytes().into(),
            accounts,
        }
    }

    /// The advisory lock's key. PostgreSQL scopes it to the database the admin account is in, so
    /// it can't meet the migration lock's, which is taken in the tenant's.
    #[cfg(feature = "postgres")]
    fn key(&self) -> i64 {
        let mut key = [0; 8];
        key.copy_from_slice(&self.digest[..8]);
        i64::from_be_bytes(key)
    }

    /// The `GET_LOCK` name, which the whole server shares, or the `application_name`: 53
    /// characters, where MySQL allows 64 and PostgreSQL 63.
    fn text(&self) -> String {
        use std::fmt::Write as _;
        let mut name = "tenancy_drop:".to_owned();
        for byte in &self.digest[..20] {
            let _ = write!(name, "{byte:02x}");
        }
        name
    }

    /// [`text`](Self::text) as an SQL literal: it holds nothing to escape.
    #[cfg(feature = "mysql")]
    fn literal(&self) -> String {
        format!("'{}'", self.text())
    }

    /// Mark `session`, once no other session of the same account carries the mark: a process
    /// that lost the row may still have a `DROP DATABASE` on its way there. Waits at most the
    /// configured time.
    #[cfg(feature = "postgres")]
    async fn mark(
        &self,
        session: &Connection,
    ) -> laravel::Result<Result<(), crate::migrations::lock::Busy>> {
        let timeout = crate::tenant_lock::timeout();
        let started = std::time::Instant::now();
        let mark = self.text();
        loop {
            let marked = session
                .query(
                    "SELECT pid FROM pg_catalog.pg_stat_activity WHERE usename = current_user \
                     AND application_name = $1::text AND pid <> pg_catalog.pg_backend_pid()",
                )
                .bind(mark.clone())
                .scalar::<i32>()
                .await?;
            let Some(pid) = marked else {
                break;
            };
            if started.elapsed() >= timeout {
                return Ok(Err(crate::migrations::lock::Busy {
                    database: String::new(),
                    blocking: format!("session {pid}, which may still have a drop to run"),
                    waited: timeout,
                }));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        session
            .query("SELECT set_config('application_name', $1::text, false)")
            .bind(mark)
            .select_one()
            .await?;
        // Sent again on a new session after a lost connection, it marked that one.
        match self.is_marked(session).await {
            Ok(()) => Ok(Ok(())),
            Err(why) => Err(laravel::Error::msg(why)),
        }
    }

    /// `Ok` while `session` is the one that was marked: a new one in its place isn't.
    #[cfg(feature = "postgres")]
    async fn is_marked(&self, session: &Connection) -> Result<(), String> {
        let name = session
            .query("SELECT current_setting('application_name')")
            .scalar::<String>()
            .await
            .map_err(|error| error.to_string())?;
        if name.as_deref() == Some(self.text().as_str()) {
            Ok(())
        } else {
            Err("its session was lost".to_owned())
        }
    }

    /// The `GET_LOCK` name a client that loads a backup holds: see [`DropLock::loading`]. From the
    /// digest's other bytes: that client may log in as the tenant, which can then know this name,
    /// but not the lock's own. It could hold up drops of its own database with it, no other's.
    #[cfg(feature = "mysql")]
    fn loading(&self) -> String {
        use std::fmt::Write as _;
        let mut name = "'tenancy_load:".to_owned();
        for byte in &self.digest[20..] {
            let _ = write!(name, "{byte:02x}");
        }
        name.push('\'');
        name
    }

    /// Wait until no client is loading a backup, for what's left of the time since `started`: one
    /// may still be, for a restore that lost this lock.
    #[cfg(feature = "mysql")]
    async fn loaded(
        &self,
        session: &Connection,
        started: std::time::Instant,
    ) -> laravel::Result<Result<(), crate::migrations::lock::Busy>> {
        let timeout = crate::tenant_lock::timeout();
        let name = self.loading();
        let left = timeout.saturating_sub(started.elapsed()).as_secs();
        let rows = crate::session::rows_once(
            session,
            format!("SELECT GET_LOCK({name}, {left}) AS locked, IS_USED_LOCK({name}) AS holder"),
        )
        .await?;
        let row = rows.first().ok_or_else(|| laravel::Error::msg("no row"))?;
        if row.try_get::<Option<i64>>("locked")? == Some(1) {
            crate::session::rows_once(session, format!("SELECT RELEASE_LOCK({name}) AS done"))
                .await?;
            return Ok(Ok(()));
        }
        Ok(Err(crate::migrations::lock::Busy {
            database: String::new(),
            blocking: match row.try_get::<Option<u64>>("holder")? {
                Some(id) => format!("session {id}, which is still loading a backup"),
                None => "a session that is still loading a backup".to_owned(),
            },
            waited: timeout,
        }))
    }

    /// Take the lock for `session`.
    async fn take(
        &self,
        session: &Connection,
    ) -> laravel::Result<Result<(), crate::migrations::lock::Busy>> {
        match session.driver() {
            #[cfg(feature = "postgres")]
            laravel::db::Driver::Postgres if self.accounts => self.mark(session).await,
            #[cfg(feature = "postgres")]
            laravel::db::Driver::Postgres => {
                let taken = crate::migrations::lock::postgres_take(session, Some(self.key()));
                Ok(taken.await?.map(drop))
            }
            #[cfg(feature = "mysql")]
            laravel::db::Driver::MySql => {
                let started = std::time::Instant::now();
                let taken = crate::migrations::lock::mysql_take(session, &self.literal()).await?;
                match taken {
                    Ok(()) => self.loaded(session, started).await,
                    busy => Ok(busy),
                }
            }
            other => Err(laravel::Error::msg(format!("{other} has no named locks"))),
        }
    }

    /// Let the lock go before `session` is closed, which does it too, a moment later. Behind a
    /// pooler closing doesn't: the server's session goes on, with the lock. Best effort, and no
    /// longer than a moment, since the session may be dead.
    async fn let_go(&self, session: &Connection) {
        let sql = match session.driver() {
            #[cfg(feature = "postgres")]
            laravel::db::Driver::Postgres if self.accounts => {
                "SELECT set_config('application_name', '', false)".to_owned()
            }
            #[cfg(feature = "postgres")]
            laravel::db::Driver::Postgres => {
                format!("SELECT pg_catalog.pg_advisory_unlock({})", self.key())
            }
            #[cfg(feature = "mysql")]
            laravel::db::Driver::MySql => format!("SELECT RELEASE_LOCK({})", self.literal()),
            _ => return,
        };
        let unlocked = crate::session::rows_once(session, sql);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), unlocked).await;
    }

    /// `Ok` while `session` holds the lock, or why it doesn't.
    async fn held_by(&self, session: &Connection) -> Result<(), String> {
        match session.driver() {
            #[cfg(feature = "postgres")]
            laravel::db::Driver::Postgres if self.accounts => self.is_marked(session).await,
            #[cfg(feature = "postgres")]
            laravel::db::Driver::Postgres => {
                crate::migrations::lock::postgres_held(session, self.key()).await
            }
            #[cfg(feature = "mysql")]
            laravel::db::Driver::MySql => {
                crate::migrations::lock::mysql_held(session, &self.literal()).await
            }
            other => Err(format!("{other} has no named locks")),
        }
    }
}

/// The lock file of `database` in `directory`, its own: a tenant whose migration runs, and whose
/// drop waits for it, holds up nobody else.
#[cfg(feature = "sqlite")]
async fn file(directory: &std::path::Path, database: &str) -> laravel::Result<Held> {
    use crate::database::sqlite;

    let name = format!("{database}{LOCK_FILE}");
    let timeout = crate::tenant_lock::timeout();
    let deadline = std::time::Instant::now() + timeout;
    loop {
        // Each time: a link may have been put there since.
        let path = sqlite::checked_file(directory, &name)?;
        let taken = LockFile::take(&path).map_err(|error| {
            laravel::Error::msg(format!("the lock file {}: {error}", path.display()))
        })?;
        if let Some(lock) = taken {
            return Ok(Held::File(lock));
        }
        if std::time::Instant::now() >= deadline {
            let file = format!("the lock file {}", path.display());
            return Err(busy(database, &file, timeout));
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// What follows the database's name in its lock file's.
#[cfg(feature = "sqlite")]
const LOCK_FILE: &str = ".sqlite-drop-lock";

/// A lock on a file, which the system releases with the process at the latest.
///
/// On Unix the file is deleted by whoever holds the lock, before it lets go. Another process may
/// have opened it by then and get the lock on what is no file any more, so a lock counts only while
/// its file still has the name. Elsewhere that can't be told, so the file stays.
#[cfg(feature = "sqlite")]
pub(crate) struct LockFile {
    file: std::fs::File,
    #[cfg_attr(not(unix), allow(dead_code, reason = "the file stays"))]
    path: std::path::PathBuf,
}

#[cfg(feature = "sqlite")]
impl LockFile {
    /// Take the lock on the file at `path`, made if missing. `None` while another has it.
    pub(crate) fn take(path: &std::path::Path) -> std::io::Result<Option<Self>> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
            Err(std::fs::TryLockError::Error(error)) => return Err(error),
        }
        Ok(is_named(&file, path)?.then(|| Self {
            file,
            path: path.to_owned(),
        }))
    }
}

#[cfg(feature = "sqlite")]
impl Drop for LockFile {
    fn drop(&mut self) {
        #[cfg(unix)]
        if is_named(&self.file, &self.path).unwrap_or(false) {
            let _ = std::fs::remove_file(&self.path);
        }
        let _ = self.file.unlock();
    }
}

/// Whether `path` is still the name of `file`, itself and not through a link.
#[cfg(all(feature = "sqlite", unix))]
fn is_named(file: &std::fs::File, path: &std::path::Path) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt as _;
    let named = match std::fs::symlink_metadata(path) {
        Ok(named) => named,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let held = file.metadata()?;
    Ok((named.dev(), named.ino()) == (held.dev(), held.ino()))
}

/// The file is never deleted here, so it is.
#[cfg(all(feature = "sqlite", not(unix)))]
#[allow(clippy::unnecessary_wraps, reason = "the Unix build's signature")]
fn is_named(_file: &std::fs::File, _path: &std::path::Path) -> std::io::Result<bool> {
    Ok(true)
}

#[cfg(all(test, feature = "sqlite"))]
mod file_tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::LockFile;

    /// Threads that take and let go of one lock as fast as they can, each time deleting its file,
    /// never have it together.
    #[test]
    fn a_lock_file_that_is_deleted_never_has_two_owners() {
        let dir = std::env::temp_dir().join(format!("drop-lock-{}", laravel::str::random(12)));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("acme.sqlite-drop-lock");
        let (inside, taken) = (AtomicU32::new(0), AtomicU32::new(0));
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    let mut own = 0;
                    while own < 500 {
                        let Some(lock) = LockFile::take(&path).unwrap() else {
                            std::thread::yield_now();
                            continue;
                        };
                        assert_eq!(inside.fetch_add(1, Ordering::SeqCst), 0, "two owners");
                        std::thread::yield_now();
                        inside.fetch_sub(1, Ordering::SeqCst);
                        drop(lock);
                        own += 1;
                        taken.fetch_add(1, Ordering::SeqCst);
                    }
                });
            }
        });
        assert_eq!(taken.load(Ordering::SeqCst), 4000);
        #[cfg(unix)]
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "it's left");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(all(test, any(feature = "postgres", feature = "mysql")))]
mod tests {
    use super::Name;

    #[test]
    fn a_name_depends_on_the_database_and_the_secret() {
        let name = |secret, database| Name::new(secret, database, true).text();
        assert_eq!(name("base64:a", "tenant_a"), name("base64:a", "tenant_a"));
        assert_ne!(name("base64:a", "tenant_a"), name("base64:a", "tenant_b"));
        assert_ne!(name("base64:a", "tenant_a"), name("base64:b", "tenant_a"));
    }

    #[test]
    fn a_name_fits_both_servers() {
        assert_eq!(Name::new("", &"a".repeat(64), true).text().len(), 53);
    }
}
