//! Driver-specific tests: identifier quoting, the SQLite path check, MySQL's partially applied
//! migrations, lock contention, the central-database protection, and the write guard against
//! each dialect's quoting, comments and multi-table writes.
//!
//! Tests that need a server run on the driver `TENANCY_TEST_DRIVER` selects (see
//! `tests/support/mod.rs`). Tests of the SQLite path check and of name validation need none and
//! run on every run, each in its own directory under this process's temporary directory.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use std::path::{Path, PathBuf};
use std::time::Duration;

use laravel::Application;
use laravel::config::database::ConnectionConfig;
use laravel::config::{Env, cache};
use laravel::db::AnyTransaction;
use laravel::model::model;
use laravel::testing::MakesConsoleRequests;
use laravel_rust_tenancy::database::{
    MySqlDatabaseManager, PostgresDatabaseManager, SqliteDatabaseManager, TenantDatabaseManager,
};
use laravel_rust_tenancy::migrations::TenantMigrations;
use laravel_rust_tenancy::{
    Mode, TenancyConfig, TenancyError, TenancyServiceProvider, belongs_to_tenant, tenancy,
    tenant_migration,
};
use support::{
    PREFIX, Team, TestDriver, database_builder_on, database_url, driver, execute, process_key,
    url_or_unreachable, with_database, with_database_name, with_tenants,
};

fn is(error: &laravel::Error, expected: fn(&TenancyError) -> bool) -> bool {
    error.downcast_ref::<TenancyError>().is_some_and(expected)
}

/// Names no manager may build SQL or a file name from.
const HOSTILE: &[&str] = &[
    "tenancy_test_a\"b",
    "tenancy_test_a`b",
    "tenancy_test_a]b",
    "tenancy_test_a'b",
    "tenancy_test_a;b",
    "tenancy_test_a b",
    "tenancy_test_a.b",
    "tenancy_test_../x",
    "tenancy_test_a/b",
    "tenancy_test_a\\b",
    "tenancy_test_a\0b",
    "tenancy_test_a`; DROP DATABASE mysql; -- ",
    "tenancy_test_\"; DROP DATABASE postgres; --",
    "tenancy_test_ä",
];

// ---------------------------------------------------------------------------------------------
// Identifier quoting with hostile names, on every manager. The admin connections point at a
// port nothing listens on, so a refusal proves the name was checked before any SQL.
// ---------------------------------------------------------------------------------------------

#[laravel::test(app = app)]
async fn every_manager_refuses_hostile_names_before_any_sql_or_file_operation(_app: Application) {
    let manager = laravel::db::manager();
    let postgres = PostgresDatabaseManager::new(
        manager
            .connect(ConnectionConfig::new("postgres://x@127.0.0.1:1/x"))
            .unwrap(),
    )
    .unwrap();
    let mysql = MySqlDatabaseManager::new(
        manager
            .connect(ConnectionConfig::new("mysql://x@127.0.0.1:1/x"))
            .unwrap(),
    )
    .unwrap();
    let directory = fresh_directory("hostile");
    let sqlite = SqliteDatabaseManager::new(&directory).unwrap();

    for name in HOSTILE {
        let invalid = |error: &laravel::Error| {
            is(error, |error| {
                matches!(error, TenancyError::InvalidDatabaseName { .. })
            })
        };
        for (driver, result) in [
            ("postgres create", postgres.create(name).await),
            ("postgres drop", postgres.drop(name).await),
            ("mysql create", mysql.create(name).await),
            ("mysql drop", mysql.drop(name).await),
            ("sqlite create", sqlite.create(name).await),
            ("sqlite drop", sqlite.drop(name).await),
        ] {
            let error = result.unwrap_err();
            assert!(invalid(&error), "{driver} {name:?}: {error}");
        }
        assert!(postgres.exists(name).await.is_err());
        assert!(mysql.exists(name).await.is_err());
        assert!(sqlite.exists(name).await.is_err());
    }
    assert_eq!(
        std::fs::read_dir(&directory).unwrap().count(),
        0,
        "no file was created"
    );
}

#[laravel::test(app = app)]
async fn each_manager_enforces_its_drivers_name_limit(_app: Application) {
    let manager = laravel::db::manager();
    let mysql = MySqlDatabaseManager::new(
        manager
            .connect(ConnectionConfig::new("mysql://x@127.0.0.1:1/x"))
            .unwrap(),
    )
    .unwrap();
    // 64 characters is MySQL's limit: valid, so it reaches the (unreachable) server.
    let error = mysql.create(&"m".repeat(64)).await.unwrap_err();
    assert!(
        !is(&error, |error| matches!(
            error,
            TenancyError::InvalidDatabaseName { .. }
        )),
        "{error}"
    );
    let error = mysql.create(&"m".repeat(65)).await.unwrap_err();
    assert!(is(&error, |error| matches!(
        error,
        TenancyError::InvalidDatabaseName { .. }
    )));

    let postgres = PostgresDatabaseManager::new(
        manager
            .connect(ConnectionConfig::new("postgres://x@127.0.0.1:1/x"))
            .unwrap(),
    )
    .unwrap();
    let error = postgres.create(&"p".repeat(64)).await.unwrap_err();
    assert!(is(&error, |error| matches!(
        error,
        TenancyError::InvalidDatabaseName { .. }
    )));
}

// ---------------------------------------------------------------------------------------------
// The SQLite path check.
// ---------------------------------------------------------------------------------------------

/// A new, empty directory under this process's SQLite directory.
fn fresh_directory(label: &str) -> PathBuf {
    let directory = support::sqlite_dir().join(support::unique_key(label));
    std::fs::create_dir(&directory).unwrap();
    std::fs::canonicalize(directory).unwrap()
}

fn outside(error: &laravel::Error) -> bool {
    is(error, |error| {
        matches!(error, TenancyError::OutsideDirectory { .. })
    })
}

/// A tenant file is made in write-ahead-logging mode, which the file keeps: a connection that
/// asks for no journal mode (a tool's, the migrator's) uses WAL too, and nothing is left beside it.
#[laravel::test]
async fn sqlite_tenant_files_are_made_in_wal_mode() {
    use laravel::db::sqlx::{ConnectOptions as _, Connection as _};

    let directory = fresh_directory("wal");
    let manager = SqliteDatabaseManager::new(&directory).unwrap();
    manager.create("tenancy_test_wal").await.unwrap();
    let path = manager.path("tenancy_test_wal").unwrap();
    let header = std::fs::read(&path).unwrap();
    assert_eq!(
        &header[18..20],
        &[2, 2],
        "the header's format versions say WAL"
    );
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut side = path.clone().into_os_string();
        side.push(suffix);
        assert!(
            !std::path::Path::new(&side).exists(),
            "{suffix} left beside it"
        );
    }
    let mut connection = laravel::db::sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&path)
        .connect()
        .await
        .unwrap();
    let mode: String = laravel::db::sqlx::query_scalar("PRAGMA journal_mode")
        .fetch_one(&mut connection)
        .await
        .unwrap();
    connection.close().await.unwrap();
    assert_eq!(mode, "wal");
    manager.drop("tenancy_test_wal").await.unwrap();
}

#[laravel::test]
async fn sqlite_refuses_traversal_and_absolute_names() {
    let directory = fresh_directory("traversal");
    let manager = SqliteDatabaseManager::new(&directory).unwrap();
    let escape = directory.parent().unwrap().join("escaped.sqlite");

    for name in ["..", "../escaped", "/tmp/escaped", "a/../../escaped", "."] {
        assert!(manager.create(name).await.is_err(), "{name}");
        assert!(manager.drop(name).await.is_err(), "{name}");
        assert!(manager.path(name).is_err(), "{name}");
    }
    assert!(!escape.exists(), "nothing was created outside");

    // The directory itself must be absolute.
    for relative in ["relative/tenants", "./tenants", "tenants"] {
        let error = SqliteDatabaseManager::new(relative).unwrap_err();
        assert!(
            is(&error, |error| matches!(
                error,
                TenancyError::SqliteDirectory { .. }
            )),
            "{relative}: {error}"
        );
    }
}

#[cfg(unix)]
#[laravel::test]
async fn sqlite_refuses_symlinks_and_hard_links() {
    let directory = fresh_directory("links");
    let elsewhere = fresh_directory("links_target");
    let manager = SqliteDatabaseManager::new(&directory).unwrap();

    // A symlink to a file outside the directory.
    let target = elsewhere.join("victim.sqlite");
    std::fs::write(&target, b"not yours").unwrap();
    std::os::unix::fs::symlink(&target, directory.join("tenancy_test_out.sqlite")).unwrap();
    // A symlink to a file inside it.
    std::fs::write(directory.join("tenancy_test_real.sqlite"), b"").unwrap();
    std::os::unix::fs::symlink(
        directory.join("tenancy_test_real.sqlite"),
        directory.join("tenancy_test_in.sqlite"),
    )
    .unwrap();
    // A hard link to a file outside it.
    let hard_target = elsewhere.join("hard.sqlite");
    std::fs::write(&hard_target, b"not yours either").unwrap();
    std::fs::hard_link(&hard_target, directory.join("tenancy_test_hard.sqlite")).unwrap();

    for name in ["tenancy_test_out", "tenancy_test_in", "tenancy_test_hard"] {
        assert!(outside(&manager.exists(name).await.unwrap_err()), "{name}");
        assert!(outside(&manager.drop(name).await.unwrap_err()), "{name}");
        assert!(outside(&manager.create(name).await.unwrap_err()), "{name}");
        assert!(outside(&manager.path(name).unwrap_err()), "{name}");
    }
    // A symlinked sidecar is refused too, and the drop stops before deleting anything.
    std::fs::write(directory.join("tenancy_test_side.sqlite"), b"").unwrap();
    std::os::unix::fs::symlink(&target, directory.join("tenancy_test_side.sqlite-wal")).unwrap();
    assert!(outside(
        &manager.drop("tenancy_test_side").await.unwrap_err()
    ));
    assert!(directory.join("tenancy_test_side.sqlite").exists());

    assert_eq!(std::fs::read(&target).unwrap(), b"not yours");
    assert_eq!(std::fs::read(&hard_target).unwrap(), b"not yours either");
}

#[cfg(unix)]
#[laravel::test]
async fn sqlite_refuses_a_directory_swapped_for_a_symlink() {
    let parent = fresh_directory("swap");
    let directory = parent.join("tenants");
    std::fs::create_dir(&directory).unwrap();
    let manager = SqliteDatabaseManager::new(&directory).unwrap();
    manager.create("tenancy_test_a").await.unwrap();

    // Replace the directory with a symlink to another one holding a file of the same name.
    let other = fresh_directory("swap_other");
    std::fs::write(other.join("tenancy_test_a.sqlite"), b"not yours").unwrap();
    std::fs::rename(&directory, parent.join("moved")).unwrap();
    std::os::unix::fs::symlink(&other, &directory).unwrap();

    assert!(outside(&manager.drop("tenancy_test_a").await.unwrap_err()));
    assert!(outside(
        &manager.exists("tenancy_test_a").await.unwrap_err()
    ));
    assert_eq!(
        std::fs::read(other.join("tenancy_test_a.sqlite")).unwrap(),
        b"not yours"
    );
}

#[laravel::test]
async fn sqlite_creates_checks_and_drops_files_with_their_sidecars() {
    let directory = fresh_directory("lifecycle");
    let manager = SqliteDatabaseManager::new(&directory)
        .unwrap()
        .restrict_to_prefix(PREFIX)
        .unwrap();

    assert!(!manager.exists("tenancy_test_a").await.unwrap());
    manager.create("tenancy_test_a").await.unwrap();
    assert!(manager.exists("tenancy_test_a").await.unwrap());
    assert!(manager.create("tenancy_test_a").await.is_err(), "exists");
    for sidecar in ["-wal", "-shm", "-journal", "-lock"] {
        std::fs::write(
            directory.join(format!("tenancy_test_a.sqlite{sidecar}")),
            b"",
        )
        .unwrap();
    }
    manager.drop("tenancy_test_a").await.unwrap();
    assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 0);

    // The prefix restriction holds before any file operation.
    std::fs::write(directory.join("central.sqlite"), b"central").unwrap();
    assert!(manager.drop("central").await.is_err());
    assert_eq!(
        std::fs::read(directory.join("central.sqlite")).unwrap(),
        b"central"
    );
}

/// An SQLite application in `directory`, whatever driver the run selected.
fn sqlite_app_in(directory: &Path) -> Application {
    sqlite_app_with_template(directory, "")
}

/// [`sqlite_app_in`], with `options` added to the template URL's query.
fn sqlite_app_with_template(directory: &Path, options: &str) -> Application {
    let central = format!("sqlite://{}/central.sqlite?mode=rwc", directory.display());
    let template = if options.is_empty() {
        central.clone()
    } else {
        format!("{central}&{options}")
    };
    let directory = directory.to_owned();
    Application::configure()
        .replace_env(Env::from_iter([("APP_ENV", "testing")]))
        .with_providers(|providers| {
            providers.add(TenancyServiceProvider);
        })
        .with_config(move |config, _env| {
            laravel_rust_tenancy::workflows::configure(config);
            config.database.default = support::CENTRAL.into();
            config
                .database
                .add_connection(support::CENTRAL, ConnectionConfig::new(central.clone()));
            config
                .database
                .add_connection("tenant_template", ConnectionConfig::new(template.clone()));
            support::pin_central(config, support::CENTRAL);
            config.cache.add_store(
                "tenant",
                cache::StoreConfig::custom(laravel_rust_tenancy::cache::MEMORY_DRIVER),
            );
            config.cache.default = "tenant".into();
            let tenancy = config.section_mut::<TenancyConfig>();
            tenancy.mode = Mode::Database;
            tenancy.central_connection = Some(support::CENTRAL.into());
            tenancy.database_prefix = PREFIX.into();
            tenancy.sqlite_directory = Some(directory);
        })
        .create()
}

fn escape_directory() -> PathBuf {
    support::sqlite_dir().join(format!("escape_{}", std::process::id()))
}

fn sqlite_escape_app() -> Application {
    let directory = escape_directory();
    std::fs::create_dir_all(&directory).unwrap();
    sqlite_app_in(&std::fs::canonicalize(directory).unwrap())
}

/// A tenant key whose file is a symlink out of the directory is refused when the tenant is
/// entered, before any connection opens, and nothing outside is touched.
#[cfg(unix)]
#[laravel::test(app = sqlite_escape_app)]
async fn sqlite_refuses_a_tenant_whose_file_resolves_outside_the_directory(_app: Application) {
    let directory = std::fs::canonicalize(escape_directory()).unwrap();
    let elsewhere = fresh_directory("escape_target");
    let victim = elsewhere.join("victim.sqlite");
    std::fs::write(&victim, b"not yours").unwrap();
    std::os::unix::fs::symlink(&victim, directory.join("tenancy_test_evil.sqlite")).unwrap();

    let mut ran = false;
    let error = tenancy::run(&Team("evil".into()), async { ran = true })
        .await
        .unwrap_err();
    assert!(!ran);
    assert!(outside(&error), "{error}");
    assert_eq!(std::fs::read(&victim).unwrap(), b"not yours");

    // A key that would name a path is refused as a key, before any path is built.
    for key in ["../escape", "a/b", "..", "a.b"] {
        let error = tenancy::run(&Team(key.into()), async {}).await.unwrap_err();
        assert!(
            is(&error, |error| matches!(
                error,
                TenancyError::InvalidKey { .. }
            )),
            "{key}: {error}"
        );
    }
}

fn in_memory_template_app() -> Application {
    let directory = fresh_directory("in_memory");
    let central = format!("sqlite://{}/central.sqlite?mode=rwc", directory.display());
    Application::configure()
        .replace_env(Env::from_iter([("APP_ENV", "testing")]))
        .with_providers(|providers| {
            providers.add(TenancyServiceProvider);
        })
        .with_config(move |config, _env| {
            laravel_rust_tenancy::workflows::configure(config);
            config.database.default = support::CENTRAL.into();
            config
                .database
                .add_connection(support::CENTRAL, ConnectionConfig::new(central));
            config
                .database
                .add_connection("tenant_template", ConnectionConfig::new("sqlite::memory:"));
            support::pin_central(config, support::CENTRAL);
            config.cache.add_store(
                "tenant",
                cache::StoreConfig::custom(laravel_rust_tenancy::cache::MEMORY_DRIVER),
            );
            config.cache.default = "tenant".into();
            let tenancy = config.section_mut::<TenancyConfig>();
            tenancy.central_connection = Some(support::CENTRAL.into());
            tenancy.database_prefix = PREFIX.into();
            tenancy.sqlite_directory = Some(directory);
        })
        .create()
}

#[laravel::test]
async fn sqlite_refuses_an_in_memory_template_at_boot() {
    let error = in_memory_template_app().boot().await.unwrap_err();
    assert!(
        is(&error, |error| matches!(
            error,
            TenancyError::UnsupportedTemplate { .. }
        )),
        "{error}"
    );
}

fn relative_directory_app() -> Application {
    let directory = fresh_directory("relative_central");
    let central = format!("sqlite://{}/central.sqlite?mode=rwc", directory.display());
    Application::configure()
        .replace_env(Env::from_iter([("APP_ENV", "testing")]))
        .with_providers(|providers| {
            providers.add(TenancyServiceProvider);
        })
        .with_config(move |config, _env| {
            laravel_rust_tenancy::workflows::configure(config);
            config.database.default = support::CENTRAL.into();
            config
                .database
                .add_connection(support::CENTRAL, ConnectionConfig::new(central.clone()));
            config
                .database
                .add_connection("tenant_template", ConnectionConfig::new(central));
            support::pin_central(config, support::CENTRAL);
            config.cache.add_store(
                "tenant",
                cache::StoreConfig::custom(laravel_rust_tenancy::cache::MEMORY_DRIVER),
            );
            config.cache.default = "tenant".into();
            let tenancy = config.section_mut::<TenancyConfig>();
            tenancy.central_connection = Some(support::CENTRAL.into());
            tenancy.database_prefix = PREFIX.into();
            tenancy.sqlite_directory = Some("storage/tenants".into());
        })
        .create()
}

#[laravel::test]
async fn sqlite_refuses_a_relative_directory_at_boot() {
    let error = relative_directory_app().boot().await.unwrap_err();
    assert!(
        is(&error, |error| matches!(
            error,
            TenancyError::SqliteDirectory { .. }
        )),
        "{error}"
    );
}

fn mixed_app() -> Application {
    let directory = fresh_directory("mixed");
    let central = format!("sqlite://{}/central.sqlite?mode=rwc", directory.display());
    Application::configure()
        .replace_env(Env::from_iter([("APP_ENV", "testing")]))
        .with_providers(|providers| {
            providers.add(TenancyServiceProvider);
        })
        .with_config(move |config, _env| {
            laravel_rust_tenancy::workflows::configure(config);
            config.database.default = support::CENTRAL.into();
            config
                .database
                .add_connection(support::CENTRAL, ConnectionConfig::new(central));
            config.database.add_connection(
                "tenant_template",
                ConnectionConfig::new("postgres://x@127.0.0.1:1/x"),
            );
            support::pin_central(config, support::CENTRAL);
            config.cache.add_store(
                "tenant",
                cache::StoreConfig::custom(laravel_rust_tenancy::cache::MEMORY_DRIVER),
            );
            config.cache.default = "tenant".into();
            let tenancy = config.section_mut::<TenancyConfig>();
            tenancy.central_connection = Some(support::CENTRAL.into());
            tenancy.database_prefix = PREFIX.into();
        })
        .create()
}

#[laravel::test]
async fn mixed_central_and_tenant_drivers_refuse_to_boot() {
    let error = mixed_app().boot().await.unwrap_err();
    assert!(
        is(&error, |error| matches!(
            error,
            TenancyError::MixedDrivers { .. }
        )),
        "{error}"
    );
}

// ---------------------------------------------------------------------------------------------
// Migrations: partially applied on MySQL, rolled back elsewhere; and lock contention.
// ---------------------------------------------------------------------------------------------

fn app() -> Application {
    support::database_app(&url_or_unreachable(), |_| {})
}

async fn create_then_fail(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query(support::q(
        "CREATE TABLE first_half (id BIGINT PRIMARY KEY)",
    ))
    .statement()
    .await?;
    // Fails on every driver: the table exists.
    tx.query(support::q(
        "CREATE TABLE first_half (id BIGINT PRIMARY KEY)",
    ))
    .statement()
    .await?;
    Ok(())
}

async fn create_second(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query(support::q("CREATE TABLE second (id BIGINT PRIMARY KEY)"))
        .statement()
        .await?;
    Ok(())
}

#[laravel::test(app = app)]
async fn a_migration_failing_after_a_schema_change_is_reported_by_driver(_app: Application) {
    let Some(url) = database_url("a_migration_failing_after_a_schema_change_is_reported_by_driver")
    else {
        return;
    };
    with_tenants(&url, &["partial"], |teams| async move {
        tenancy::run(&teams[0], async {
            let connection = laravel::db::default_connection().unwrap();
            let migrations = TenantMigrations::new()
                .add(
                    "2026_12_02_000001_create_then_fail",
                    tenant_migration!(create_then_fail),
                )
                .add(
                    "2026_12_02_000002_create_second",
                    tenant_migration!(create_second),
                );

            let error = migrations.migrate(&connection).await.unwrap_err();
            assert!(error.to_string().contains("create_then_fail"), "{error}");
            let statuses = migrations.status(&connection).await.unwrap();

            if driver() == TestDriver::MySql {
                // The first statement committed: the migration is partially applied, never
                // pending or clean, and the next run refuses to pass it.
                assert!(support::table_exists("first_half").await);
                assert!(error.to_string().contains("partially applied"), "{error}");
                assert!(statuses[0].partially_applied && !statuses[0].is_pending());
                let again = migrations.migrate(&connection).await.unwrap_err();
                assert!(is(&again, |error| matches!(
                    error,
                    TenancyError::PartiallyApplied { .. }
                )));
                assert!(!support::table_exists("second").await);
            } else {
                assert!(!support::table_exists("first_half").await, "rolled back");
                assert!(!statuses[0].partially_applied && statuses[0].is_pending());
            }
            assert!(statuses[1].is_pending());
        })
        .await
        .unwrap();
    })
    .await;
}

static STARTED: tokio::sync::Notify = tokio::sync::Notify::const_new();
static RELEASE: tokio::sync::Notify = tokio::sync::Notify::const_new();

async fn wait_for_release(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    STARTED.notify_one();
    RELEASE.notified().await;
    tx.query(support::q("CREATE TABLE gated (id BIGINT PRIMARY KEY)"))
        .statement()
        .await?;
    Ok(())
}

/// While one run holds a tenant's lock, a second run on the same tenant waits, then finds
/// nothing left to do.
#[laravel::test(app = app)]
async fn a_second_migrator_waits_for_the_tenants_lock(_app: Application) {
    let Some(url) = database_url("a_second_migrator_waits_for_the_tenants_lock") else {
        return;
    };
    with_tenants(&url, &["lock"], |teams| async move {
        tenancy::run(&teams[0], async {
            let connection = laravel::db::default_connection().unwrap();
            let migrations = TenantMigrations::new().add(
                "2026_12_02_000001_gated",
                tenant_migration!(wait_for_release),
            );

            let first = migrations.migrate(&connection);
            let second = async {
                STARTED.notified().await;
                let second = migrations.migrate(&connection);
                tokio::pin!(second);
                let blocked = tokio::time::timeout(Duration::from_millis(700), &mut second)
                    .await
                    .is_err();
                RELEASE.notify_one();
                (blocked, second.await)
            };
            let (first, (blocked, second)) = tokio::join!(first, second);

            assert!(blocked, "the second run didn't wait for the lock");
            assert_eq!(first.unwrap(), ["2026_12_02_000001_gated"]);
            assert_eq!(second.unwrap(), Vec::<&str>::new());
        })
        .await
        .unwrap();
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// The central-database protection, against a real server.
// ---------------------------------------------------------------------------------------------

fn central_key() -> String {
    process_key("drv_central")
}

fn central_app() -> Application {
    let url = url_or_unreachable();
    let central = with_database_name(&url, &format!("{PREFIX}{}", central_key()));
    database_builder_on(&url, &central, |_| {})
        .with_services(|app| {
            app.instance(laravel_rust_tenancy::Tenants::new(
                laravel_rust_tenancy::resolvers::find_with(|key: laravel_rust_tenancy::TenantKey| async move {
                    Ok(Some(Team(key.into())))
                }),
            ));
        })
        .create()
}

#[laravel::test(app = central_app)]
async fn a_tenant_whose_database_is_the_central_one_is_refused_on_each_driver(app: Application) {
    let Some(url) =
        database_url("a_tenant_whose_database_is_the_central_one_is_refused_on_each_driver")
    else {
        return;
    };
    let key = central_key();
    with_database(&url, &format!("{PREFIX}{key}"), async {
        execute("CREATE TABLE central_marker (id BIGINT PRIMARY KEY)").await;

        let error = tenancy::run(&Team(key.clone()), async {})
            .await
            .unwrap_err();
        assert!(
            is(&error, |error| matches!(
                error,
                TenancyError::TenantIsCentral { .. }
            )),
            "{error}"
        );
        app.command(&format!("tenants:drop-database --tenant={key} --force"))
            .await
            .assert_exit_code(1)
            .assert_error_output_contains("central or template");
        assert!(support::table_exists("central_marker").await);
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// The single-database write guard against each dialect.
// ---------------------------------------------------------------------------------------------

#[model(hooks)]
pub struct Post {
    pub id: i64,
    pub tenant_id: String,
    pub title: String,
}

belongs_to_tenant!(Post, tenant_id);

#[model(hooks)]
pub struct Comment {
    pub id: i64,
    pub tenant_id: String,
    pub body: String,
}

belongs_to_tenant!(Comment, tenant_id);

fn shared() -> String {
    format!("{PREFIX}{}", process_key("drv_guard"))
}

fn guard_app() -> Application {
    let url = url_or_unreachable();
    database_builder_on(&url, &with_database_name(&url, &shared()), |config| {
        config.mode = Mode::SingleDatabase;
    })
    .create()
}

/// Statements tenant A must not run, on every dialect.
const COMMON_ATTACKS: &[&str] = &[
    // `OR` with no spaces around it.
    "UPDATE posts SET title = 'x' WHERE posts.tenant_id = 'tenant_a' AND 1 = 1 OR(1 = 1)",
    // `BETWEEN … AND` isn't a conjunction.
    "UPDATE posts SET title = 'x' WHERE id BETWEEN 0 AND posts.tenant_id = 'tenant_a'",
    // A second statement in the same call.
    "SELECT 1; DELETE FROM posts",
    // Another tenant's predicate.
    "DELETE FROM posts WHERE posts.tenant_id = 'tenant_b'",
];

/// Attacks that only work, or only parse, in one dialect.
fn dialect_attacks() -> &'static [&'static str] {
    match driver() {
        TestDriver::Postgres => &[
            // Nested comments: all of it is a comment on PostgreSQL.
            "DELETE FROM posts WHERE true /* /* */ AND posts.tenant_id = 'tenant_a' */",
            "DELETE FROM posts WHERE title <> $$ and posts.tenant_id = 'tenant_a' and $$",
            "DELETE FROM posts WHERE title <> E'\\' AND posts.tenant_id = \\'tenant_a\\''",
        ],
        TestDriver::MySql => &[
            // `--` without a space isn't a comment on MySQL: this is `1 - -1 OR 1`.
            "DELETE FROM posts WHERE posts.tenant_id = 'tenant_a' AND 1 --1\nOR 1",
            // `#` comments out the predicate.
            "DELETE FROM posts WHERE true # AND posts.tenant_id = 'tenant_a'",
            // A version-gated comment the server ignores.
            "DELETE FROM posts WHERE true /*!99999 AND posts.tenant_id = 'tenant_a' */",
            // Comments don't nest: the first `*/` ends it, and the `--` hides the predicate.
            "DELETE FROM posts WHERE true /* /* */ OR 1 = 1 -- */ AND posts.tenant_id = 'tenant_a'",
            // Backslash escapes and double-quoted strings.
            "UPDATE posts SET title = 'a\\' AND posts.tenant_id = \\'tenant_a\\'' WHERE true",
            "UPDATE posts SET title = 'x' WHERE \"posts\".\"tenant_id\" = 'tenant_a'",
            // `||` and `XOR` are `OR`s.
            "UPDATE posts SET title = 'x' WHERE posts.tenant_id = 'tenant_a' AND 1 || 1",
            "UPDATE posts SET title = 'x' WHERE posts.tenant_id = 'tenant_a' AND 1 XOR 1",
            // Multi-table writes.
            "UPDATE posts, comments SET comments.body = 'x' WHERE posts.tenant_id = 'tenant_a'",
            "UPDATE comments JOIN posts ON 1 = 1 SET posts.title = 'x' WHERE comments.tenant_id = 'tenant_a'",
            "UPDATE others JOIN posts ON 1 = 1 SET posts.title = 'x'",
            "DELETE FROM posts, comments USING posts JOIN comments ON 1 = 1 WHERE posts.tenant_id = 'tenant_a'",
            "DELETE posts FROM posts WHERE posts.tenant_id = 'tenant_b'",
            // `INTO` is optional, and modifiers sit between the verb and the table.
            "INSERT posts (tenant_id, title) VALUES ('tenant_b', 'x')",
            "REPLACE INTO posts (id, tenant_id, title) VALUES (2, 'tenant_a', 'x')",
            "UPDATE IGNORE posts SET tenant_id = 'tenant_b' WHERE posts.tenant_id = 'tenant_a'",
            "UPDATE LOW_PRIORITY posts SET title = 'x' WHERE posts.tenant_id = 'tenant_a'",
            "UPDATE posts SET tenant_id := 'tenant_b' WHERE posts.tenant_id = 'tenant_a'",
        ],
        TestDriver::Sqlite => &[
            // Comments don't nest: the first `*/` ends it, and the `--` hides the predicate.
            "DELETE FROM posts WHERE true /* /* */ OR 1 = 1 -- */ AND posts.tenant_id = 'tenant_a'",
            // Conflict clauses can replace another tenant's row.
            "UPDATE OR REPLACE posts SET id = 2 WHERE posts.tenant_id = 'tenant_a'",
            "INSERT OR REPLACE INTO posts (id, tenant_id, title) VALUES (2, 'tenant_a', 'x')",
            "REPLACE INTO posts (id, tenant_id, title) VALUES (2, 'tenant_a', 'x')",
            // Bracket quoting, with another tenant's predicate.
            "DELETE FROM [posts] WHERE [posts].[tenant_id] = 'tenant_b'",
            "UPDATE `posts` SET `tenant_id` = 'tenant_b' WHERE posts.tenant_id = 'tenant_a'",
        ],
    }
}

/// A scoped update in each dialect's own quoting, which the guard allows.
fn scoped_update() -> &'static str {
    match driver() {
        TestDriver::Postgres => {
            "UPDATE \"posts\" SET \"title\" = 'mine' WHERE posts.tenant_id = 'tenant_a'"
        }
        TestDriver::MySql => {
            "UPDATE `posts` SET `title` = 'mine' WHERE `posts`.`tenant_id` = 'tenant_a'"
        }
        TestDriver::Sqlite => {
            "UPDATE [posts] SET [title] = 'mine' WHERE [posts].[tenant_id] = 'tenant_a'"
        }
    }
}

async fn rows() -> Vec<(i64, String, String)> {
    laravel::db::default_connection()
        .unwrap()
        .query("SELECT id, tenant_id, title FROM posts ORDER BY id")
        .select()
        .await
        .unwrap()
        .iter()
        .map(|row| {
            (
                row.try_get("id").unwrap(),
                row.try_get("tenant_id").unwrap(),
                row.try_get("title").unwrap(),
            )
        })
        .collect()
}

#[laravel::test(app = guard_app)]
async fn the_write_guard_reads_each_dialects_quoting_comments_and_multi_table_writes(
    _app: Application,
) {
    let Some(url) =
        database_url("the_write_guard_reads_each_dialects_quoting_comments_and_multi_table_writes")
    else {
        return;
    };
    with_database(&url, &shared(), async {
        execute("CREATE TABLE posts (id BIGINT PRIMARY KEY, tenant_id TEXT NOT NULL, title TEXT NOT NULL)").await;
        execute("CREATE TABLE comments (id BIGINT PRIMARY KEY, tenant_id TEXT NOT NULL, body TEXT NOT NULL)").await;
        execute("CREATE TABLE others (id BIGINT PRIMARY KEY)").await;
        execute("INSERT INTO posts (id, tenant_id, title) VALUES (1, 'tenant_a', 'A'), (2, 'tenant_b', 'B')").await;
        execute("INSERT INTO comments (id, tenant_id, body) VALUES (1, 'tenant_a', 'a'), (2, 'tenant_b', 'b')").await;
        execute("INSERT INTO others (id) VALUES (1)").await;
        let before = rows().await;

        for sql in COMMON_ATTACKS.iter().chain(dialect_attacks()) {
            let result = Box::pin(tenancy::run(&Team("tenant_a".into()), async {
                laravel::db::default_connection()?
                    .query(laravel::db::sqlx::AssertSqlSafe(*sql))
                    .statement()
                    .await
            }))
            .await
            .unwrap();
            assert!(
                result.as_ref().is_err_and(|error| is(error, |error| matches!(
                    error,
                    TenancyError::UncheckedTenantWrite { .. }
                ))),
                "{sql:?} wasn't refused: {result:?}"
            );
            assert_eq!(rows().await, before, "{sql} changed rows");
        }

        // The dialect's own quoting of a scoped update is allowed, and touches only A's row.
        Box::pin(tenancy::run(&Team("tenant_a".into()), async {
            laravel::db::default_connection()?
                .query(scoped_update())
                .statement()
                .await
        }))
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            rows().await,
            [
                (1, "tenant_a".to_owned(), "mine".to_owned()),
                (2, "tenant_b".to_owned(), "B".to_owned()),
            ]
        );
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// The SQLite migration lock file: checked like the database file, removed by deprovision, and
// never blocking forever after its holder crashes.
// ---------------------------------------------------------------------------------------------

fn lock_directory(label: &str) -> PathBuf {
    support::sqlite_dir().join(format!("lock_{label}_{}", std::process::id()))
}

fn lock_app(label: &str) -> Application {
    let directory = lock_directory(label);
    std::fs::create_dir_all(&directory).unwrap();
    sqlite_app_in(&std::fs::canonicalize(directory).unwrap())
}

fn lock_check_app() -> Application {
    lock_app("check")
}

fn lock_remove_app() -> Application {
    lock_app("remove")
}

fn lock_crash_app() -> Application {
    lock_app("crash")
}

fn lock_tenants() -> laravel_rust_tenancy::Tenants {
    laravel_rust_tenancy::Tenants::new(laravel_rust_tenancy::resolvers::find_with(
        |key: laravel_rust_tenancy::TenantKey| async move { Ok(Some(Team(key.into()))) },
    ))
}

/// The lock file goes through the same path check as the database file: a symlink or a hard
/// link in its place is refused, and what it points at is left alone.
#[cfg(unix)]
#[laravel::test(app = lock_check_app)]
async fn the_sqlite_lock_file_is_checked_like_the_database_file(_app: Application) {
    let directory = std::fs::canonicalize(lock_directory("check")).unwrap();
    let elsewhere = fresh_directory("lock_target");
    let victim = elsewhere.join("victim");
    std::fs::write(&victim, b"not yours").unwrap();

    std::os::unix::fs::symlink(&victim, directory.join("tenancy_test_sym.sqlite-lock")).unwrap();
    let error = lock_tenants()
        .provision(&Team("sym".into()))
        .await
        .unwrap_err();
    assert!(outside(&error), "{error}");

    std::fs::hard_link(&victim, directory.join("tenancy_test_hard.sqlite-lock")).unwrap();
    let error = lock_tenants()
        .provision(&Team("hard".into()))
        .await
        .unwrap_err();
    assert!(outside(&error), "{error}");

    assert_eq!(std::fs::read(&victim).unwrap(), b"not yours");
}

/// Deprovisioning removes the lock file with the database and its other sidecars.
#[laravel::test(app = lock_remove_app)]
async fn deprovision_removes_the_sqlite_lock_file(_app: Application) {
    let directory = std::fs::canonicalize(lock_directory("remove")).unwrap();
    let team = Team("gone".into());
    lock_tenants().provision(&team).await.unwrap();
    assert!(
        directory.join("tenancy_test_gone.sqlite-lock").exists(),
        "provisioning took the lock"
    );

    assert!(lock_tenants().deprovision(&team).await.unwrap().dropped);
    let left: Vec<_> = std::fs::read_dir(&directory)
        .unwrap()
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| name.starts_with("tenancy_test_gone"))
        .collect();
    assert_eq!(left, Vec::<String>::new());
}

// ---------------------------------------------------------------------------------------------
// The SQLite pragmas the framework applies, on the template: `synchronous` and `busy_timeout`
// reach tenant connections, and `journal_mode` may only be `wal`, the mode tenant files are in.
// ---------------------------------------------------------------------------------------------

fn pragmas_directory(label: &str) -> PathBuf {
    let directory = support::sqlite_dir().join(format!("pragmas_{label}_{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::canonicalize(directory).unwrap()
}

fn pragmas_app() -> Application {
    sqlite_app_with_template(
        &pragmas_directory("taken"),
        "journal_mode=wal&synchronous=extra&busy_timeout=2500",
    )
}

/// A tenant connection opens its file in WAL mode with the template's `synchronous` and
/// `busy_timeout`.
#[laravel::test(app = pragmas_app)]
async fn tenant_connections_take_the_templates_sqlite_pragmas(_app: Application) {
    let team = Team("pragmas".into());
    lock_tenants().provision(&team).await.unwrap();
    tenancy::run(&team, async {
        let connection = laravel::db::default_connection().unwrap();
        let mode: Option<String> = connection
            .query("PRAGMA journal_mode")
            .scalar()
            .await
            .unwrap();
        assert_eq!(mode.as_deref(), Some("wal"));
        let synchronous: Option<i64> = connection
            .query("PRAGMA synchronous")
            .scalar()
            .await
            .unwrap();
        assert_eq!(synchronous, Some(3), "synchronous=extra");
        let timeout: Option<i64> = connection
            .query("PRAGMA busy_timeout")
            .scalar()
            .await
            .unwrap();
        assert_eq!(timeout, Some(2500));
    })
    .await
    .unwrap();
    assert!(lock_tenants().deprovision(&team).await.unwrap().dropped);
}

/// A journal mode other than WAL disagrees with every tenant file and is refused at boot, as is
/// a value the package doesn't recognise, or another pragma.
#[laravel::test]
async fn sqlite_template_pragmas_that_disagree_are_refused_at_boot() {
    for (options, reason) in [
        ("journal_mode=delete", "WAL mode"),
        ("journal_mode=memory", "WAL mode"),
        ("journal_mode=off", "WAL mode"),
        ("journal_mode=WAL", "doesn't recognise"),
        ("synchronous=2", "doesn't recognise"),
        ("busy_timeout=-1", "doesn't recognise"),
        ("locking_mode=exclusive", "doesn't recognise"),
    ] {
        let error = sqlite_app_with_template(&pragmas_directory("refused"), options)
            .boot()
            .await
            .unwrap_err();
        assert!(
            is(&error, |error| matches!(
                error,
                TenancyError::UnsupportedTemplate { .. }
            )),
            "{options}: {error}"
        );
        assert!(error.to_string().contains(reason), "{options}: {error}");
    }
}

/// The variable that turns [`sqlite_lock_holder`] into a lock holder.
const LOCK_HOLDER_VAR: &str = "TENANCY_TEST_LOCK_HOLDER";

/// Not a test of its own: the child process of
/// `a_crashed_lock_holder_does_not_block_migrations_forever`. With `TENANCY_TEST_LOCK_HOLDER`
/// set to a lock file, it takes the lock as the migrator does, says so, and waits to be killed.
/// Without it, it does nothing.
#[tokio::test]
async fn sqlite_lock_holder() {
    use laravel::db::sqlx::sqlite::{SqliteConnectOptions, SqliteConnection};
    use laravel::db::sqlx::{self, Connection as _};

    let Ok(path) = std::env::var(LOCK_HOLDER_VAR) else {
        return;
    };
    let options = SqliteConnectOptions::new()
        .filename(&path)
        .create_if_missing(true);
    let mut connection = SqliteConnection::connect_with(&options).await.unwrap();
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut connection)
        .await
        .unwrap();
    sqlx::query("CREATE TABLE IF NOT EXISTS tenant_migration_lock (id INTEGER PRIMARY KEY CHECK (id = 1), acquired_at TEXT NOT NULL)")
        .execute(&mut connection)
        .await
        .unwrap();
    sqlx::query("INSERT OR REPLACE INTO tenant_migration_lock (id, acquired_at) VALUES (1, CURRENT_TIMESTAMP)")
        .execute(&mut connection)
        .await
        .unwrap();
    println!("LOCKED");
    std::io::Write::flush(&mut std::io::stdout()).unwrap();
    tokio::time::sleep(Duration::from_secs(300)).await;
}

/// A process that holds a tenant's lock and dies without releasing it (here, killed with
/// SIGKILL) leaves its lock file, its row and a hot journal behind. Provisioning waits while it
/// lives, and finishes once it's gone: the operating system drops a dead process's file locks.
#[cfg(unix)]
#[laravel::test(app = lock_crash_app)]
async fn a_crashed_lock_holder_does_not_block_migrations_forever(_app: Application) {
    use std::io::BufRead as _;

    let directory = std::fs::canonicalize(lock_directory("crash")).unwrap();
    let lock_file = directory.join("tenancy_test_crash.sqlite-lock");
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "sqlite_lock_holder",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(LOCK_HOLDER_VAR, &lock_file)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    while !line.contains("LOCKED") {
        line.clear();
        assert!(
            stdout.read_line(&mut line).unwrap() > 0,
            "the holder exited without taking the lock"
        );
    }

    let tenants = lock_tenants();
    let team = Team("crash".into());
    let provision = tenants.provision(&team);
    tokio::pin!(provision);
    assert!(
        tokio::time::timeout(Duration::from_millis(1500), &mut provision)
            .await
            .is_err(),
        "provisioning didn't wait for the live holder"
    );

    child.kill().unwrap();
    child.wait().unwrap();
    let report = tokio::time::timeout(Duration::from_secs(15), provision)
        .await
        .expect("provisioning was still blocked after the holder died")
        .unwrap();
    assert!(report.ready);
    lock_tenants().deprovision(&team).await.unwrap();
}
