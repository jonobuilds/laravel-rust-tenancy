//! Shared helpers for the database tests, on every driver.
//!
//! `TENANCY_TEST_DRIVER` selects the driver: `postgres` (the default), `mysql` or `sqlite`. Every
//! suite runs unchanged on each; the helpers here translate the little SQL that differs.
//!
//! - PostgreSQL and MySQL tests read their server from `TENANCY_TEST_DATABASE_URL` only, such
//!   as `postgres://tenancy_test@127.0.0.1:5432/postgres` or
//!   `mysql://tenancy_test@127.0.0.1:3306/information_schema`. When it's unset they skip with a
//!   message, unless `CI=true`, where they fail.
//! - SQLite tests need no server: each test process makes a fresh temporary directory and works
//!   only in it.
//!
//! Every database the tests create is named `tenancy_test_*`, and the tests' database manager is
//! restricted to that prefix. Each run first sweeps leftover `tenancy_test_*` databases, and each
//! test drops its databases even when it fails.

#![allow(dead_code)]

use std::future::Future;
use std::io::Write as _;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicU32, Ordering};

use futures_util::FutureExt as _;
use laravel::Application;
use laravel::config::database::ConnectionConfig;
use laravel::config::{Config, Env, cache, queue, workflow};
use laravel::db::AssertSqlSafe;
use laravel::foundation::ApplicationBuilder;
use laravel::time::ToSpan as _;
use laravel_rust_tenancy::database::{
    AnyDatabaseManager, MySqlDatabaseManager, PostgresDatabaseManager, SqliteDatabaseManager,
    TenantDatabaseManager,
};
use laravel_rust_tenancy::{Mode, TenancyConfig, TenancyServiceProvider, Tenant, TenantKey};

/// The variable that names the test server.
pub const URL_VAR: &str = "TENANCY_TEST_DATABASE_URL";

/// The prefix of every database the tests create, and the only prefix they may drop.
pub const PREFIX: &str = "tenancy_test_";

/// The central connection's name in test applications.
pub const CENTRAL: &str = "central";

/// The variable that selects the driver.
pub const DRIVER_VAR: &str = "TENANCY_TEST_DRIVER";

/// The driver the tests run against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestDriver {
    Postgres,
    MySql,
    Sqlite,
}

/// The driver `TENANCY_TEST_DRIVER` selects.
///
/// # Panics
///
/// Panics on a value other than `postgres`, `mysql` or `sqlite`.
pub fn driver() -> TestDriver {
    match std::env::var(DRIVER_VAR).as_deref() {
        Err(_) | Ok("" | "postgres") => TestDriver::Postgres,
        Ok("mysql") => TestDriver::MySql,
        Ok("sqlite") => TestDriver::Sqlite,
        Ok(other) => panic!("{DRIVER_VAR}={other}: expected postgres, mysql or sqlite"),
    }
}

/// The prefix of every SQLite test directory under the system's temporary directory.
const SQLITE_DIR_PREFIX: &str = "laravel_rust_tenancy_";

/// The file in each SQLite test directory its process holds locked while it runs.
const SQLITE_DIR_LOCK: &str = ".in-use";

/// This process's SQLite directory: fresh, empty, and the only place SQLite tests touch.
///
/// A test process can't remove its own directory (the harness exits without running
/// destructors), so each one holds a lock on a file in it, and the first call in every process
/// removes the directories of processes that have finished: those whose lock is free.
pub fn sqlite_dir() -> std::path::PathBuf {
    static DIR: std::sync::OnceLock<(std::path::PathBuf, std::fs::File)> =
        std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        sweep_finished_sqlite_dirs();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("{SQLITE_DIR_PREFIX}{}_{nanos}", std::process::id()));
        std::fs::create_dir(&dir).expect("creating the SQLite test directory");
        let lock = std::fs::File::create(dir.join(SQLITE_DIR_LOCK))
            .expect("creating the SQLite test directory's lock file");
        lock.lock().expect("locking the SQLite test directory");
        (
            std::fs::canonicalize(dir).expect("canonicalising the SQLite test directory"),
            lock,
        )
    })
    .0
    .clone()
}

/// Remove the SQLite test directories of finished processes, and nothing else: a directory (not
/// a link) named as [`sqlite_dir`] names them (`laravel_rust_tenancy_{pid}_{nanos}`), holding
/// the suite's lock file (a plain file) whose lock is free, at least a minute old, so a
/// directory another process is still setting up is left alone. A directory with no lock file
/// is never removed, whoever made it.
fn sweep_finished_sqlite_dirs() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    let minute = std::time::Duration::from_secs(60);
    for entry in entries.flatten() {
        let path = entry.path();
        let ours = entry.file_name().to_str().is_some_and(is_suite_dir_name);
        let old = entry
            .metadata()
            .ok()
            .filter(std::fs::Metadata::is_dir)
            .and_then(|metadata| metadata.modified().ok())
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age >= minute);
        if !ours || !old {
            continue;
        }
        let lock_file = path.join(SQLITE_DIR_LOCK);
        let finished = std::fs::symlink_metadata(&lock_file)
            .is_ok_and(|metadata| metadata.is_file())
            && std::fs::File::open(&lock_file).is_ok_and(|lock| lock.try_lock().is_ok());
        if finished {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

/// Whether `name` is one [`sqlite_dir`] makes: the prefix, a process id, `_`, and nanoseconds.
fn is_suite_dir_name(name: &str) -> bool {
    name.strip_prefix(SQLITE_DIR_PREFIX)
        .and_then(|rest| rest.split_once('_'))
        .is_some_and(|(pid, nanos)| {
            [pid, nanos]
                .iter()
                .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
        })
}

/// The URL of the SQLite file `stem.sqlite` in [`sqlite_dir`].
fn sqlite_url(stem: &str, create: bool) -> String {
    let mode = if create { "?mode=rwc" } else { "" };
    format!("sqlite://{}/{stem}.sqlite{mode}", sqlite_dir().display())
}

/// A URL nothing listens on, for the selected driver. Connections are lazy, so tests that never
/// query can use it. On SQLite it's a file that doesn't exist and isn't created.
pub fn unreachable_url() -> String {
    match driver() {
        TestDriver::Postgres => "postgres://tenancy@127.0.0.1:1/tenancy_unreachable".into(),
        TestDriver::MySql => "mysql://tenancy@127.0.0.1:1/tenancy_unreachable".into(),
        TestDriver::Sqlite => sqlite_url("tenancy_unreachable", false),
    }
}

/// The test server's URL, or `None` after printing why the test is skipped. On SQLite, the
/// central file in this process's directory, created on first use.
///
/// # Panics
///
/// Panics when the variable is unset and `CI=true`.
pub fn database_url(test: &str) -> Option<String> {
    if driver() == TestDriver::Sqlite {
        return Some(sqlite_url("central", true));
    }
    match std::env::var(URL_VAR) {
        Ok(url) if !url.is_empty() => Some(url),
        _ if std::env::var("CI").as_deref() == Ok("true") => {
            panic!("{URL_VAR} must be set when CI=true; `{test}` needs a database server")
        }
        _ => {
            // Written to stderr directly, so the test harness doesn't capture it.
            let _ = writeln!(
                std::io::stderr(),
                "SKIPPED {test}: set {URL_VAR} to a {:?} URL to run database tests",
                driver()
            );
            None
        }
    }
}

/// A tenant whose key is its name.
#[derive(Clone, Debug, PartialEq)]
pub struct Team(pub String);

impl Tenant for Team {
    fn tenant_key(&self) -> String {
        self.0.clone()
    }
}

/// A tenant key unique to this process and call, starting with `label`.
pub fn unique_key(label: &str) -> String {
    static NEXT: AtomicU32 = AtomicU32::new(1);
    format!(
        "{label}_{}_{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// Point every database-backed framework driver at the connection `name`.
/// Makes the package's in-memory `TenantStore` (`tenancy-memory`) the default cache store, as the
/// boot check requires in either mode.
pub fn tenant_cache_store(config: &mut Config) {
    config.cache.add_store(
        "tenant",
        cache::StoreConfig::custom(laravel_rust_tenancy::cache::MEMORY_DRIVER),
    );
    config.cache.default = "tenant".into();
}

pub fn pin_central(config: &mut Config, name: &str) {
    let name = Some(name.to_owned());
    config.session.connection.clone_from(&name);
    for store in config.cache.stores.values_mut() {
        if let cache::StoreConfig::Database(store) = store {
            store.connection.clone_from(&name);
        }
    }
    for connection in config.queue.connections.values_mut() {
        if let queue::ConnectionConfig::Database(connection) = connection {
            connection.connection.clone_from(&name);
        }
    }
    if let queue::FailedJobs::Database(failed) = &mut config.queue.failed {
        failed.connection.clone_from(&name);
    }
    config.queue.batches.connection.clone_from(&name);
    config.features.connection.clone_from(&name);
    for store in config.workflow.stores.values_mut() {
        if let workflow::StoreConfig::Database(store) = store {
            store.connection.clone_from(&name);
        }
    }
}

/// A database-per-tenant application on `url`, with `central` and `tenant_template` connections,
/// every framework driver pinned to `central`, and the `tenancy_test_` database prefix.
pub fn database_app(
    url: &str,
    configure: impl FnOnce(&mut TenancyConfig) + 'static,
) -> Application {
    database_builder(url, configure).create()
}

/// [`database_app`] before `create`, to add routes.
pub fn database_builder(
    url: &str,
    configure: impl FnOnce(&mut TenancyConfig) + 'static,
) -> ApplicationBuilder {
    database_builder_on(url, url, configure)
}

/// [`database_builder`] with the `central` connection on `central_url` instead, such as a
/// `tenancy_test_*` database a test may write to. `tenant_template` stays on `url`.
pub fn database_builder_on(
    url: &str,
    central_url: &str,
    configure: impl FnOnce(&mut TenancyConfig) + 'static,
) -> ApplicationBuilder {
    let (url, central_url) = (url.to_owned(), central_url.to_owned());
    let url_is_reachable = url != unreachable_url();
    Application::configure()
        .replace_env(Env::from_iter([("APP_ENV", "testing")]))
        .with_providers(|providers| {
            providers.add(TenancyServiceProvider);
        })
        .with_config(move |config, _env| {
            let connection = |url: String| {
                let mut connection = ConnectionConfig::new(url).acquire_timeout(5.seconds());
                connection.max_connections = 4;
                connection
            };
            config.database.default = CENTRAL.into();
            config
                .database
                .add_connection(CENTRAL, connection(central_url));
            config
                .database
                .add_connection("tenant_template", connection(url));
            pin_central(config, CENTRAL);
            // The boot check refuses a default cache store that doesn't keep tenants apart.
            config.cache.add_store(
                "tenant",
                cache::StoreConfig::custom(laravel_rust_tenancy::cache::MEMORY_DRIVER),
            );
            config.cache.default = "tenant".into();

            let tenancy = config.section_mut::<TenancyConfig>();
            tenancy.mode = Mode::Database;
            tenancy.central_connection = Some(CENTRAL.into());
            tenancy.database_prefix = PREFIX.into();
            if driver() == TestDriver::Sqlite {
                tenancy.sqlite_directory = Some(sqlite_dir());
            }
            // Apps on the unreachable URL register connections without ever connecting.
            tenancy.verify_tenant_database = url_is_reachable;
            tenancy.check_tenant_readiness = url_is_reachable;
            configure(tenancy);
        })
}

/// `url` for `database`, logging in as `user` with `password`. Every byte of the password but
/// letters and digits is percent-encoded: `Url::set_password` leaves `%` as it is and the driver
/// decodes the URL, so a server-generated MySQL password holding `%41` would arrive as another
/// password, and be refused. The package does the same (`connections::with_credentials`).
pub fn url_logging_in(url: &str, database: &str, user: &str, password: &str) -> String {
    use std::fmt::Write as _;
    let encoded = password.bytes().fold(String::new(), |mut encoded, byte| {
        if byte.is_ascii_alphanumeric() {
            encoded.push(char::from(byte));
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
        encoded
    });
    let mut parsed = url::Url::parse(&with_database_name(url, database)).unwrap();
    parsed.set_username(user).unwrap();
    parsed.set_password(Some(&encoded)).unwrap();
    parsed.into()
}

/// `url` with its database replaced by `database`. On SQLite, the URL of `database.sqlite` in
/// this process's directory.
pub fn with_database_name(url: &str, database: &str) -> String {
    if driver() == TestDriver::Sqlite {
        return sqlite_url(database, false);
    }
    let mut url = url::Url::parse(url).expect("a URL");
    url.set_path(&format!("/{database}"));
    url.into()
}

/// The database a test URL names: its path, or on SQLite the file's stem.
pub fn url_database(url: &str) -> String {
    let parsed = url::Url::parse(url).expect("a URL");
    let path = parsed.path().trim_start_matches('/');
    if driver() == TestDriver::Sqlite {
        let file = std::path::Path::new(path);
        return file
            .file_stem()
            .and_then(|stem| stem.to_str())
            .expect("an SQLite file")
            .to_owned();
    }
    path.to_owned()
}

/// What a registered connection points at: a URL, or an SQLite file's path.
pub fn connection_target(connection: &str) -> String {
    match laravel::db::manager()
        .configuration(connection)
        .expect("a configured connection")
        .source
    {
        laravel::config::database::Source::Url(url) => url,
        laravel::config::database::Source::Sqlite(options) => {
            options.filename.display().to_string()
        }
        _ => panic!("expected a URL or SQLite source"),
    }
}

/// A manager for the selected driver, through an admin connection on `url` (SQLite: in this
/// process's directory), restricted to [`PREFIX`].
pub fn admin_manager(url: &str) -> (AnyDatabaseManager, Option<laravel::db::Connection>) {
    if driver() == TestDriver::Sqlite {
        let manager = SqliteDatabaseManager::new(sqlite_dir())
            .and_then(|manager| manager.restrict_to_prefix(PREFIX))
            .expect("an SQLite manager");
        return (AnyDatabaseManager::Sqlite(manager), None);
    }
    let admin = laravel::db::manager()
        .connect(ConnectionConfig::new(url))
        .expect("the test URL is a database URL");
    let manager = match driver() {
        TestDriver::Postgres => PostgresDatabaseManager::new(admin.clone())
            .and_then(|manager| manager.restrict_to_prefix(PREFIX))
            .map(AnyDatabaseManager::Postgres),
        _ => MySqlDatabaseManager::new(admin.clone())
            .and_then(|manager| manager.restrict_to_prefix(PREFIX))
            .map(AnyDatabaseManager::MySql),
    }
    .expect("an admin connection for the selected driver");
    (manager, Some(admin))
}

/// Create the `tenancy_test_*` database `name` through an admin connection on `url`, run
/// `body`, then drop it, even when `body` panics. For a central database a test writes to.
pub async fn with_database<Fut>(url: &str, name: &str, body: Fut)
where
    Fut: Future<Output = ()>,
{
    sweep(url).await;
    let (manager, admin) = admin_manager(url);

    manager
        .create(name)
        .await
        .unwrap_or_else(|error| panic!("creating {name}: {error}"));
    // Boxed: the framework's query futures are large in debug builds, and a test thread's stack
    // is small.
    let outcome = AssertUnwindSafe(Box::pin(body)).catch_unwind().await;
    // The body may have dropped the database itself, as the drop-database tests do.
    let exists = manager.exists(name).await.unwrap_or(true);
    if let Err(error) = if exists {
        manager.drop(name).await
    } else {
        Ok(())
    } {
        let _ = writeln!(std::io::stderr(), "failed to drop {name}: {error}");
    }
    if let Some(admin) = admin {
        admin.close().await;
    }
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

/// The test server's URL, or [`unreachable_url`] when it's unset, for building applications
/// before a test decides whether to skip. On SQLite, the central file.
pub fn url_or_unreachable() -> String {
    if driver() == TestDriver::Sqlite {
        return sqlite_url("central", true);
    }
    std::env::var(URL_VAR)
        .ok()
        .filter(|url| !url.is_empty())
        .unwrap_or_else(unreachable_url)
}

/// Drop every leftover `tenancy_test_*` database, once per test process. The example
/// application uses its own names (`tenancy_example`, `example_tenant_*`), so nothing else
/// shares the prefix.
pub async fn sweep(url: &str) {
    static SWEPT: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();

    SWEPT
        .get_or_init(|| async {
            let (manager, admin) = admin_manager(url);
            let leftovers: Vec<String> = match (&admin, driver()) {
                (Some(admin), TestDriver::Postgres) => {
                    names(admin, "SELECT datname AS name FROM pg_database").await
                }
                (Some(admin), _) => {
                    names(
                        admin,
                        "SELECT SCHEMA_NAME AS name FROM information_schema.SCHEMATA",
                    )
                    .await
                }
                (None, _) => std::fs::read_dir(sqlite_dir())
                    .expect("reading the SQLite test directory")
                    .filter_map(|entry| {
                        let name = entry.ok()?.file_name().into_string().ok()?;
                        name.strip_suffix(".sqlite").map(str::to_owned)
                    })
                    .collect(),
            }
            .into_iter()
            .filter(|name| name.starts_with(PREFIX))
            .collect();

            // On MySQL, a leftover central database may list per-tenant users
            // (`mysql_tenant_users`) a test didn't get to drop: drop them first. Only users the
            // tests made are listed there, all named `tenancy_test_…`.
            if let (Some(admin), TestDriver::MySql) = (&admin, driver()) {
                for name in &leftovers {
                    drop_listed_users(admin, name).await;
                }
                // And any other `tenancy_test_u…` account a run left behind, as the server
                // lists them. A test binary's tests start only after this sweep.
                drop_leftover_mysql_users(admin).await;
            }
            for name in &leftovers {
                manager
                    .drop(name)
                    .await
                    .expect("dropping a leftover test database");
            }
            // On PostgreSQL, per-tenant roles (`tenant_database_users`) a test didn't get to
            // drop: only `tenancy_test_u…`, as the tests name them, and only once their
            // databases are gone, so they hold nothing. A server whose test role can't create
            // roles has none.
            if let (Some(admin), TestDriver::Postgres) = (&admin, driver()) {
                drop_leftover_postgres_roles(admin).await;
            }
            if !leftovers.is_empty() {
                let _ = writeln!(
                    std::io::stderr(),
                    "swept {} leftover test databases: {}",
                    leftovers.len(),
                    leftovers.join(", ")
                );
            }
            if let Some(admin) = admin {
                admin.close().await;
            }
        })
        .await;
}

/// The MySQL accounts named like the per-tenant users the tests make (`tenancy_test_u…`), as
/// `information_schema.USER_ATTRIBUTES` lists them to a user with `CREATE USER`. Empty when the
/// test user can't see other accounts (no `CREATE USER`), where the tests can't make any either.
pub async fn leftover_mysql_users(admin: &laravel::db::Connection) -> Vec<(String, String)> {
    let listed = admin
        .query(
            "SELECT USER AS name, HOST AS host FROM information_schema.USER_ATTRIBUTES \
             WHERE USER LIKE 'tenancy\\_test\\_u%'",
        )
        .select()
        .await;
    let Ok(rows) = listed else {
        return Vec::new();
    };
    rows.iter()
        .filter_map(|row| {
            let user = row.try_get::<String>("name").ok()?;
            let host = row.try_get::<String>("host").ok()?;
            let safe = |text: &str| {
                text.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'%' | b'.' | b'-'))
            };
            (user.starts_with(PREFIX) && safe(&user) && safe(&host)).then_some((user, host))
        })
        .collect()
}

/// Drop every account [`leftover_mysql_users`] lists, and say which.
async fn drop_leftover_mysql_users(admin: &laravel::db::Connection) {
    let leftovers = leftover_mysql_users(admin).await;
    for (user, host) in &leftovers {
        let _ = admin
            .query(AssertSqlSafe(format!(
                "DROP USER IF EXISTS '{user}'@'{host}'"
            )))
            .unprepared()
            .await;
    }
    if !leftovers.is_empty() {
        let _ = writeln!(
            std::io::stderr(),
            "swept {} leftover test MySQL users: {}",
            leftovers.len(),
            leftovers
                .iter()
                .map(|(user, _)| user.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
}

/// Drop the MySQL users listed in `database`'s `tenant_database_users` table, if it has one.
async fn drop_listed_users(admin: &laravel::db::Connection, database: &str) {
    let listed = admin
        .query(AssertSqlSafe(format!(
            "SELECT username AS name FROM `{database}`.tenant_database_users"
        )))
        .select()
        .await;
    let Ok(rows) = listed else {
        return;
    };
    for row in rows {
        let Ok(user) = row.try_get::<String>("name") else {
            continue;
        };
        if !user.starts_with(PREFIX)
            || !user.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            continue;
        }
        let _ = admin
            .query(AssertSqlSafe(format!("DROP USER IF EXISTS '{user}'@'%'")))
            .unprepared()
            .await;
        let _ = writeln!(std::io::stderr(), "swept leftover test MySQL user {user}");
    }
}

/// Drop the `tenancy_test_u…` roles a run left on a PostgreSQL server, logins first.
async fn drop_leftover_postgres_roles(admin: &laravel::db::Connection) {
    let roles = names(
        admin,
        "SELECT rolname::text AS name FROM pg_roles WHERE rolname LIKE 'tenancy\\_test\\_u%' \
         ORDER BY length(rolname) DESC, rolname",
    )
    .await;
    for role in &roles {
        let _ = admin
            .query(AssertSqlSafe(format!("DROP ROLE IF EXISTS \"{role}\"")))
            .unprepared()
            .await;
    }
    if !roles.is_empty() {
        let _ = writeln!(
            std::io::stderr(),
            "swept {} leftover test roles",
            roles.len()
        );
    }
}

async fn names(admin: &laravel::db::Connection, sql: &'static str) -> Vec<String> {
    admin
        .query(sql)
        .select()
        .await
        .expect("listing databases")
        .iter()
        .map(|row| row.try_get::<String>("name").expect("a database name"))
        .collect()
}

/// Create a database for each label, run `body` with the tenants, then drop the databases,
/// even when `body` panics.
pub async fn with_tenants<F, Fut>(url: &str, labels: &[&str], body: F)
where
    F: FnOnce(Vec<Team>) -> Fut,
    Fut: Future<Output = ()>,
{
    let keys = labels.iter().map(|label| unique_key(label)).collect();
    with_keys(url, keys, body).await;
}

/// [`with_tenants`] for exact keys, such as keys an application's config names in advance.
pub async fn with_keys<F, Fut>(url: &str, keys: Vec<String>, body: F)
where
    F: FnOnce(Vec<Team>) -> Fut,
    Fut: Future<Output = ()>,
{
    sweep(url).await;

    let manager = AnyDatabaseManager::from_config().expect("the test application's manager");
    assert_eq!(
        manager.prefix(),
        Some(PREFIX),
        "tests must restrict the manager to {PREFIX}"
    );
    let config = laravel::config();
    let tenancy = config.section::<TenancyConfig>();

    let teams: Vec<Team> = keys.into_iter().map(Team).collect();
    let mut created = Vec::new();
    let mut failure = None;
    for team in &teams {
        let name = database_name(tenancy, &team.0);
        match manager.create(&name).await {
            Ok(()) => {
                mark_ready(url, &name).await;
                created.push(name);
            }
            Err(error) => {
                let message = format!("creating {name}: {error}");
                let _ = writeln!(std::io::stderr(), "{message}");
                failure = Some(message);
                break;
            }
        }
    }

    let outcome = match failure {
        Some(failure) => Err(Box::new(failure) as Box<dyn std::any::Any + Send>),
        None => AssertUnwindSafe(Box::pin(body(teams))).catch_unwind().await,
    };

    for name in created {
        if let Err(error) = manager.drop(&name).await {
            let _ = writeln!(std::io::stderr(), "failed to drop {name}: {error}");
        }
    }
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

/// A connection to the tenant database `name` that bypasses tenancy, for inspecting a tenant
/// that isn't ready. Close it when done.
pub fn direct_connection(url: &str, name: &str) -> laravel::db::Connection {
    laravel::db::manager()
        .connect(ConnectionConfig::new(with_database_name(url, name)))
        .expect("a connection to the tenant database")
}

/// Mark the tenant database `name` provisioned, as an application does for a database it made
/// itself, so requests may enter it.
pub async fn mark_ready(url: &str, name: &str) {
    let connection = laravel::db::manager()
        .connect(ConnectionConfig::new(with_database_name(url, name)))
        .expect("a connection to the tenant database");
    laravel_rust_tenancy::provisioning::mark_ready(&connection)
        .await
        .unwrap_or_else(|error| panic!("marking {name} ready: {error}"));
    connection.close().await;
}

/// A key that is the same for every call in this process, for databases an application's
/// config must name before the test runs.
pub fn process_key(label: &str) -> String {
    format!("{label}_{}", std::process::id())
}

/// `key`'s database name under the selected driver's limit.
pub fn database_name(tenancy: &TenancyConfig, key: &str) -> String {
    let driver = match driver() {
        TestDriver::Postgres => laravel::db::Driver::Postgres,
        TestDriver::MySql => laravel::db::Driver::MySql,
        TestDriver::Sqlite => laravel::db::Driver::Sqlite,
    };
    tenancy
        .database_name_for(&TenantKey::parse(key).expect("a valid key"), driver)
        .expect("a valid database name")
}

/// Whether the SQLite database `name` in [`sqlite_dir`] is in write-ahead-logging mode, as its
/// file header says (format versions 2 and 2, bytes 18 and 19), whatever any connection asks.
#[allow(dead_code, reason = "used by some test targets only")]
pub fn sqlite_file_is_wal(name: &str) -> bool {
    let path = sqlite_dir().join(format!("{name}.sqlite"));
    let bytes = std::fs::read(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    bytes.get(18..20) == Some(&[2, 2][..])
}

/// `sql`, written for PostgreSQL, in the selected driver's dialect. Translates what the tests
/// use and nothing more: `$N` placeholders, `BIGSERIAL PRIMARY KEY`, `TEXT` on MySQL (which
/// can't index it), double-quoted identifiers on MySQL, `::text` casts, `current_database()`,
/// and `pg_sleep(..)`. Quoted strings are left alone.
pub fn sql(sql: &str) -> String {
    let driver = driver();
    if driver == TestDriver::Postgres {
        return sql.to_owned();
    }
    let mut sql = sql.to_owned();
    if driver == TestDriver::Sqlite {
        sql = sql.replace(
            "SELECT current_database()::text",
            &format!(
                "SELECT replace(replace(file, '{}/', ''), '.sqlite', '') FROM pragma_database_list WHERE name = 'main'",
                sqlite_dir().display()
            ),
        );
    }
    for (from, mysql, sqlite) in [
        (
            "BIGSERIAL PRIMARY KEY",
            "BIGINT AUTO_INCREMENT PRIMARY KEY",
            "INTEGER PRIMARY KEY AUTOINCREMENT",
        ),
        ("SELECT current_database()::text", "SELECT DATABASE()", ""),
        (
            "SELECT count(*)::text",
            "SELECT CAST(count(*) AS CHAR)",
            "SELECT CAST(count(*) AS TEXT)",
        ),
        ("SELECT 1::text", "SELECT '1'", "SELECT '1'"),
        ("SELECT pg_sleep(0.5)", "SELECT SLEEP(0.5)", SQLITE_SLEEP),
    ] {
        sql = sql.replace(
            from,
            if driver == TestDriver::MySql {
                mysql
            } else {
                sqlite
            },
        );
    }
    let mut out = String::with_capacity(sql.len());
    let mut chars = sql.chars().peekable();
    let mut in_string = false;
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_string = !in_string;
                out.push(c);
            }
            '$' if !in_string && chars.peek().is_some_and(char::is_ascii_digit) => {
                let mut index = String::new();
                while let Some(digit) = chars.peek().copied().filter(char::is_ascii_digit) {
                    index.push(digit);
                    chars.next();
                }
                out.push('?');
                if driver == TestDriver::Sqlite {
                    out.push_str(&index);
                }
            }
            '"' if !in_string && driver == TestDriver::MySql => out.push('`'),
            _ => out.push(c),
        }
    }
    if driver == TestDriver::MySql {
        out = replace_word(&out, "TEXT", "VARCHAR(255)");
        // A reserved word on MySQL, used as a column name by some tests.
        out = replace_word(&out, "database", "`database`");
    }
    out
}

/// `sql` with every whole-word, upper-case `word` outside strings replaced.
fn replace_word(sql: &str, word: &str, with: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut in_string = false;
    let bytes = sql.as_bytes();
    let mut index = 0;
    while index < sql.len() {
        let c = bytes[index];
        if c == b'\'' {
            in_string = !in_string;
        }
        let boundary_before =
            index == 0 || !(bytes[index - 1].is_ascii_alphanumeric() || bytes[index - 1] == b'_');
        let after = index + word.len();
        let boundary_after =
            after >= sql.len() || !(bytes[after].is_ascii_alphanumeric() || bytes[after] == b'_');
        if !in_string && boundary_before && sql[index..].starts_with(word) && boundary_after {
            out.push_str(with);
            index = after;
        } else {
            out.push(c as char);
            index += 1;
        }
    }
    out
}

/// About half a second of work on SQLite, which has no sleep function.
const SQLITE_SLEEP: &str = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 3000000) SELECT count(*) FROM c";

/// The applied tenant migrations recorded in the current database, with their batches. On MySQL
/// only rows marked `applied` count; see [`partially_applied`].
pub async fn applied_migrations() -> Vec<(String, i64)> {
    applied_migrations_on(&laravel::db::default_connection().expect("a default connection")).await
}

/// [`applied_migrations`] on `connection`.
pub async fn applied_migrations_on(connection: &laravel::db::Connection) -> Vec<(String, i64)> {
    let sql = if driver() == TestDriver::MySql {
        "SELECT migration, CAST(batch AS SIGNED) AS batch FROM tenant_migrations \
         WHERE status = 'applied' ORDER BY migration"
    } else {
        "SELECT migration, CAST(batch AS BIGINT) AS batch FROM tenant_migrations ORDER BY migration"
    };
    connection
        .query(sql)
        .select()
        .await
        .expect("reading tenant_migrations")
        .iter()
        .map(|row| {
            (
                row.try_get("migration").expect("migration"),
                row.try_get("batch").expect("batch"),
            )
        })
        .collect()
}

/// On MySQL, the tenant migrations recorded as started but not finished. Always empty elsewhere.
pub async fn partially_applied() -> Vec<String> {
    partially_applied_on(&laravel::db::default_connection().expect("a default connection")).await
}

/// [`partially_applied`] on `connection`.
pub async fn partially_applied_on(connection: &laravel::db::Connection) -> Vec<String> {
    if driver() != TestDriver::MySql {
        return Vec::new();
    }
    connection
        .query(
            "SELECT migration FROM tenant_migrations WHERE status <> 'applied' ORDER BY migration",
        )
        .select()
        .await
        .expect("reading tenant_migrations")
        .iter()
        .map(|row| row.try_get("migration").expect("migration"))
        .collect()
}

/// What repairing a partially applied MySQL migration ends with: deleting its row, so the next
/// run retries it. A no-op on drivers that roll back.
pub async fn forget_partial_migrations() {
    if driver() == TestDriver::MySql {
        execute("DELETE FROM tenant_migrations WHERE status <> 'applied'").await;
    }
}

/// Open sessions on the tenant database `database`, counted from the central connection. On
/// SQLite, which has no server, `1` while the tenant file's write-ahead log exists (SQLite
/// removes it when the last connection closes) and `0` after.
pub async fn sessions_on(database: &str) -> i64 {
    let sql = match driver() {
        TestDriver::Postgres => "SELECT count(*) FROM pg_stat_activity WHERE datname = $1",
        TestDriver::MySql => "SELECT COUNT(*) FROM information_schema.PROCESSLIST WHERE DB = ?",
        TestDriver::Sqlite => {
            let wal = sqlite_dir().join(format!("{database}.sqlite-wal"));
            return i64::from(wal.exists());
        }
    };
    laravel::db::connection(CENTRAL)
        .expect("the central connection")
        .query(sql)
        .bind(database)
        .scalar::<i64>()
        .await
        .expect("counting sessions")
        .unwrap_or_default()
}

/// SQL returning a count above zero when `table` exists in the current database.
pub fn table_exists_sql(table: &str) -> String {
    match driver() {
        TestDriver::Postgres => {
            format!("SELECT count(*) FROM pg_catalog.pg_class WHERE oid = to_regclass('{table}')")
        }
        TestDriver::MySql => format!(
            "SELECT COUNT(*) FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = '{table}'"
        ),
        TestDriver::Sqlite => {
            format!("SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = '{table}'")
        }
    }
}

/// Whether `table` exists in the current database.
pub async fn table_exists(table: &str) -> bool {
    laravel::db::default_connection()
        .expect("a default connection")
        .query(AssertSqlSafe(table_exists_sql(table)))
        .scalar::<i64>()
        .await
        .expect("checking a table")
        .unwrap_or(0)
        > 0
}

/// A fragment of the SQL the package runs to verify a new tenant connection.
pub fn verify_sql_fragment() -> &'static str {
    match driver() {
        TestDriver::Postgres => "current_database()",
        TestDriver::MySql => "SELECT DATABASE()",
        TestDriver::Sqlite => "SELECT file FROM pragma_database_list",
    }
}

/// The current database's name, as the server reports it (SQLite: the main file's stem).
pub async fn current_database() -> String {
    scalar("SELECT current_database()::text").await
}

/// `sql` (written for PostgreSQL, see [`sql`]) in the selected driver's dialect, ready for
/// `query`.
pub fn q(sql: &str) -> AssertSqlSafe<String> {
    AssertSqlSafe(self::sql(sql))
}

/// Start `sql` (written for PostgreSQL, see [`sql`]) on the current default connection.
pub fn query(sql: &str) -> laravel::db::Query<'static> {
    laravel::db::default_connection()
        .expect("a default connection")
        .query(AssertSqlSafe(self::sql(sql)))
}

/// Run `sql` on the current default connection and return its first column as a string.
pub async fn scalar(sql: &str) -> String {
    let translated = self::sql(sql);
    let connection = laravel::db::default_connection().expect("a default connection");
    let query = connection.query(AssertSqlSafe(translated.clone()));
    // SQLite and MySQL report some expressions as integers; read either.
    match query.scalar::<String>().await {
        Ok(Some(value)) => value,
        Ok(None) => panic!("{translated} returned no rows"),
        Err(_) => connection
            .query(AssertSqlSafe(translated.clone()))
            .scalar::<i64>()
            .await
            .unwrap_or_else(|error| panic!("{translated}: {error}"))
            .unwrap_or_else(|| panic!("{translated} returned no rows"))
            .to_string(),
    }
}

/// Run `sql` on the current default connection.
pub async fn execute(sql: &str) {
    let translated = self::sql(sql);
    laravel::db::default_connection()
        .expect("a default connection")
        .query(AssertSqlSafe(translated.clone()))
        .statement()
        .await
        .unwrap_or_else(|error| panic!("{translated}: {error}"));
}

/// Run `body`, then drop the databases of `keys` that exist, even when `body` panics. For
/// databases the code under test creates itself.
pub async fn with_cleanup<Fut>(url: &str, keys: &[String], body: Fut)
where
    Fut: Future<Output = ()>,
{
    sweep(url).await;
    let outcome = AssertUnwindSafe(Box::pin(body)).catch_unwind().await;

    let manager = AnyDatabaseManager::from_config().expect("the test application's manager");
    let config = laravel::config();
    let tenancy = config.section::<TenancyConfig>();
    for key in keys {
        let name = database_name(tenancy, key);
        match manager.exists(&name).await {
            Ok(true) => {
                if let Err(error) = manager.drop(&name).await {
                    let _ = writeln!(std::io::stderr(), "failed to drop {name}: {error}");
                }
            }
            Ok(false) => {}
            Err(error) => {
                let _ = writeln!(std::io::stderr(), "failed to check {name}: {error}");
            }
        }
    }
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

/// A database session of the test's own, outside the application's pools: what the tests
/// used `SQLx`'s native connections for (a tenant role logging in, a session holding a lock or a
/// transaction, a setup step as another account).
///
/// It is one connection from a private Laravel Rust database manager, with no query listeners
/// and no statement cache, so every statement runs on the same server session, in order. When
/// the server ends that session, the next statement fails, as a native connection's would; the
/// one after it would open a new session, so tests stop there.
pub struct Raw(laravel::db::Connection);

impl std::fmt::Debug for Raw {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Raw")
    }
}

impl Raw {
    /// Connect to `url` and log in.
    pub async fn connect(url: &str) -> Result<Self, String> {
        Self::from_config(ConnectionConfig::new(without_cache(url))).await
    }

    /// Connect with `config`, as one session of its own, and log in.
    pub async fn from_config(mut config: ConnectionConfig) -> Result<Self, String> {
        if let laravel::config::database::Source::Url(url) = &config.source {
            config.source = laravel::config::database::Source::Url(without_cache(url));
        }
        config.read = None;
        config.write = None;
        config.max_connections = 1;
        config.idle_timeout = None;
        config.max_lifetime = None;
        let connection = laravel::db::DatabaseManager::new(
            &laravel::config::database::Database::default(),
            std::env::temp_dir(),
        )
        .connect(config)
        .map_err(|error| error.to_string())?;
        let raw = Self(connection);
        raw.text("SELECT 1").await?;
        Ok(raw)
    }

    /// Run `sql`, one statement or several, as text.
    pub async fn run(&self, sql: impl Into<String>) -> Result<(), String> {
        self.0
            .query(AssertSqlSafe(sql.into()))
            .unprepared()
            .await
            .map(|_| ())
            .map_err(|error| server_message(&error))
    }

    /// The first column of the first row `sql` returns, as text (`None` for no row or NULL).
    pub async fn text(&self, sql: impl Into<String>) -> Result<Option<String>, String> {
        let row = self
            .0
            .query(AssertSqlSafe(sql.into()))
            .select_one()
            .await
            .map_err(|error| server_message(&error))?;
        Ok(row.and_then(|row| {
            row.try_get::<Option<String>>(0).ok().flatten().or_else(|| {
                row.try_get::<Option<i64>>(0)
                    .ok()
                    .flatten()
                    .map(|n| n.to_string())
            })
        }))
    }

    /// Every row `sql` returns.
    pub async fn rows(&self, sql: impl Into<String>) -> Result<Vec<laravel::db::Row>, String> {
        self.0
            .query(AssertSqlSafe(sql.into()))
            .select()
            .await
            .map(|rows| rows.into_iter().collect())
            .map_err(|error| server_message(&error))
    }

    /// The connection, for bound queries.
    pub fn connection(&self) -> &laravel::db::Connection {
        &self.0
    }

    /// Whether the session still answers.
    pub async fn alive(&self) -> bool {
        self.run("SELECT 1").await.is_ok()
    }

    /// End the session.
    pub async fn close(self) {
        self.0.close().await;
    }
}

/// The server's message for `error`, or the error's own text.
pub fn server_message(error: &laravel::Error) -> String {
    error
        .downcast_ref::<laravel::db::DatabaseError>()
        .map_or_else(
            || error.to_string(),
            |database| match database.as_server_error() {
                Some(server) => server.message.clone(),
                None => database.to_string(),
            },
        )
}

/// The server's code (PostgreSQL's SQLSTATE) for `error`, if the server answered.
pub fn server_code(error: &laravel::Error) -> Option<String> {
    error
        .downcast_ref::<laravel::db::DatabaseError>()
        .and_then(laravel::db::DatabaseError::as_server_error)
        .and_then(|server| server.code.clone())
}

/// `url` with Laravel Rust's statement cache off, for a [`Raw`] session.
fn without_cache(url: &str) -> String {
    if url.starts_with("sqlite:") {
        return url.to_owned();
    }
    let separator = if url.contains('?') { '&' } else { '?' };
    format!("{url}{separator}statement_cache_capacity=0")
}
