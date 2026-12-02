//! Shared helpers for the database-per-tenant tests.
//!
//! Database tests read their server from `TENANCY_TEST_DATABASE_URL` only. When it's unset they
//! skip with a message, unless `CI=true`, where they fail.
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
use laravel::foundation::ApplicationBuilder;
use laravel::time::ToSpan as _;
use laravel_rust_tenancy::database::{PostgresDatabaseManager, TenantDatabaseManager};
use laravel_rust_tenancy::{Mode, TenancyConfig, TenancyServiceProvider, Tenant, TenantKey};

/// The variable that names the test server.
pub const URL_VAR: &str = "TENANCY_TEST_DATABASE_URL";

/// The prefix of every database the tests create, and the only prefix they may drop.
pub const PREFIX: &str = "tenancy_test_";

/// The central connection's name in test applications.
pub const CENTRAL: &str = "central";

/// A URL nothing listens on. Connections are lazy, so tests that never query can use it.
pub const UNREACHABLE_URL: &str = "postgres://tenancy@127.0.0.1:1/tenancy_unreachable";

/// The test server's URL, or `None` after printing why the test is skipped.
///
/// # Panics
///
/// Panics when the variable is unset and `CI=true`.
pub fn database_url(test: &str) -> Option<String> {
    match std::env::var(URL_VAR) {
        Ok(url) if !url.is_empty() => Some(url),
        _ if std::env::var("CI").as_deref() == Ok("true") => {
            panic!("{URL_VAR} must be set when CI=true; `{test}` needs a PostgreSQL server")
        }
        _ => {
            // Written to stderr directly, so the test harness doesn't capture it.
            let _ = writeln!(
                std::io::stderr(),
                "SKIPPED {test}: set {URL_VAR} to a PostgreSQL URL to run database tests"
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
    let url_is_reachable = url != UNREACHABLE_URL;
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
            // Apps on the unreachable URL register connections without ever connecting.
            tenancy.verify_tenant_database = url_is_reachable;
            configure(tenancy);
        })
}

/// `url` with its database replaced by `database`.
pub fn with_database_name(url: &str, database: &str) -> String {
    let mut url = url::Url::parse(url).expect("a URL");
    url.set_path(&format!("/{database}"));
    url.into()
}

/// Create the `tenancy_test_*` database `name` through an admin connection on `url`, run
/// `body`, then drop it, even when `body` panics. For a central database a test writes to.
pub async fn with_database<Fut>(url: &str, name: &str, body: Fut)
where
    Fut: Future<Output = ()>,
{
    sweep(url).await;
    let admin = laravel::db::manager()
        .connect(ConnectionConfig::new(url))
        .expect("the test URL is a PostgreSQL URL");
    let manager = PostgresDatabaseManager::new(admin.clone())
        .and_then(|manager| manager.restrict_to_prefix(PREFIX))
        .expect("a PostgreSQL admin connection");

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
    admin.close().await;
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

/// The test server's URL, or [`UNREACHABLE_URL`] when it's unset, for building applications
/// before a test decides whether to skip.
pub fn url_or_unreachable() -> String {
    std::env::var(URL_VAR)
        .ok()
        .filter(|url| !url.is_empty())
        .unwrap_or_else(|| UNREACHABLE_URL.to_owned())
}

/// Drop every leftover `tenancy_test_*` database, once per test process.
pub async fn sweep(url: &str) {
    static SWEPT: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();

    SWEPT
        .get_or_init(|| async {
            let admin = laravel::db::manager()
                .connect(ConnectionConfig::new(url))
                .expect("the test URL is a PostgreSQL URL");
            let rows = admin
                .query("SELECT datname FROM pg_database")
                .select()
                .await
                .expect("listing databases");
            let leftovers: Vec<String> = rows
                .iter()
                .map(|row| row.try_get::<String>("datname").expect("datname"))
                .filter(|name| name.starts_with(PREFIX))
                .collect();

            let manager = PostgresDatabaseManager::new(admin.clone())
                .and_then(|manager| manager.restrict_to_prefix(PREFIX))
                .expect("a PostgreSQL admin connection");
            for name in &leftovers {
                manager
                    .drop(name)
                    .await
                    .expect("dropping a leftover test database");
            }
            if !leftovers.is_empty() {
                let _ = writeln!(
                    std::io::stderr(),
                    "swept {} leftover test databases: {}",
                    leftovers.len(),
                    leftovers.join(", ")
                );
            }
            admin.close().await;
        })
        .await;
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

    let manager = PostgresDatabaseManager::from_config().expect("the test application's manager");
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
        let name = tenancy
            .database_name(&TenantKey::parse(&team.0).expect("a valid key"))
            .expect("a valid database name");
        match manager.create(&name).await {
            Ok(()) => created.push(name),
            Err(error) => {
                failure = Some(format!("creating {name}: {error}"));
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

/// A key that is the same for every call in this process, for databases an application's
/// config must name before the test runs.
pub fn process_key(label: &str) -> String {
    format!("{label}_{}", std::process::id())
}

/// Run `sql` on the current default connection and return its first column as a string.
pub async fn scalar(sql: &'static str) -> String {
    laravel::db::default_connection()
        .expect("a default connection")
        .query(sql)
        .scalar::<String>()
        .await
        .unwrap_or_else(|error| panic!("{sql}: {error}"))
        .unwrap_or_else(|| panic!("{sql} returned no rows"))
}

/// Run `sql` on the current default connection.
pub async fn execute(sql: &'static str) {
    laravel::db::default_connection()
        .expect("a default connection")
        .query(sql)
        .statement()
        .await
        .unwrap_or_else(|error| panic!("{sql}: {error}"));
}

/// Run `body`, then drop the databases of `keys` that exist, even when `body` panics. For
/// databases the code under test creates itself.
pub async fn with_cleanup<Fut>(url: &str, keys: &[String], body: Fut)
where
    Fut: Future<Output = ()>,
{
    sweep(url).await;
    let outcome = AssertUnwindSafe(Box::pin(body)).catch_unwind().await;

    let manager = PostgresDatabaseManager::from_config().expect("the test application's manager");
    let config = laravel::config();
    let tenancy = config.section::<TenancyConfig>();
    for key in keys {
        let name = tenancy
            .database_name(&TenantKey::parse(key).expect("a valid key"))
            .expect("a valid database name");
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
