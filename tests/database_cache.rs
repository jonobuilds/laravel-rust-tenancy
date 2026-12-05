//! The `tenancy-database` cache driver: the framework's `cache` and `cache_locks` tables on the
//! central connection, kept per tenant. On the driver `TENANCY_TEST_DRIVER` selects; skips
//! without `TENANCY_TEST_DATABASE_URL`, except on SQLite.
//!
//! What `tenancy:install` relies on it for: password reset tokens and rate limits that survive a
//! restart (they're rows in the central database, not memory), that other servers share, and
//! that stay apart per tenant even inside a tenant's scope, where the default connection is the
//! tenant's.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use laravel::Application;
use laravel::config::cache::StoreConfig;
use laravel::db::col;
use laravel::rate_limit::{self, Limit};
use laravel::testing::MakesConsoleRequests as _;
use laravel::time::ToSpan as _;
use laravel_rust_tenancy::cache::{DATABASE_DRIVER, DatabaseStoreSettings};
use laravel_rust_tenancy::{TenancyError, tenancy};
use support::{
    CENTRAL, PREFIX, Team, database_builder_on, database_url, process_key, url_or_unreachable,
    with_database, with_database_name, with_keys,
};

laravel::db::migrations!(fn cache_tables = "tests/support/cache_migrations");

/// The key Laravel's password broker uses for user 1.
const KEY: &str = "password_reset:web:1";

fn central() -> String {
    format!("{PREFIX}{}", process_key("database_cache"))
}

fn app() -> Application {
    let url = url_or_unreachable();
    database_builder_on(&url, &with_database_name(&url, &central()), |_| {})
        .with_migrations(cache_tables())
        .with_config(|config, _env| {
            config.cache.add_store(
                "tenant",
                StoreConfig::custom(DATABASE_DRIVER).settings(DatabaseStoreSettings::default()),
            );
            // The boot check accepts a `tenancy-database` default store.
            config.cache.default = "tenant".into();
        })
        .create()
}

fn team(key: &str) -> Team {
    Team(key.into())
}

async fn inside<F: Future>(key: &str, work: F) -> F::Output {
    // `key` is a provisioned test tenant's.
    tenancy::run(&team(key), work).await.unwrap()
}

#[laravel::test(app = app)]
#[expect(clippy::too_many_lines, reason = "one walk-through")]
async fn the_database_store_keeps_tenants_apart_and_persists(app: Application) {
    let Some(url) = database_url("the_database_store_keeps_tenants_apart_and_persists") else {
        return;
    };
    with_database(&url, &central(), async {
        app.command("migrate").await.assert_successful();
        let keys = ["a", "b"]
            .map(|t| process_key(&format!("dbcache_{t}")))
            .to_vec();
        with_keys(&url, keys, |teams| async move {
            let (acme, globex) = (teams[0].0.clone(), teams[1].0.clone());
            let store = laravel::cache::manager().default_store().unwrap();

            // A value written as acme is acme's only.
            let writer = store.clone();
            inside(&acme, async move {
                writer.put(KEY, "acme's token", 10.minutes()).await
            })
            .await
            .unwrap();
            let reader = store.clone();
            let globex_read = inside(&globex, async move { reader.get::<String>(KEY).await })
                .await
                .unwrap();
            assert_eq!(globex_read, None, "globex read acme's entry");
            let reader = store.clone();
            let acme_read = inside(&acme, async move { reader.get::<String>(KEY).await })
                .await
                .unwrap();
            assert_eq!(acme_read.as_deref(), Some("acme's token"));
            let reader = store.clone();
            let central_read = reader.get::<String>(KEY).await.unwrap();
            assert_eq!(central_read, None, "central code read acme's entry");

            // It's a row in the central `cache` table, under acme's segment: it outlives the
            // process, and every server reading that database sees it.
            let keys: Vec<String> = laravel::db::connection(CENTRAL)
                .unwrap()
                .table("cache")
                .pluck("key")
                .await
                .unwrap();
            assert!(
                keys.iter()
                    .any(|key| key.starts_with(&format!("tenant:{acme}:"))
                        && key.ends_with("password_reset:web:1")),
                "{keys:?}"
            );

            // add, increment and forget, per tenant.
            let (a, b) = (store.clone(), store.clone());
            let added = inside(&acme, async move {
                let first = a.add("visits", 1_i64, 1.minutes()).await?;
                let again = a.add("visits", 5_i64, 1.minutes()).await?;
                let now = a.increment("visits", 2).await?;
                Ok::<_, laravel::Error>((first, again, now))
            })
            .await
            .unwrap();
            assert_eq!(added, (true, false, Some(3)));
            let globex_visits = inside(&globex, async move { b.get::<i64>("visits").await })
                .await
                .unwrap();
            assert_eq!(globex_visits, None);
            let forgetter = store.clone();
            let forgot = inside(&acme, async move { forgetter.forget(KEY).await })
                .await
                .unwrap();
            assert!(forgot);

            // Two tenants hold the same-named lock at once; a second owner in one tenant can't.
            let (first, second, third) = (store.clone(), store.clone(), store.clone());
            let acme_lock = inside(&acme, async move {
                first.lock("import", 30.seconds()).acquire().await
            })
            .await
            .unwrap();
            let globex_lock = inside(&globex, async move {
                second.lock("import", 30.seconds()).acquire().await
            })
            .await
            .unwrap();
            let acme_again = inside(&acme, async move {
                third.lock("import", 30.seconds()).acquire().await
            })
            .await
            .unwrap();
            assert!(acme_lock && globex_lock && !acme_again);

            // Rate limits (compare and swap) count per tenant: the login limiter's shape.
            let limit = Limit::per_minute(2);
            inside(&acme, async move {
                for _ in 0..2 {
                    rate_limit::hit("login:ann", limit).await.unwrap();
                }
            })
            .await;
            let acme_limited = inside(
                &acme,
                async move { rate_limit::check("login:ann", limit).await },
            )
            .await
            .unwrap();
            let globex_limited = inside(&globex, async move {
                rate_limit::check("login:ann", limit).await
            })
            .await
            .unwrap();
            assert!(acme_limited.is_err(), "acme wasn't limited after two hits");
            assert!(globex_limited.is_ok(), "globex shared acme's counter");

            // A tenant can't flush; central code can.
            let flusher = store.clone();
            let refused = inside(&acme, async move { flusher.flush().await }).await;
            assert!(
                matches!(
                    refused.as_ref().map_err(|error| error.downcast_ref()),
                    Err(Some(TenancyError::TenantFlush))
                ),
                "{refused:?}"
            );
            store.flush().await.unwrap();
            let left: u64 = laravel::db::connection(CENTRAL)
                .unwrap()
                .table("cache")
                .filter(col("key").is_not_null())
                .count()
                .await
                .unwrap();
            assert_eq!(left, 0);
        })
        .await;
    })
    .await;
}
