//! The `testing` feature: `as_tenant` and `with_tenant_database`, against a real PostgreSQL.

#![cfg(feature = "testing")]
// Tests stay async so `#[laravel::test]` runs them inside the application's context. Their
// futures hold the framework's query futures, which are large; boxing them would only add noise.
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use laravel::Application;
use laravel::db::AnyTransaction;
use laravel_rust_tenancy::database::{AnyDatabaseManager, TenantDatabaseManager as _};
use laravel_rust_tenancy::migrations::TenantMigrations;
use laravel_rust_tenancy::testing::{as_tenant, with_tenant_database};
use laravel_rust_tenancy::{Mode, TenancyError, tenant_migration};
use support::{
    PREFIX, Team, database_builder, database_url, process_key, scalar, unreachable_url,
    url_or_unreachable,
};

async fn create_notes(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query(support::q(
        "CREATE TABLE notes (id BIGSERIAL PRIMARY KEY, body TEXT NOT NULL)",
    ))
    .statement()
    .await?;
    Ok(())
}

fn app() -> Application {
    database_builder(&url_or_unreachable(), |_| {})
        .with_services(|app| {
            app.instance(TenantMigrations::new().add(
                "2026_12_02_000001_create_notes",
                tenant_migration!(create_notes),
            ));
        })
        .create()
}

async fn exists(database: &str) -> bool {
    AnyDatabaseManager::from_config()
        .unwrap()
        .exists(database)
        .await
        .unwrap()
}

#[laravel::test(app = app)]
async fn with_tenant_database_creates_migrates_and_drops_the_database(_app: Application) {
    if database_url("with_tenant_database_creates_migrates_and_drops_the_database").is_none() {
        return;
    }
    let team = Team(process_key("tf_create"));
    let database = format!("{PREFIX}{}", team.0);

    let count = with_tenant_database(&team, async {
        assert!(exists(&database).await, "the database wasn't created");
        as_tenant(&team, async {
            assert_eq!(scalar("SELECT current_database()::text").await, database);
            laravel::db::default_connection()
                .unwrap()
                .query(support::q("INSERT INTO notes (body) VALUES ('migrated')"))
                .statement()
                .await
                .unwrap();
            scalar("SELECT count(*)::text FROM notes").await
        })
        .await
        .unwrap()
    })
    .await
    .unwrap();

    assert_eq!(count, "1");
    assert!(!exists(&database).await, "the database wasn't dropped");
}

#[laravel::test(app = app)]
async fn with_tenant_database_drops_the_database_when_the_body_panics(_app: Application) {
    if database_url("with_tenant_database_drops_the_database_when_the_body_panics").is_none() {
        return;
    }
    let team = Team(process_key("tf_panic"));
    let database = format!("{PREFIX}{}", team.0);

    let outcome = futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(
        with_tenant_database(&team, async { panic!("the test body failed") }),
    ))
    .await;

    assert!(outcome.is_err(), "the panic wasn't resumed");
    assert!(!exists(&database).await, "the database outlived the panic");
}

#[laravel::test(app = app)]
async fn with_tenant_database_refuses_a_database_that_already_exists(_app: Application) {
    if database_url("with_tenant_database_refuses_a_database_that_already_exists").is_none() {
        return;
    }
    let team = Team(process_key("tf_exists"));
    let database = format!("{PREFIX}{}", team.0);
    let manager = AnyDatabaseManager::from_config().unwrap();
    manager.create(&database).await.unwrap();

    let mut ran = false;
    let error = with_tenant_database(&team, async { ran = true })
        .await
        .unwrap_err();
    manager.drop(&database).await.unwrap();

    assert!(!ran);
    assert!(
        matches!(
            error.downcast_ref(),
            Some(TenancyError::TestDatabaseExists { database: name }) if *name == database
        ),
        "{error}"
    );
}

fn single_app() -> Application {
    database_builder(&unreachable_url(), |config| {
        config.mode = Mode::SingleDatabase;
    })
    .create()
}

#[laravel::test(app = single_app)]
async fn with_tenant_database_is_for_database_per_tenant_mode(_app: Application) {
    let error = with_tenant_database(&Team("acme".into()), async {})
        .await
        .unwrap_err();
    assert!(
        matches!(
            error.downcast_ref(),
            Some(TenancyError::RequiresDatabaseMode { .. })
        ),
        "{error}"
    );
}
