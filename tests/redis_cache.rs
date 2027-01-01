//! The `tenancy-redis` cache driver (REVIEW-2 F6), against a real Redis server.
//!
//! Reads the server from `TENANCY_TEST_REDIS_URL` only. Unset, the tests skip locally and fail
//! when `CI=true`. Every key they write starts with `tenancy_test_{pid}:`, and the store's
//! `flush` deletes only keys with its prefix, which the flush test checks against a key of its
//! own outside the prefix.

#![cfg(feature = "redis")]
// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(clippy::unused_async, missing_docs)]

mod support;

use std::io::Write as _;

use laravel::Application;
use laravel::config::cache::StoreConfig;
use laravel::config::redis::ConnectionConfig;
use laravel::redis::Commands as _;
use laravel::time::ToSpan as _;
use laravel_rust_tenancy::cache::{REDIS_DRIVER, RedisStoreSettings};
use laravel_rust_tenancy::{TenancyError, tenancy};
use support::{Team, database_builder, unreachable_url};

const URL_VAR: &str = "TENANCY_TEST_REDIS_URL";

/// The key Laravel's password broker uses for user 1.
const KEY: &str = "password_reset:web:1";

fn redis_url(test: &str) -> Option<String> {
    match std::env::var(URL_VAR) {
        Ok(url) if !url.is_empty() => Some(url),
        _ if std::env::var("CI").as_deref() == Ok("true") => {
            panic!("{URL_VAR} must be set when CI=true; `{test}` needs a Redis server")
        }
        _ => {
            let _ = writeln!(
                std::io::stderr(),
                "SKIPPED {test}: set {URL_VAR} to a Redis URL to run Redis cache tests"
            );
            None
        }
    }
}

fn prefix() -> String {
    format!("tenancy_test_{}:", std::process::id())
}

fn app() -> Application {
    // Unset, the URL is never connected to: the tests return before touching the store.
    let url = std::env::var(URL_VAR).unwrap_or_else(|_| "redis://127.0.0.1:1".into());
    database_builder(&unreachable_url(), |_| {})
        .with_config(move |config, _env| {
            config
                .redis
                .add_connection("default", ConnectionConfig::new(url.clone()))
                .add_connection("cache", ConnectionConfig::new(url));
            config.cache.add_store(
                "tenant_redis",
                StoreConfig::custom(REDIS_DRIVER).settings(RedisStoreSettings {
                    prefix: prefix(),
                    ..RedisStoreSettings::default()
                }),
            );
            // The boot check accepts a `tenancy-redis` default store.
            config.cache.default = "tenant_redis".into();
        })
        .create()
}

fn team(key: &str) -> Team {
    Team(key.into())
}

#[laravel::test(app = app)]
async fn the_default_redis_store_keeps_tenants_apart(_app: Application) {
    if redis_url("the_default_redis_store_keeps_tenants_apart").is_none() {
        return;
    }
    let store = laravel::cache::manager().default_store().unwrap();

    let writer = store.clone();
    tenancy::run(&team("acme"), async move {
        writer.put(KEY, "acme's token", 1.minutes()).await
    })
    .await
    .unwrap()
    .unwrap();
    let reader = store.clone();
    let globex = tenancy::run(
        &team("globex"),
        async move { reader.get::<String>(KEY).await },
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(globex, None, "globex read acme's entry");
    let reader = store.clone();
    let acme = tenancy::run(
        &team("acme"),
        async move { reader.get::<String>(KEY).await },
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(acme.as_deref(), Some("acme's token"));

    // Two tenants hold the same-named lock at once.
    let (first, second) = (store.clone(), store.clone());
    let acme_lock = tenancy::run(&team("acme"), async move {
        first.lock("import", 30.seconds()).acquire().await
    })
    .await
    .unwrap()
    .unwrap();
    let globex_lock = tenancy::run(&team("globex"), async move {
        second.lock("import", 30.seconds()).acquire().await
    })
    .await
    .unwrap()
    .unwrap();
    assert!(acme_lock && globex_lock);

    // A tenant can't flush; central code can, and only the store's own keys go.
    let flusher = store.clone();
    let refused = tenancy::run(&team("acme"), async move { flusher.flush().await })
        .await
        .unwrap();
    assert!(
        matches!(
            refused.as_ref().map_err(|error| error.downcast_ref()),
            Err(Some(TenancyError::TenantFlush))
        ),
        "{refused:?}"
    );

    let mut raw = laravel::redis::connection("cache").unwrap();
    let outside = format!("tenancy_test_outside_{}", std::process::id());
    raw.set(&outside, "keep me").await.unwrap();
    store.flush().await.unwrap();
    let survived: Option<String> = raw.get(&outside).await.unwrap();
    raw.del(&outside).await.unwrap();
    assert_eq!(
        survived.as_deref(),
        Some("keep me"),
        "flush deleted a key outside its prefix"
    );
    let reader = store.clone();
    let after = tenancy::run(
        &team("acme"),
        async move { reader.get::<String>(KEY).await },
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(after, None, "flush left the store's own keys");
    let mut leftovers: Vec<String> = raw.keys(format!("{}*", prefix())).await.unwrap();
    leftovers.retain(|key| !key.contains("import"));
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

/// `redis::key`: a key of each tenant's own for direct commands, and `redis::forget_all`.
#[laravel::test(app = app)]
async fn direct_keys_are_the_tenants_own(_app: Application) {
    use laravel_rust_tenancy::{TenantKey, redis};
    if redis_url("direct_keys_are_the_tenants_own").is_none() {
        return;
    }
    // One is the start of the other.
    let short = support::process_key("rk");
    let long = format!("{short}x");
    for (tenant, value) in [(&short, "short"), (&long, "long")] {
        tenancy::run(&team(tenant), async {
            let key = redis::key("visits").unwrap();
            assert_eq!(key, format!("tenant_redis:{tenant}:visits"));
            laravel::redis::set(key, value).await.unwrap();
        })
        .await
        .unwrap();
    }
    assert!(redis::key("visits").is_err(), "no tenant");

    let connection = laravel::redis::connection("default").unwrap();
    let parsed = TenantKey::parse(&short).unwrap();
    let refused = tenancy::run(&team(&long), redis::forget_all(&connection, &parsed))
        .await
        .unwrap();
    assert!(refused.is_err(), "another tenant's");
    redis::forget_all(&connection, &parsed).await.unwrap();
    let read = async |tenant: &str| {
        laravel::redis::get(format!("tenant_redis:{tenant}:visits"))
            .await
            .unwrap()
    };
    assert_eq!(read(&short).await, None);
    assert_eq!(read(&long).await.as_deref(), Some("long"));
    redis::forget_all(&connection, &TenantKey::parse(&long).unwrap())
        .await
        .unwrap();
}
