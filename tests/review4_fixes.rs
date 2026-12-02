//! Tests for the fixes to REVIEW-4's findings and unverified suspicions, beyond the review's own
//! `tests/review4.rs`. Run on each driver with `TENANCY_TEST_DRIVER` (see `tests/support/mod.rs`).

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use laravel::Application;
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
        // The tenant's file exists first; the central URL is a symlink to it, with another stem.
        let tenant = support::sqlite_dir().join(format!("{PREFIX}{}.sqlite", linked_key()));
        let _ = std::fs::write(&tenant, b"");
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
    let tenant = support::sqlite_dir().join(format!("{PREFIX}{key}.sqlite"));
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
