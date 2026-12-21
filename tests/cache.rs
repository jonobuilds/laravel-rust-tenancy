//! Milestone 6: `TenantCache` keys, locks and rate limits, on the in-memory store.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(clippy::unused_async)]

mod support;

use laravel::Application;
use laravel::rate_limit::Limit;
use laravel::time::ToSpan as _;
use laravel_rust_tenancy::cache::TenantCache;
use laravel_rust_tenancy::{Mode, TenancyError, tenancy};
use support::{Team, database_builder, unreachable_url};

fn app() -> Application {
    // `TenantCache` over the plain `memory` store, so the test can read its raw keys: the
    // default store is shared on purpose.
    database_builder(&unreachable_url(), |config| {
        config.mode = Mode::SingleDatabase;
        config.allow_shared_default_cache = true;
    })
    .with_config(|config, _env| config.cache.default = "memory".into())
    .create()
}

fn a() -> Team {
    Team("tenant_a".into())
}

fn b() -> Team {
    Team("tenant_b".into())
}

fn is_no_tenant(error: &laravel::Error) -> bool {
    error.downcast_ref() == Some(&TenancyError::NoTenant)
}

#[laravel::test(app = app)]
async fn values_are_kept_apart_per_tenant(_app: Application) {
    let cache = TenantCache::default_store().unwrap();

    tenancy::run(&a(), cache.put("report", "A's report", 1.minutes()))
        .await
        .unwrap()
        .unwrap();
    tenancy::run(&b(), cache.put("report", "B's report", 1.minutes()))
        .await
        .unwrap()
        .unwrap();

    let read = |team: Team| {
        let cache = cache.clone();
        async move {
            tenancy::run(&team, cache.get::<String>("report"))
                .await
                .unwrap()
                .unwrap()
        }
    };
    assert_eq!(read(a()).await.as_deref(), Some("A's report"));
    assert_eq!(read(b()).await.as_deref(), Some("B's report"));

    // The underlying store holds them under tenant-prefixed keys, and nothing unprefixed.
    let store = laravel::cache::manager().default_store().unwrap();
    assert_eq!(
        store
            .get::<String>("tenant:tenant_a:report")
            .await
            .unwrap()
            .as_deref(),
        Some("A's report")
    );
    assert!(store.get::<String>("report").await.unwrap().is_none());

    tenancy::run(&a(), cache.forget("report"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(read(a()).await, None);
    assert_eq!(read(b()).await.as_deref(), Some("B's report"));
}

#[laravel::test(app = app)]
async fn every_operation_refuses_outside_a_tenant(_app: Application) {
    let cache = TenantCache::default_store().unwrap();

    assert!(is_no_tenant(
        &cache.get::<String>("report").await.unwrap_err()
    ));
    assert!(is_no_tenant(
        &cache.put("report", "x", 1.minutes()).await.unwrap_err()
    ));
    assert!(is_no_tenant(
        &cache.lock("import", 1.minutes()).unwrap_err()
    ));
    assert!(is_no_tenant(
        &TenantCache::attempt("login", Limit::per_minute(1))
            .await
            .unwrap_err()
    ));
    assert!(is_no_tenant(
        &tenancy::central(async { cache.has("report").await })
            .await
            .unwrap_err()
    ));
}

#[laravel::test(app = app)]
async fn two_tenants_can_hold_the_same_named_lock_at_once(_app: Application) {
    let cache = TenantCache::default_store().unwrap();
    let lock = |team: Team| {
        let cache = cache.clone();
        async move {
            tenancy::run(&team, async { cache.lock("import", 1.minutes()) })
                .await
                .unwrap()
                .unwrap()
        }
    };

    let a_lock = lock(a()).await;
    let b_lock = lock(b()).await;
    assert!(a_lock.acquire().await.unwrap(), "A takes its lock");
    assert!(
        b_lock.acquire().await.unwrap(),
        "B takes the same name at the same time"
    );

    // Within one tenant, the lock still excludes.
    let a_again = lock(a()).await;
    assert!(
        !a_again.acquire().await.unwrap(),
        "A's second holder is refused"
    );

    assert!(a_lock.release().await.unwrap());
    assert!(
        a_again.acquire().await.unwrap(),
        "A's lock is free once released"
    );
    assert!(b_lock.release().await.unwrap());
}

#[laravel::test(app = app)]
async fn rate_limits_are_counted_per_tenant(_app: Application) {
    let attempt = |team: Team| async move {
        tenancy::run(&team, TenantCache::attempt("exports", Limit::per_minute(1)))
            .await
            .unwrap()
            .unwrap()
    };

    assert!(attempt(a()).await.is_ok(), "A's first attempt");
    assert!(attempt(a()).await.is_err(), "A is over its limit");
    assert!(attempt(b()).await.is_ok(), "B has its own limit");

    // Laravel's own limiter, with the same key, is unaffected by the tenants' attempts.
    assert!(
        laravel::rate_limit::attempt("exports", Limit::per_minute(1))
            .await
            .unwrap()
            .is_ok()
    );
}
