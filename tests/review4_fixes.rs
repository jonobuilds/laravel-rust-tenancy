//! Tests for the fixes to REVIEW-4's findings and unverified suspicions, beyond the review's own
//! `tests/review4.rs`. Run on each driver with `TENANCY_TEST_DRIVER` (see `tests/support/mod.rs`).

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use laravel::Application;
use laravel_rust_tenancy::database::TenantDatabaseManager as _;
use laravel_rust_tenancy::resolvers::find_with;
use laravel_rust_tenancy::{TenancyError, TenantKey, Tenants, tenancy};
use support::{
    PREFIX, Team, TestDriver, database_builder_on, driver, process_key, url_or_unreachable,
};

fn is(error: &laravel::Error, expected: fn(&TenancyError) -> bool) -> bool {
    error.downcast_ref::<TenancyError>().is_some_and(expected)
}

fn tenants() -> Tenants {
    Tenants::new(find_with(|key: TenantKey| async move {
        Ok(Some(Team(key.into())))
    }))
}

// ---------------------------------------------------------------------------------------------
// R4-9 and suspicion 8: the central SQLite file reached through a symlink with another stem.
// ---------------------------------------------------------------------------------------------

fn linked_key() -> String {
    process_key("r4link_central")
}

fn linked_central() -> std::path::PathBuf {
    support::sqlite_dir().join(format!("central_link_{}.sqlite", std::process::id()))
}

fn linked_central_app() -> Application {
    let url = url_or_unreachable();
    let central = if driver() == TestDriver::Sqlite {
        // The central URL is a symlink, with another stem, to the tenant's file (made by the
        // test, after the suite's sweep).
        let tenant = support::sqlite_dir().join(format!("{PREFIX}{}.sqlite", linked_key()));
        let link = linked_central();
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&tenant, &link).unwrap();
        format!("sqlite://{}?mode=rwc", link.display())
    } else {
        url.clone()
    };
    database_builder_on(&url, &central, |_| {})
        .with_services(|app| {
            app.instance(tenants());
        })
        .create()
}

/// The central file, reached through a symlink whose name has another stem, is still the
/// central file: the tenant whose file it is can't be entered, provisioned or dropped.
#[laravel::test(app = linked_central_app)]
async fn sqlite_central_file_through_a_symlink_is_protected(_app: Application) {
    if driver() != TestDriver::Sqlite {
        return;
    }
    let key = linked_key();
    support::sweep(&url_or_unreachable()).await;
    let tenant = support::sqlite_dir().join(format!("{PREFIX}{key}.sqlite"));
    std::fs::write(&tenant, b"").unwrap();
    let entered = tenancy::run(&Team(key.clone()), async {}).await;
    assert!(
        entered
            .as_ref()
            .is_err_and(|error| is(error, |error| matches!(
                error,
                TenancyError::TenantIsCentral { .. }
            ))),
        "{entered:?}"
    );
    let provisioned = tenants().provision(&Team(key.clone())).await;
    assert!(
        provisioned
            .as_ref()
            .is_err_and(|error| is(error, |error| matches!(
                error,
                TenancyError::ProtectedDatabase { .. }
            ))),
        "{provisioned:?}"
    );
    let deprovisioned = tenants().deprovision(&Team(key)).await;
    assert!(deprovisioned.is_err(), "{deprovisioned:?}");
    assert!(tenant.exists(), "the central file was dropped");
    laravel::db::manager().disconnect(support::CENTRAL);
    let _ = std::fs::remove_file(linked_central());
    let _ = std::fs::remove_file(tenant);
}

// ---------------------------------------------------------------------------------------------
// R4-11: readiness is checked again on an interval, and the marker carries an identity.
// ---------------------------------------------------------------------------------------------

fn no_interval_app() -> Application {
    support::database_builder(&url_or_unreachable(), |config| {
        config.readiness_revalidate_interval = std::time::Duration::ZERO;
    })
    .with_services(|app| {
        app.instance(tenants());
    })
    .create()
}

fn tenant_database(key: &str) -> String {
    let config = laravel::config();
    support::database_name(config.section::<laravel_rust_tenancy::TenancyConfig>(), key)
}

async fn first_note() -> laravel::Result<Option<String>> {
    laravel::db::default_connection()?
        .query("SELECT body FROM notes WHERE id = 1")
        .scalar::<String>()
        .await
}

/// With no interval, the first entry after another process dropped and recreated the database
/// is refused, on every driver.
#[laravel::test(app = no_interval_app)]
async fn r4_11_with_no_interval(_app: Application) {
    let Some(url) = support::database_url("r4_11_with_no_interval") else {
        return;
    };
    let admin_url = url.clone();
    support::with_tenants(&url, &["r4now"], |teams| async move {
        let team = teams[0].clone();
        Box::pin(tenancy::run(&team, async {
            support::execute("CREATE TABLE notes (id BIGINT PRIMARY KEY, body TEXT NOT NULL)")
                .await;
        }))
        .await
        .unwrap();
        let database = tenant_database(&team.0);
        let (other, admin) = support::admin_manager(&admin_url);
        other.drop(&database).await.unwrap();
        other.create(&database).await.unwrap();
        if let Some(admin) = admin {
            admin.close().await;
        }
        let entered = Box::pin(tenancy::run(&team, first_note())).await;
        assert!(
            entered
                .as_ref()
                .is_err_and(|error| is(error, |error| matches!(
                    error,
                    TenancyError::TenantNotReady { .. }
                ))),
            "{entered:?}"
        );
    })
    .await;
}

/// Another process drops the tenant's database and provisions a new one under the same key: a
/// new identity. The next check here sees the identity changed, forgets the old connection, and
/// serves the new database, never the old one's rows.
#[laravel::test(app = no_interval_app)]
async fn r4_11_a_reprovisioned_database_is_served_afresh(_app: Application) {
    let Some(url) = support::database_url("r4_11_a_reprovisioned_database_is_served_afresh") else {
        return;
    };
    let admin_url = url.clone();
    support::with_tenants(&url, &["r4again"], |teams| async move {
        let team = teams[0].clone();
        Box::pin(tenancy::run(&team, async {
            support::execute("CREATE TABLE notes (id BIGINT PRIMARY KEY, body TEXT NOT NULL)")
                .await;
            support::execute("INSERT INTO notes VALUES (1, 'the previous tenant''s')").await;
        }))
        .await
        .unwrap();
        let database = tenant_database(&team.0);
        let (other, admin) = support::admin_manager(&admin_url);
        other.drop(&database).await.unwrap();
        other.create(&database).await.unwrap();
        support::mark_ready(&admin_url, &database).await;
        if let Some(admin) = admin {
            admin.close().await;
        }
        let entered = Box::pin(tenancy::run(&team, first_note())).await.unwrap();
        assert!(
            !matches!(&entered, Ok(Some(body)) if body.starts_with("the previous")),
            "the old database's row was served: {entered:?}"
        );
        assert!(
            entered.is_err(),
            "the new database has no notes table: {entered:?}"
        );
    })
    .await;
}
