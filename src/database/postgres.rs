//! Tenant databases on a PostgreSQL server.

use laravel::db::AssertSqlSafe;
use laravel::db::{Connection, Driver};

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
    admin: Connection,
    prefix: Option<String>,
    /// The pending pool's prefix, allowed as a second prefix only on the manager the pool uses.
    pending_prefix: Option<String>,
    /// The role tenant connections log in as without per-tenant roles (the template
    /// connection's), given back `CONNECT` and `TEMPORARY` on each new database once `PUBLIC`'s
    /// are revoked.
    connect_role: Option<String>,
    /// Whether it manages schemas in the admin connection's database rather than databases: see
    /// [`Isolation::Schema`](crate::Isolation::Schema).
    schemas: bool,
}

impl PostgresDatabaseManager {
    /// A manager that runs its statements on `admin`, with no prefix restriction.
    ///
    /// # Errors
    ///
    /// Returns [`TenancyError::NotPostgres`] when `admin` isn't a PostgreSQL connection.
    pub fn new(admin: Connection) -> laravel::Result<Self> {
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
            schemas: false,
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
        manager.connect_role = crate::connections::postgres_login_config("postgres", None)
            .ok()
            .and_then(|config| crate::connections::postgres_options(&config.source))
            .map(|options| {
                // Its name on the server, without what a proxy in front needs.
                let suffix = with_config(|config| config.postgres_login_suffix.clone());
                let name = options.username;
                match suffix {
                    Ok(suffix) if crate::servers::current().is_none() => {
                        name.strip_suffix(&suffix).unwrap_or(&name).to_owned()
                    }
                    _ => name,
                }
            })
            .filter(|role| !role.is_empty());
        manager.schemas = crate::placement::in_schema();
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

    /// The same manager for the schemas tenants have.
    pub(crate) const fn for_schemas(mut self) -> Self {
        self.schemas = true;
        self
    }

    /// `databases`, or `schemas` when it manages those.
    const fn either(&self, databases: &'static str, schemas: &'static str) -> &'static str {
        if self.schemas { schemas } else { databases }
    }

    /// The statement that makes `database`, a checked name: nothing in it can end the quotes.
    fn create_statement(&self, database: &str) -> String {
        format!(
            "CREATE {} \"{database}\"",
            self.either("DATABASE", "SCHEMA")
        )
    }

    /// The connection its statements run on.
    pub(crate) fn admin(&self) -> &Connection {
        &self.admin
    }

    /// Drop `database` in one attempt, sent on `session` when there is one.
    pub(crate) async fn drop_on(
        &self,
        session: Option<&Connection>,
        database: &str,
    ) -> laravel::Result<()> {
        self.check("drop", database)?;
        if self.schemas {
            return self
                .drop_schema(session.unwrap_or(&self.admin), database)
                .await;
        }
        crate::session::drop_database(
            session.unwrap_or(&self.admin),
            database,
            format!("DROP DATABASE \"{database}\" WITH (FORCE)"),
            self.exists(database),
        )
        .await
    }

    /// Drop the schema `schema` with all it holds, in a transaction, which is never sent again. Its
    /// tables may be in use, and no session is ended for it: it waits a while, and the caller tries
    /// again.
    async fn drop_schema(&self, session: &Connection, schema: &str) -> laravel::Result<()> {
        let dropped = async {
            let mut transaction = session.begin().await?;
            transaction
                .query(AssertSqlSafe(format!(
                    "SET LOCAL lock_timeout = '3s'; DROP SCHEMA \"{schema}\" CASCADE"
                )))
                .unprepared()
                .await?;
            transaction.commit().await
        }
        .await;
        match dropped {
            Err(error) if laravel::db::is_lost_connection(&error) => {
                self.admin.disconnect();
                if self.exists(schema).await? {
                    return Err(error.context(format!(
                        "the connection was lost while the schema {schema} was dropped, and it \
                         exists: it wasn't dropped, or it was made again since"
                    )));
                }
                Ok(())
            }
            dropped => dropped,
        }
    }

    /// `database`'s OID, which no other database ever has while it exists, or `None` when it
    /// doesn't.
    pub(crate) async fn oid(&self, database: &str) -> laravel::Result<Option<i64>> {
        check_database_name(database, Driver::Postgres)?;
        self.admin
            .query(self.either(
                "SELECT oid::bigint FROM pg_database WHERE datname = $1::text",
                "SELECT oid::bigint FROM pg_namespace WHERE nspname = $1::text",
            ))
            .bind(database)
            .scalar::<i64>()
            .await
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
            .query(self.either(
                "SELECT pg_database_size(datname)::bigint FROM pg_database WHERE datname = $1::text",
                "SELECT (SELECT coalesce(sum(pg_total_relation_size(c.oid)), 0)::bigint \
                 FROM pg_class c WHERE c.relnamespace = n.oid AND c.relkind IN ('r', 'm', 'S')) \
                 FROM pg_namespace n WHERE n.nspname = $1::text",
            ))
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
            .query(self.either(
                "SELECT datname::text AS name FROM pg_database \
                 WHERE left(datname, length($1::text)) = $1::text ORDER BY datname",
                "SELECT nspname::text AS name FROM pg_namespace \
                 WHERE left(nspname, length($1::text)) = $1::text ORDER BY nspname",
            ))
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
                 WHERE left(datname, length($1::text)) = $1::text ORDER BY datname",
            )
            .bind(pending.clone())
            .select()
            .await?;
        rows.iter()
            .map(|row| row.try_get::<String>("name"))
            .collect()
    }

    /// Rename `from`, the scratch database `tenants:restore` loaded a backup into, to the tenant
    /// database `to`, sent once, on `session`. Both must be under the prefix; `from`'s name after it must be one no tenant
    /// key gives, and `to`'s one a key gives: the only other rename the package makes.
    pub(crate) async fn rename_restored(
        &self,
        session: &Connection,
        from: &str,
        to: &str,
    ) -> laravel::Result<()> {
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
        crate::session::rows_once(session, rename_statement(from, to))
            .await
            .map(drop)
    }

    /// Rename `from`, a name only this process uses, to `to`. When the connection is lost and `to`
    /// is then the database that was `from`, the rename had run.
    async fn rename(&self, from: &str, to: &str) -> laravel::Result<()> {
        let oid = self.oid(from).await?;
        let (renamed, again) = crate::session::send(&self.admin, rename_statement(from, to)).await;
        match renamed {
            Err(error)
                if again && is_missing(&error) && oid.is_some() && self.oid(to).await? == oid =>
            {
                Ok(())
            }
            renamed => renamed,
        }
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
        match self.rename(from, to).await {
            Ok(()) => Ok(()),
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
    /// Make `database`, sent once, on `session`, and close it.
    pub(crate) async fn create_on(
        &self,
        session: &Connection,
        database: &str,
    ) -> laravel::Result<()> {
        self.check("create", database)?;
        crate::session::rows_once(session, self.create_statement(database)).await?;
        self.close_or_drop(Some(session), database).await
    }

    /// Close `database`, which was just made: PostgreSQL lets every role connect to a new one
    /// (`PUBLIC` holds `CONNECT` and `TEMPORARY`), and nothing may leave it open. Its owner keeps
    /// both; the template connection's role, which tenant connections use without per-tenant
    /// roles, gets them back. If it can't be closed it's dropped again, on the session that made
    /// it when there is one.
    async fn close_or_drop(
        &self,
        session: Option<&Connection>,
        database: &str,
    ) -> laravel::Result<()> {
        let Err(error) = self.close_new(database).await else {
            return Ok(());
        };
        let dropped = retry_while_in_use(DROP_BACKOFF, || self.drop_on(session, database)).await;
        Err(match dropped {
            Ok(()) => error.context(format!(
                "the new database {database} couldn't be closed to PUBLIC, so it was dropped again"
            )),
            Err(dropped) => laravel::Error::new(
                500,
                LeftOpen(format!(
                    "the new database {database} couldn't be closed to PUBLIC ({error}), and \
                     COULDN'T BE DROPPED again ({dropped}); every role may connect to it until \
                     it's dropped: `DROP DATABASE \"{database}\" WITH (FORCE)`"
                )),
            ),
        })
    }

    /// The error for `database`, which exists after the reply to creating it was lost. Closed
    /// first, as a new one is: this call may have made it.
    pub(crate) async fn maybe_made(&self, database: &str) -> laravel::Error {
        match self.close_new(database).await {
            Ok(()) => super::maybe_created_error(database),
            Err(error) => laravel::Error::new(
                500,
                LeftOpen(format!(
                    "the connection was lost while the database {database} was created. It \
                     exists, but whether this call made it can't be told, so it wasn't dropped, \
                     and it couldn't be closed to PUBLIC ({error}): every role may connect to it \
                     until `REVOKE CONNECT, TEMPORARY ON DATABASE \"{database}\" FROM PUBLIC`"
                )),
            ),
        }
    }

    /// Revoke `PUBLIC`'s `CONNECT` and `TEMPORARY` on the new `database`, and give them to the
    /// template connection's role.
    async fn close_new(&self, database: &str) -> laravel::Result<()> {
        if self.schemas {
            // Nobody but its owner may use a new schema.
            if let Some(role) = &self.connect_role {
                self.admin
                    .query(AssertSqlSafe(grant_schema_if_role_exists(database, role)))
                    .unprepared()
                    .await?;
            }
            return Ok(());
        }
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
    grant_on_if_role_exists(&format!("{privileges} ON DATABASE"), database, role)
}

/// [`grant_if_role_exists`] for all of the schema `schema`.
fn grant_schema_if_role_exists(schema: &str, role: &str) -> String {
    grant_on_if_role_exists("USAGE, CREATE ON SCHEMA", schema, role)
}

fn grant_on_if_role_exists(privileges: &str, database: &str, role: &str) -> String {
    let literal = |value: &str| format!("'{}'", value.replace('\'', "''"));
    format!(
        "DO $tenancy_grant$ BEGIN IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = {role}) THEN \
         EXECUTE format('GRANT {privileges} %I TO %I', {database}, {role}); \
         END IF; END $tenancy_grant$",
        role = literal(role).replace("$tenancy_grant$", ""),
        database = literal(database),
    )
}

/// The SQLSTATE of a database error.
fn sqlstate(error: &laravel::Error) -> Option<String> {
    crate::session::code(error).map(str::to_owned)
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

/// Both names are validated as ASCII letters, digits, `_` and `-`, so quoting can't be escaped.
fn rename_statement(from: &str, to: &str) -> String {
    format!("ALTER DATABASE \"{from}\" RENAME TO \"{to}\"")
}

/// The database doesn't exist (`3D000`).
fn is_missing(error: &laravel::Error) -> bool {
    sqlstate(error).as_deref() == Some("3D000")
}

/// The database (`42P04`) or schema (`42P06`) exists, or another session was creating it at the same moment (a
/// unique violation in the catalog).
fn is_duplicate(error: &laravel::Error) -> bool {
    matches!(sqlstate(error).as_deref(), Some("42P04" | "42P06"))
        || laravel::db::is_unique_violation(error)
}

impl TenantDatabaseManager for PostgresDatabaseManager {
    async fn create(&self, database: &str) -> laravel::Result<()> {
        self.check("create", database)?;
        // The name is validated as ASCII letters, digits, `_` and `-`, so quoting it can't be
        // escaped.
        let (made, again) =
            crate::session::send(&self.admin, self.create_statement(database)).await;
        match made {
            Ok(()) => self.close_or_drop(None, database).await,
            // It exists, but whether the first try made it can't be told.
            Err(error) if again && is_duplicate(&error) => Err(self.maybe_made(database).await),
            Err(error) => Err(error),
        }
    }

    async fn drop(&self, database: &str) -> laravel::Result<()> {
        retry_while_in_use(DROP_BACKOFF, || self.drop_on(None, database)).await
    }

    async fn exists(&self, database: &str) -> laravel::Result<bool> {
        check_database_name(database, Driver::Postgres)?;
        let found = self
            .admin
            .query(self.either(
                "SELECT 1 FROM pg_database WHERE datname = $1::text",
                "SELECT 1 FROM pg_namespace WHERE nspname = $1::text",
            ))
            .bind(database)
            .scalar::<i32>()
            .await?;
        Ok(found.is_some())
    }
}

/// The waits between attempts at a forced drop that failed because another session was
/// connected: five attempts over about 1.5 seconds.
pub(crate) const DROP_BACKOFF: [std::time::Duration; 4] = [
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
    attempt: F,
) -> laravel::Result<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = laravel::Result<()>>,
{
    retry_while(backoff, is_in_use, attempt).await
}

/// [`retry_while_in_use`]'s loop, retrying while `retry` says an error should be.
async fn retry_while<F, Fut>(
    backoff: impl IntoIterator<Item = std::time::Duration>,
    retry: impl Fn(&laravel::Error) -> bool,
    mut attempt: F,
) -> laravel::Result<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = laravel::Result<()>>,
{
    let mut waits = backoff.into_iter();
    loop {
        match attempt().await {
            Err(error) if retry(&error) => match waits.next() {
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
pub(crate) fn is_in_use(error: &laravel::Error) -> bool {
    crate::session::server_error(error)
        .is_some_and(|server| in_use(server.code.as_deref(), &server.message))
}

/// [`is_in_use`]'s verdict on a server error's SQLSTATE and message.
fn in_use(code: Option<&str>, message: &str) -> bool {
    match code {
        // Also a schema's drop that waited for its tables in vain (`lock_timeout`).
        Some("55006" | "55P03") => true,
        Some("42501") => message.contains("terminate"),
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

    use super::{in_use as refused_in_use, retry_while};

    /// What the server says when the drop can't end another role's session, as a stand-in: the
    /// loop is tested with its own predicate, and the server's codes by `in_use` below.
    fn in_use() -> laravel::Error {
        laravel::Error::msg("permission denied to terminate process")
    }

    fn retry_while_in_use<F, Fut>(
        backoff: impl IntoIterator<Item = Duration>,
        attempt: F,
    ) -> impl std::future::Future<Output = laravel::Result<()>>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = laravel::Result<()>>,
    {
        retry_while(
            backoff,
            |error: &laravel::Error| refused_in_use(Some("42501"), &error.to_string()),
            attempt,
        )
    }

    #[test]
    fn in_use_is_read_from_the_code_and_message() {
        assert!(refused_in_use(
            Some("55006"),
            "database is being accessed by other users"
        ));
        assert!(refused_in_use(
            Some("42501"),
            "permission denied to terminate process"
        ));
        assert!(!refused_in_use(
            Some("42501"),
            "permission denied for table x"
        ));
        assert!(!refused_in_use(Some("42P01"), "terminate"));
        assert!(!refused_in_use(None, "terminate"));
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
