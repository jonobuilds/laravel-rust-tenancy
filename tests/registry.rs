//! Milestone 3 behaviour that needs no database server: the boot check, connection
//! registration and eviction, central switching, and the database manager's prefix guard.
//!
//! Connections are lazy, so these applications point at a URL nothing listens on and never
//! connect.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(clippy::unused_async)]

mod support;

use std::num::NonZeroUsize;

use laravel::Application;
use laravel::config::Env;
use laravel_rust_tenancy::database::{
    AnyDatabaseManager, MySqlDatabaseManager, PostgresDatabaseManager, SqliteDatabaseManager,
    TenantDatabaseManager,
};
use laravel_rust_tenancy::{
    Mode, TenancyConfig, TenancyError, TenancyServiceProvider, Tenant, tenancy,
};
use support::{CENTRAL, PREFIX, Team, database_app, unreachable_url};

fn registered_tenants() -> Vec<String> {
    laravel::db::manager()
        .connection_names()
        .into_iter()
        .filter(|name| name.starts_with("tenant_") && name != "tenant_template")
        .collect()
}

fn unpinned_app(mode: Mode) -> Application {
    Application::configure()
        .with_config(|config, _env| support::tenant_cache_store(config))
        .replace_env(Env::from_iter([("APP_ENV", "testing")]))
        .with_providers(|providers| {
            providers.add(TenancyServiceProvider);
        })
        .with_config(move |config, _env| {
            config.section_mut::<TenancyConfig>().mode = mode;
        })
        .create()
}

// Invariant 7: the boot check.

#[laravel::test]
async fn database_mode_refuses_to_boot_with_unpinned_drivers() {
    let error = unpinned_app(Mode::Database).boot().await.unwrap_err();

    let Some(TenancyError::CentralConnectionsUnset { settings }) = error.downcast_ref() else {
        panic!("expected CentralConnectionsUnset, got {error}");
    };
    // One error lists every missing setting.
    assert!(settings.len() > 1, "{settings:?}");
    assert!(
        settings
            .iter()
            .any(|setting| setting.contains("job batches")),
        "{settings:?}"
    );
    for setting in settings {
        assert!(error.to_string().contains(setting.as_str()));
    }
}

#[laravel::test]
async fn single_database_mode_boots_with_unpinned_drivers() {
    unpinned_app(Mode::SingleDatabase).boot().await.unwrap();
}

#[laravel::test]
async fn database_mode_boots_with_every_driver_pinned() {
    database_app(&unreachable_url(), |_| {})
        .boot()
        .await
        .unwrap();
}

// Connection registration and the LRU.

fn small_cache_app() -> Application {
    database_app(&unreachable_url(), |config| {
        config.connection_cache_size = NonZeroUsize::new(2).unwrap();
    })
}

#[laravel::test(app = small_cache_app)]
async fn run_registers_the_tenant_connection_and_switches_to_it(_app: Application) {
    let name = tenancy::run(&Team("acme".into()), async {
        laravel::db::manager().default_connection_name()
    })
    .await
    .unwrap();

    assert_eq!(name, "tenant_acme");
    assert_eq!(registered_tenants(), ["tenant_acme"]);
    assert_eq!(laravel::db::manager().default_connection_name(), CENTRAL);

    let target = support::connection_target("tenant_acme");
    let expected = if support::driver() == support::TestDriver::Sqlite {
        format!("/{PREFIX}acme.sqlite")
    } else {
        format!("/{PREFIX}acme")
    };
    assert!(target.ends_with(&expected), "{target}");
}

#[laravel::test(app = small_cache_app)]
async fn idle_connections_beyond_the_cache_size_are_evicted(_app: Application) {
    for key in ["a", "b", "c"] {
        tenancy::run(&Team(key.into()), async {}).await.unwrap();
    }

    assert_eq!(registered_tenants(), ["tenant_b", "tenant_c"]);

    tenancy::run(&Team("b".into()), async {}).await.unwrap();
    tenancy::run(&Team("d".into()), async {}).await.unwrap();
    assert_eq!(registered_tenants(), ["tenant_b", "tenant_d"]);
}

fn one_connection_app() -> Application {
    database_app(&unreachable_url(), |config| {
        config.connection_cache_size = NonZeroUsize::new(1).unwrap();
    })
}

#[laravel::test(app = one_connection_app)]
async fn connections_in_use_are_never_evicted(_app: Application) {
    tenancy::run(&Team("a".into()), async {
        tenancy::run(&Team("b".into()), async {
            assert_eq!(registered_tenants(), ["tenant_a", "tenant_b"]);
            assert_eq!(laravel::db::manager().default_connection_name(), "tenant_b");
        })
        .await
        .unwrap();

        // `a` is still in use; `b` is idle, so it can go once the cache is over its size.
        assert_eq!(laravel::db::manager().default_connection_name(), "tenant_a");
        assert!(registered_tenants().contains(&"tenant_a".to_owned()));
    })
    .await
    .unwrap();
}

#[laravel::test(app = small_cache_app)]
async fn central_switches_back_to_the_central_connection(_app: Application) {
    tenancy::run(&Team("acme".into()), async {
        let inside =
            tenancy::central(async { laravel::db::manager().default_connection_name() }).await;
        assert_eq!(inside, CENTRAL);
        assert_eq!(
            laravel::db::manager().default_connection_name(),
            "tenant_acme"
        );
    })
    .await
    .unwrap();
}

#[derive(Clone)]
struct Hijacker;

impl Tenant for Hijacker {
    fn tenant_key(&self) -> String {
        "hijack".into()
    }

    fn connection_name(&self) -> String {
        CENTRAL.into()
    }
}

#[laravel::test(app = small_cache_app)]
async fn a_tenant_cannot_take_over_a_configured_connection(_app: Application) {
    let mut ran = false;
    let error = tenancy::run(&Hijacker, async { ran = true })
        .await
        .unwrap_err();

    assert!(!ran);
    assert!(matches!(
        error.downcast_ref(),
        Some(TenancyError::ConnectionNameTaken { .. })
    ));
    let config = laravel::db::manager().configuration(CENTRAL).unwrap();
    let laravel::config::database::Source::Url(url) = config.source else {
        panic!("expected a URL source");
    };
    assert_eq!(
        url,
        unreachable_url(),
        "the central connection was replaced"
    );
}

fn missing_template_app() -> Application {
    database_app(&unreachable_url(), |config| {
        config.template_connection = "missing".into();
    })
}

#[laravel::test(app = missing_template_app)]
async fn a_missing_template_fails_closed(_app: Application) {
    let mut ran = false;
    let error = tenancy::run(&Team("acme".into()), async { ran = true })
        .await
        .unwrap_err();

    assert!(!ran);
    assert!(matches!(
        error.downcast_ref(),
        Some(TenancyError::UnsupportedTemplate { .. })
    ));
}

fn long_prefix_app() -> Application {
    database_app(&unreachable_url(), |config| {
        // Long enough for every driver: PostgreSQL allows 63, MySQL 64 and SQLite 128.
        config.database_prefix = "p".repeat(70);
    })
}

#[laravel::test(app = long_prefix_app)]
async fn database_names_longer_than_the_driver_allows_fail_closed(_app: Application) {
    let key = "k".repeat(64);
    let error = tenancy::run(&Team(key), async {}).await.unwrap_err();

    assert!(matches!(
        error.downcast_ref(),
        Some(TenancyError::DatabaseNameTooLong { .. })
    ));
}

// The prefix guard on the drop path. The admin connection points at a URL nothing listens on,
// so even a broken guard couldn't reach a server: the error proves the guard refused first.

fn is_outside_prefix(error: &laravel::Error, expected: &str) -> bool {
    matches!(
        error.downcast_ref(),
        Some(TenancyError::OutsidePrefix { action, .. }) if *action == expected
    )
}

#[laravel::test(app = small_cache_app)]
async fn the_manager_refuses_to_drop_databases_outside_its_prefix(_app: Application) {
    let manager = AnyDatabaseManager::from_config().unwrap();
    assert_eq!(manager.prefix(), Some(PREFIX));

    for name in [
        "postgres",
        "laravel",
        "tenancy_tes",
        "tenant_acme",
        "xtenancy_test_a",
    ] {
        let error = manager.drop(name).await.unwrap_err();
        assert!(is_outside_prefix(&error, "drop"), "{name}: {error}");

        let error = manager.create(name).await.unwrap_err();
        assert!(is_outside_prefix(&error, "create"), "{name}: {error}");
    }
}

#[laravel::test(app = small_cache_app)]
async fn a_prefixed_name_passes_the_guard_and_reaches_the_server(_app: Application) {
    let manager = AnyDatabaseManager::from_config().unwrap();

    // Nothing listens at the admin URL, so the statement fails to connect, not at the guard.
    let error = manager.drop("tenancy_test_probe").await.unwrap_err();
    assert!(!is_outside_prefix(&error, "drop"), "{error}");
}

#[laravel::test(app = small_cache_app)]
async fn the_manager_rejects_unsafe_names_before_the_guard(_app: Application) {
    let manager = AnyDatabaseManager::from_config().unwrap();

    let error = manager
        .drop("tenancy_test_\"; DROP DATABASE postgres; --")
        .await
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref(),
        Some(TenancyError::InvalidDatabaseName { .. })
    ));
}

#[laravel::test(app = small_cache_app)]
async fn an_empty_prefix_restriction_is_refused(_app: Application) {
    let admin = laravel::db::connection(CENTRAL).unwrap();
    let error = match support::driver() {
        support::TestDriver::Postgres => PostgresDatabaseManager::new(admin)
            .unwrap()
            .restrict_to_prefix("")
            .map(drop),
        support::TestDriver::MySql => MySqlDatabaseManager::new(admin)
            .unwrap()
            .restrict_to_prefix("")
            .map(drop),
        support::TestDriver::Sqlite => SqliteDatabaseManager::new(support::sqlite_dir())
            .unwrap()
            .restrict_to_prefix("")
            .map(drop),
    }
    .unwrap_err();

    assert!(matches!(
        error.downcast_ref(),
        Some(TenancyError::InvalidDatabasePrefix { .. })
    ));
}
