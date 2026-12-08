//! Tenant databases on a PostgreSQL server.

use laravel::db::sqlx::AssertSqlSafe;
use laravel::db::{AnyConnection, Driver};

use super::{TenantDatabaseManager, check_database_name, check_prefix};
use crate::config::{check_database_prefix, with_config};
use crate::{TenancyConfig, TenancyError};

/// Creates and drops tenant databases on a PostgreSQL server.
///
/// The manager runs `CREATE DATABASE` and `DROP DATABASE` through an admin connection,
/// which must not be connected to the database being created or dropped. Database names are
/// validated before any SQL is built.
///
/// **When a prefix is set, the manager refuses to create or drop any database whose name
/// doesn't start with it**, before running any SQL. [`from_config`](Self::from_config) sets the
/// prefix to [`TenancyConfig::database_prefix`].
///
/// ```no_run
/// use laravel_rust_tenancy::database::{PostgresDatabaseManager, TenantDatabaseManager};
///
/// # async fn example() -> laravel::Result<()> {
/// let manager = PostgresDatabaseManager::from_config()?;
///
/// manager.create("tenant_acme").await?;
/// assert!(manager.exists("tenant_acme").await?);
///
/// // Refused before any SQL runs: the name is outside the `tenant_` prefix.
/// assert!(manager.drop("postgres").await.is_err());
/// # Ok(()) }
/// ```
#[derive(Debug, Clone)]
pub struct PostgresDatabaseManager {
    admin: AnyConnection,
    prefix: Option<String>,
    /// The pending pool's prefix, allowed as a second prefix only on the manager the pool uses.
    pending_prefix: Option<String>,
    /// The role tenant connections log in as without per-tenant roles (the template
    /// connection's), given back `CONNECT` and `TEMPORARY` on each new database once `PUBLIC`'s
    /// are revoked.
    connect_role: Option<String>,
}

impl PostgresDatabaseManager {
    /// A manager that runs its statements on `admin`, with no prefix restriction.
    ///
    /// # Errors
    ///
    /// Returns [`TenancyError::NotPostgres`] when `admin` isn't a PostgreSQL connection.
    pub fn new(admin: AnyConnection) -> laravel::Result<Self> {
        if admin.driver() != Driver::Postgres {
            return Err(TenancyError::NotPostgres {
                connection: admin.name().to_owned(),
                operation: "`PostgresDatabaseManager`",
            }
            .into_error());
        }

        Ok(Self {
            admin: admin.outside_transaction(),
            prefix: None,
            pending_prefix: None,
            connect_role: None,
        })
    }

    /// A manager for the application's central connection, restricted to
    /// [`TenancyConfig::database_prefix`].
    ///
    /// # Errors
    ///
    /// Returns an error when the package isn't configured, the central connection isn't
    /// defined or isn't PostgreSQL, or the prefix is empty or invalid.
    ///
    /// # Panics
    ///
    /// Panics outside a Laravel application context.
    pub fn from_config() -> laravel::Result<Self> {
        let (central, prefix) = with_config(|config: &TenancyConfig| {
            (
                crate::driver::central_connection_name(config),
                config.database_prefix.clone(),
            )
        })?;
        // On a registered server, its admin account.
        let admin = match crate::servers::admin_connection()? {
            Some(admin) => admin,
            None => laravel::db::connection(&central)?,
        };
        // `restrict_to_prefix` refuses an empty prefix, so this never runs unrestricted.
        let mut manager = Self::new(admin)?.restrict_to_prefix(prefix)?;
        manager.connect_role = crate::connections::postgres_login_options("postgres", None)
            .ok()
            .map(|options| options.get_username().to_owned())
            .filter(|role| !role.is_empty());
        Ok(manager)
    }

    /// Refuse to create or drop any database whose name doesn't start with `prefix`.
    ///
    /// # Errors
    ///
    /// Returns [`TenancyError::InvalidDatabasePrefix`] when `prefix` is empty or isn't ASCII
    /// letters, digits and `_`.
    pub fn restrict_to_prefix(mut self, prefix: impl Into<String>) -> laravel::Result<Self> {
        let prefix = prefix.into();
        check_database_prefix(&prefix)?;
        if prefix.is_empty() {
            return Err(TenancyError::InvalidDatabasePrefix { prefix }.into_error());
        }
        self.prefix = Some(prefix);
        Ok(self)
    }

    /// The prefix the manager is restricted to, if any.
    #[must_use]
    pub fn prefix(&self) -> Option<&str> {
        self.prefix.as_deref()
    }

    /// Validate `database` for `action` before any SQL is built.
    /// Every database on the server whose name starts with the prefix, in name order. Empty when
    /// the manager has no prefix.
    /// `database`'s size in bytes, as `pg_database_size` reports it, or `None` when it doesn't
    /// exist.
    pub(crate) async fn size(&self, database: &str) -> laravel::Result<Option<u64>> {
        check_database_name(database, Driver::Postgres)?;
        let size = self
            .admin
            .query("SELECT pg_database_size(datname)::bigint FROM pg_database WHERE datname = $1")
            .bind(database)
            .scalar::<i64>()
            .await?;
        Ok(size.map(|size| u64::try_from(size).unwrap_or(0)))
    }

    pub(crate) async fn prefixed_databases(&self) -> laravel::Result<Vec<String>> {
        let Some(prefix) = &self.prefix else {
            return Ok(Vec::new());
        };
        let rows = self
            .admin
            .query(
                "SELECT datname::text AS name FROM pg_database \
                 WHERE left(datname, length($1)) = $1 ORDER BY datname",
            )
            .bind(prefix.clone())
            .select()
            .await?;
        rows.iter()
            .map(|row| row.try_get::<String>("name"))
            .collect()
    }

    fn check(&self, action: &'static str, database: &str) -> laravel::Result<()> {
        check_database_name(database, Driver::Postgres)?;
        if let Some(pending) = &self.pending_prefix
            && database.starts_with(pending.as_str())
        {
            return Ok(());
        }
        check_prefix(action, database, self.prefix.as_deref())
    }

    /// Also allow creating and dropping databases under `pending`, the pending pool's prefix:
    /// for the pool's own manager, never the one requests and commands use.
    pub(crate) fn allow_pending_prefix(mut self, pending: &str) -> laravel::Result<Self> {
        check_database_prefix(pending)?;
        if pending.is_empty() {
            return Err(TenancyError::InvalidDatabasePrefix {
                prefix: pending.to_owned(),
            }
            .into_error());
        }
        self.pending_prefix = Some(pending.to_owned());
        Ok(self)
    }

    /// Every database on the server under the pending prefix, in name order. Empty when the
    /// manager has none.
    pub(crate) async fn pending_databases(&self) -> laravel::Result<Vec<String>> {
        let Some(pending) = &self.pending_prefix else {
            return Ok(Vec::new());
        };
        let rows = self
            .admin
            .query(
                "SELECT datname::text AS name FROM pg_database \
                 WHERE left(datname, length($1)) = $1 ORDER BY datname",
            )
            .bind(pending.clone())
            .select()
            .await?;
        rows.iter()
            .map(|row| row.try_get::<String>("name"))
            .collect()
    }

    /// Rename `from`, the scratch database `tenants:restore` loaded a backup into, to the tenant
    /// database `to`. Both must be under the prefix; `from`'s name after it must be one no tenant
    /// key gives, and `to`'s one a key gives: the only other rename the package makes.
    pub(crate) async fn rename_restored(&self, from: &str, to: &str) -> laravel::Result<()> {
        check_database_name(from, Driver::Postgres)?;
        check_database_name(to, Driver::Postgres)?;
        super::check_prefix("rename", from, self.prefix.as_deref())?;
        super::check_prefix("rename into", to, self.prefix.as_deref())?;
        let skip = self.prefix.as_deref().map_or(0, str::len);
        if crate::TenantKey::is_valid(&from[skip..]) || !crate::TenantKey::is_valid(&to[skip..]) {
            return Err(laravel::Error::msg(format!(
                "refusing to rename `{from}` to `{to}`: only a restore's scratch database is \
                 renamed to a tenant database"
            )));
        }
        self.admin
            .query(AssertSqlSafe(format!(
                "ALTER DATABASE \"{from}\" RENAME TO \"{to}\""
            )))
            .unprepared()
            .await?;
        Ok(())
    }

    /// Rename the pending database `from` to the tenant database `to`, atomically. Fails with
    /// [`TenancyError::DatabaseExists`] when `to` exists, and as PostgreSQL does when anyone is
    /// connected to `from`.
    pub(crate) async fn rename_pending(&self, from: &str, to: &str) -> laravel::Result<()> {
        super::check_pending_rename(
            from,
            to,
            self.prefix.as_deref(),
            self.pending_prefix.as_deref(),
            Driver::Postgres,
        )?;
        let renamed = self
            .admin
            .query(AssertSqlSafe(format!(
                "ALTER DATABASE \"{from}\" RENAME TO \"{to}\""
            )))
            .unprepared()
            .await;
        match renamed {
            Ok(_) => Ok(()),
            Err(error) if sqlstate(&error).as_deref() == Some("42P04") => {
                Err(TenancyError::DatabaseExists {
                    database: to.to_owned(),
                }
                .into_error())
            }
            Err(error) => Err(error),
        }
    }
}

impl PostgresDatabaseManager {
    /// Revoke `PUBLIC`'s `CONNECT` and `TEMPORARY` on the new `database`, and give them to the
    /// template connection's role.
    async fn close_new(&self, database: &str) -> laravel::Result<()> {
        self.admin
            .query(AssertSqlSafe(format!(
                "REVOKE CONNECT, TEMPORARY ON DATABASE \"{database}\" FROM PUBLIC"
            )))
            .unprepared()
            .await?;
        if let Some(role) = &self.connect_role {
            self.admin
                .query(AssertSqlSafe(grant_if_role_exists(
                    "CONNECT, TEMPORARY",
                    database,
                    role,
                )))
                .unprepared()
                .await?;
        }
        Ok(())
    }
}

/// A `DO` block granting `privileges` on `database` to `role` if such a role exists. The name a
/// connection is configured with isn't always a role: a pooler such as Supabase's Supavisor
/// maps `postgres.<project>` to `postgres`, which owns what it creates and needs no grant.
/// Both names reach the server as literals, quoted by `format('%I')` there.
pub(crate) fn grant_if_role_exists(privileges: &str, database: &str, role: &str) -> String {
    let literal = |value: &str| format!("'{}'", value.replace('\'', "''"));
    format!(
        "DO $tenancy_grant$ BEGIN IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = {role}) THEN \
         EXECUTE format('GRANT {privileges} ON DATABASE %I TO %I', {database}, {role}); \
         END IF; END $tenancy_grant$",
        role = literal(role).replace("$tenancy_grant$", ""),
        database = literal(database),
    )
}

/// The SQLSTATE of a database error.
fn sqlstate(error: &laravel::Error) -> Option<String> {
    error
        .downcast_ref::<laravel::db::sqlx::Error>()
        .and_then(laravel::db::sqlx::Error::as_database_error)
        .and_then(|database| database.code().map(std::borrow::Cow::into_owned))
}

/// A new database that couldn't be closed to `PUBLIC` nor dropped again: callers report it as
/// it is, never as a database something else made.
#[derive(Debug)]
pub(crate) struct LeftOpen(String);

impl std::fmt::Display for LeftOpen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for LeftOpen {}

/// Whether `error` is a [`LeftOpen`].
pub(crate) fn left_open(error: &laravel::Error) -> bool {
    error.downcast_ref::<LeftOpen>().is_some()
}

impl TenantDatabaseManager for PostgresDatabaseManager {
    async fn create(&self, database: &str) -> laravel::Result<()> {
        self.check("create", database)?;
        // The name is validated as ASCII letters, digits, `_` and `-`, so quoting it can't be
        // escaped.
        self.admin
            .query(AssertSqlSafe(format!("CREATE DATABASE \"{database}\"")))
            .unprepared()
            .await?;
        // Closed at once: PostgreSQL lets every role connect to a new database (`PUBLIC` holds
        // `CONNECT` and `TEMPORARY`), and nothing below may leave it open. Its owner keeps both;
        // the template connection's role, which tenant connections use without per-tenant roles,
        // gets them back.
        if let Err(error) = self.close_new(database).await {
            return Err(match self.drop(database).await {
                Ok(()) => error.context(format!(
                    "the new database {database} couldn't be closed to PUBLIC, so it was \
                     dropped again"
                )),
                Err(dropped) => laravel::Error::new(
                    500,
                    LeftOpen(format!(
                        "the new database {database} couldn't be closed to PUBLIC ({error}), and \
                         COULDN'T BE DROPPED again ({dropped}); every role may connect to it \
                         until it's dropped: `DROP DATABASE \"{database}\" WITH (FORCE)`"
                    )),
                ),
            });
        }
        Ok(())
    }

    async fn drop(&self, database: &str) -> laravel::Result<()> {
        self.check("drop", database)?;
        let sql = format!("DROP DATABASE \"{database}\" WITH (FORCE)");
        retry_while_in_use(DROP_BACKOFF, || async {
            self.admin
                .query(AssertSqlSafe(sql.clone()))
                .unprepared()
                .await
                .map(|_| ())
        })
        .await
    }

    async fn exists(&self, database: &str) -> laravel::Result<bool> {
        check_database_name(database, Driver::Postgres)?;
        let found = self
            .admin
            .query("SELECT 1 FROM pg_database WHERE datname = $1")
            .bind(database)
            .scalar::<i32>()
            .await?;
        Ok(found.is_some())
    }
}

/// The waits between attempts at a forced drop that failed because another session was
/// connected: five attempts over about 1.5 seconds.
const DROP_BACKOFF: [std::time::Duration; 4] = [
    std::time::Duration::from_millis(100),
    std::time::Duration::from_millis(200),
    std::time::Duration::from_millis(400),
    std::time::Duration::from_millis(800),
];

/// Run `attempt`, and again after each wait in `backoff` while it fails because another session
/// is connected to the database: `DROP DATABASE … WITH (FORCE)` can terminate only the sessions
/// the dropping role may signal, so another role's session (an autovacuum worker, a monitoring
/// tool) fails it with "permission denied to terminate process" until it goes; one it can't
/// terminate at all fails it with "being accessed by other users". Any other error, and the
/// last attempt's, is returned as it is.
pub(crate) async fn retry_while_in_use<F, Fut>(
    backoff: impl IntoIterator<Item = std::time::Duration>,
    mut attempt: F,
) -> laravel::Result<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = laravel::Result<()>>,
{
    let mut waits = backoff.into_iter();
    loop {
        match attempt().await {
            Err(error) if is_in_use(&error) => match waits.next() {
                Some(wait) => tokio::time::sleep(wait).await,
                None => return Err(error),
            },
            done => return done,
        }
    }
}

/// Whether `error` is PostgreSQL refusing a drop because another session is connected:
/// SQLSTATE `55006` (object in use), or `42501` (insufficient privilege) raised for terminating
/// another role's session.
fn is_in_use(error: &laravel::Error) -> bool {
    let Some(database) = error
        .downcast_ref::<laravel::db::sqlx::Error>()
        .and_then(laravel::db::sqlx::Error::as_database_error)
    else {
        return false;
    };
    match database.code().as_deref() {
        Some("55006") => true,
        Some("42501") => database.message().contains("terminate"),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    /// The role and database reach the server as literals, quoted there by `format('%I')`; a
    /// quote or the block's dollar tag can't end either.
    #[test]
    fn a_grant_names_its_role_as_a_literal() {
        let sql =
            super::grant_if_role_exists("CONNECT", "tenant_acme", "postgres.abc'x$tenancy_grant$");
        assert!(sql.contains("rolname = 'postgres.abc''x'"), "{sql}");
        assert!(sql.contains("'tenant_acme', 'postgres.abc''x')"), "{sql}");
        assert_eq!(sql.matches("$tenancy_grant$").count(), 2, "{sql}");
    }

    use super::retry_while_in_use;

    #[derive(Debug)]
    struct InUse;

    impl std::fmt::Display for InUse {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("in use")
        }
    }

    impl std::error::Error for InUse {}

    impl laravel::db::sqlx::error::DatabaseError for InUse {
        fn message(&self) -> &'static str {
            "permission denied to terminate process"
        }
        fn code(&self) -> Option<std::borrow::Cow<'_, str>> {
            Some("42501".into())
        }
        fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
            self
        }
        fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
            self
        }
        fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
            self
        }
        fn kind(&self) -> laravel::db::sqlx::error::ErrorKind {
            laravel::db::sqlx::error::ErrorKind::Other
        }
    }

    fn in_use() -> laravel::Error {
        laravel::Error::from(laravel::db::sqlx::Error::Database(Box::new(InUse)))
    }

    #[tokio::test]
    async fn a_drop_blocked_by_another_session_is_retried_then_succeeds() {
        let attempts = AtomicU32::new(0);
        let result = retry_while_in_use([Duration::ZERO; 4], || async {
            if attempts.fetch_add(1, Ordering::SeqCst) < 2 {
                Err(in_use())
            } else {
                Ok(())
            }
        })
        .await;
        assert!(result.is_ok());
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn retries_are_bounded() {
        let attempts = AtomicU32::new(0);
        let result = retry_while_in_use([Duration::ZERO; 4], || async {
            attempts.fetch_add(1, Ordering::SeqCst);
            Err(in_use())
        })
        .await;
        assert!(result.is_err());
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            5,
            "one attempt, then four retries"
        );
    }

    #[tokio::test]
    async fn other_errors_are_not_retried() {
        let attempts = AtomicU32::new(0);
        let result = retry_while_in_use([Duration::ZERO; 4], || async {
            attempts.fetch_add(1, Ordering::SeqCst);
            Err(laravel::Error::msg("syntax error"))
        })
        .await;
        assert!(result.is_err());
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }
}
