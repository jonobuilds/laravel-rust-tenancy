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

use std::time::Duration;

use laravel::Application;
use laravel::config::cache::{DatabaseStore as FrameworkDatabaseStore, StoreConfig};
use laravel::db::col;
use laravel::rate_limit::{self, Limit};
use laravel::testing::MakesConsoleRequests as _;
use laravel::time::ToSpan as _;
use laravel_rust_tenancy::cache::{DATABASE_DRIVER, DatabaseStoreSettings, MEMORY_DRIVER};
use laravel_rust_tenancy::{TenancyError, tenancy};
use support::{
    CENTRAL, PREFIX, Team, TestDriver, database_builder_on, database_url, driver, process_key,
    url_or_unreachable, with_database, with_database_name, with_keys,
};

laravel::db::migrations!(fn cache_tables = "tests/support/cache_migrations");

/// The key Laravel's password broker uses for user 1.
const KEY: &str = "password_reset:web:1";

/// Each test's central database, so the tests run in parallel.
fn central(test: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("dbcache_{test}")))
}

fn app() -> Application {
    app_on("persists")
}

fn locks_app() -> Application {
    app_on("locks")
}

fn long_keys_app() -> Application {
    app_on("long")
}

fn collation_app() -> Application {
    app_on("collation")
}

fn app_on(test: &'static str) -> Application {
    let url = url_or_unreachable();
    database_builder_on(&url, &with_database_name(&url, &central(test)), |_| {})
        .with_migrations(cache_tables())
        .with_config(move |config, _env| {
            config.cache.add_store(
                "tenant",
                StoreConfig::custom(DATABASE_DRIVER).settings(DatabaseStoreSettings::default()),
            );
            // The boot check accepts a `tenancy-database` default store.
            config.cache.default = "tenant".into();
            config
                .cache
                .add_store("memory", StoreConfig::custom(MEMORY_DRIVER));
            // The framework's own store, on the same tables.
            config.cache.add_store(
                "framework",
                StoreConfig::Database(FrameworkDatabaseStore::new().connection(CENTRAL)),
            );
            // Stores that must refuse to start: a tenant's connection, and the tenant template.
            for (name, connection) in [
                ("on_tenant", "tenant_acme"),
                ("on_template", "tenant_template"),
            ] {
                config.cache.add_store(
                    name,
                    StoreConfig::custom(DATABASE_DRIVER).settings(DatabaseStoreSettings {
                        connection: connection.into(),
                        ..DatabaseStoreSettings::default()
                    }),
                );
            }
            #[cfg(feature = "redis")]
            if let Some(url) = redis_url() {
                config
                    .redis
                    .add_connection("cache", laravel::config::redis::ConnectionConfig::new(url));
                config.cache.add_store(
                    "redis",
                    StoreConfig::custom(laravel_rust_tenancy::cache::REDIS_DRIVER).settings(
                        laravel_rust_tenancy::cache::RedisStoreSettings {
                            prefix: format!("{PREFIX}{}:", process_key(&format!("dbcache_{test}"))),
                            ..Default::default()
                        },
                    ),
                );
            }
        })
        .create()
}

/// `TENANCY_TEST_REDIS_URL`, when set: the lock tests then also run on `tenancy-redis`.
#[cfg(feature = "redis")]
fn redis_url() -> Option<String> {
    std::env::var("TENANCY_TEST_REDIS_URL")
        .ok()
        .filter(|url| !url.is_empty())
}

/// The tenant-scoped stores this run can reach: the database and memory stores, and Redis when
/// `TENANCY_TEST_REDIS_URL` is set (CI sets it on every driver).
fn tenant_stores() -> Vec<&'static str> {
    #[allow(unused_mut)]
    let mut stores = vec!["tenant", "memory"];
    #[cfg(feature = "redis")]
    if redis_url().is_some() {
        stores.push("redis");
    }
    stores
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
    with_database(&url, &central("persists"), async {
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

/// A `get` its caller stops waiting for inside a tenant: the framework releases the lock in a
/// background task, without the package's scope. The store releases exactly that tenant's lock,
/// on every tenant-scoped store; another tenant's and central code's locks of the same name stay
/// held, and another tenant can't release it with its owner token.
#[laravel::test(app = locks_app)]
#[expect(clippy::too_many_lines, reason = "one walk-through per store")]
async fn a_cancelled_lock_get_frees_that_tenants_lock_on_every_store(app: Application) {
    let Some(url) = database_url("a_cancelled_lock_get_frees_that_tenants_lock_on_every_store")
    else {
        return;
    };
    with_database(&url, &central("locks"), async {
        app.command("migrate").await.assert_successful();
        let keys = ["c", "d"]
            .map(|t| process_key(&format!("dblock_{t}")))
            .to_vec();
        with_keys(&url, keys, |teams| async move {
            let (acme, globex) = (teams[0].0.clone(), teams[1].0.clone());
            // Every store is checked, then every failure reported.
            let mut failures = Vec::new();
            for name in tenant_stores() {
                let store = laravel::cache::store(name).unwrap();

                // globex and central code each hold a lock with the same name.
                let s = store.clone();
                let globex_owner = inside(&globex, async move {
                    let lock = s.lock("import", 30.seconds());
                    assert!(lock.acquire().await.unwrap());
                    lock.owner().to_owned()
                })
                .await;
                let central_lock = store.lock("import", 30.seconds());
                assert!(central_lock.acquire().await.unwrap(), "{name}");

                // acme's `get` is cancelled while its callback runs.
                let s = store.clone();
                let timed_out = inside(&acme, async move {
                    let lock = s.lock("import", 30.seconds());
                    tokio::time::timeout(
                        Duration::from_millis(300),
                        lock.get(|| async {
                            tokio::time::sleep(Duration::from_secs(10)).await;
                            Ok::<_, laravel::Error>(())
                        }),
                    )
                    .await
                    .is_err()
                })
                .await;
                assert!(timed_out, "{name}");

                // The background release frees acme's lock, well before its 30 seconds.
                let mut freed = false;
                for _ in 0..40 {
                    let s = store.clone();
                    if inside(&acme, async move {
                        s.lock("import", 30.seconds()).acquire().await.unwrap()
                    })
                    .await
                    {
                        freed = true;
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                if !freed {
                    failures.push(format!(
                        "{name}: acme's lock stayed held after a cancelled get"
                    ));
                }

                // Nothing else was released.
                let s = store.clone();
                let owner = globex_owner.clone();
                let globex_held = inside(&globex, async move {
                    s.restore_lock("import", &owner).is_owned().await.unwrap()
                })
                .await;
                if !globex_held {
                    failures.push(format!("{name}: globex's lock was released"));
                }
                if !central_lock.is_owned().await.unwrap() {
                    failures.push(format!("{name}: the central lock was released"));
                }

                // A lock acme takes can't be released from globex with acme's owner token;
                // released from a task with no scope, it frees acme's lock and no other.
                let s = store.clone();
                let acme_owner = inside(&acme, async move {
                    let lock = s.lock("export", 30.seconds());
                    assert!(lock.acquire().await.unwrap());
                    lock.owner().to_owned()
                })
                .await;
                let (s, owner) = (store.clone(), acme_owner.clone());
                let from_globex = inside(&globex, async move {
                    s.restore_lock("export", &owner).release().await.unwrap()
                })
                .await;
                if from_globex {
                    failures.push(format!("{name}: globex released acme's lock"));
                }
                let (s, owner) = (store.clone(), acme_owner.clone());
                let from_task = laravel::task::spawn(async move {
                    s.restore_lock("export", &owner).release().await.unwrap()
                })
                .await
                .unwrap();
                if !from_task {
                    failures.push(format!(
                        "{name}: a task without the scope couldn't release it"
                    ));
                }
                let s = store.clone();
                let acme_free = inside(&acme, async move {
                    s.lock("export", 30.seconds()).acquire().await.unwrap()
                })
                .await;
                if !acme_free {
                    failures.push(format!(
                        "{name}: acme's export lock was still held after that release"
                    ));
                }

                // Clean up, in each scope.
                for key in [&acme, &globex] {
                    let s = store.clone();
                    inside(key, async move {
                        for lock in ["import", "export"] {
                            s.lock(lock, 1.seconds()).force_release().await.unwrap();
                        }
                    })
                    .await;
                }
                central_lock.force_release().await.unwrap();
            }
            assert!(failures.is_empty(), "{failures:#?}");
        })
        .await;
    })
    .await;
}

/// Keys longer than the key columns hold are stored under a hash of the whole key, tenant's
/// segment included, as the framework's own store does since 0.7: two that share their first 255
/// characters stay two, and so do two tenants'. On every driver, for values and locks.
#[laravel::test(app = long_keys_app)]
async fn keys_longer_than_the_column_stay_apart(app: Application) {
    let Some(url) = database_url("keys_longer_than_the_column_stay_apart") else {
        return;
    };
    with_database(&url, &central("long"), async {
        app.command("migrate").await.assert_successful();
        let keys = vec![process_key("dblong_a"), process_key("dblong_b")];
        with_keys(&url, keys, |teams| async move {
            let store = laravel::cache::manager().default_store().unwrap();
            let long = |tail: &str| format!("{}{tail}", "k".repeat(300));
            let (one, two, upper) = (long("a"), long("b"), long("A"));
            for team in &teams {
                let (s, team) = (store.clone(), team.0.clone());
                let (one, two, upper) = (one.clone(), two.clone(), upper.clone());
                inside(&team.clone(), async move {
                    assert_eq!(s.get::<String>(&one).await.unwrap(), None);
                    s.put(&one, format!("one of {team}"), 1.minutes())
                        .await
                        .unwrap();
                    assert!(s.add(&two, 1_i64, 1.minutes()).await.unwrap());
                    assert!(!s.add(&two, 7_i64, 1.minutes()).await.unwrap());
                    assert_eq!(s.increment(&two, 1).await.unwrap(), Some(2));
                    // A hash tells cases apart, whatever the column's collation.
                    assert_eq!(s.get::<String>(&upper).await.unwrap(), None);
                    let lock = s.lock(&one, 1.minutes());
                    assert!(lock.acquire().await.unwrap());
                    assert!(!s.lock(&one, 1.minutes()).acquire().await.unwrap());
                    assert!(s.lock(&two, 1.minutes()).acquire().await.unwrap());
                    assert!(lock.release().await.unwrap());
                })
                .await;
            }
            assert_eq!(store.get::<String>(&one).await.unwrap(), None);
            for team in &teams {
                let (s, key, team) = (store.clone(), one.clone(), team.0.clone());
                inside(&team.clone(), async move {
                    let read = s.get::<String>(&key).await.unwrap();
                    assert_eq!(read, Some(format!("one of {team}")));
                    assert!(s.forget(&key).await.unwrap());
                    assert_eq!(s.get::<String>(&key).await.unwrap(), None);
                    // A key that fits is stored as it is.
                    s.put(&"k".repeat(200), "v", 1.minutes()).await.unwrap();
                })
                .await;
            }
            let stored: Vec<String> = laravel::db::connection(CENTRAL)
                .unwrap()
                .table("cache")
                .pluck("key")
                .await
                .unwrap();
            let hashed = stored.iter().filter(|key| key.starts_with("sha256:"));
            assert_eq!(hashed.count(), 2, "{stored:?}");
            assert_eq!(stored.len(), 4, "{stored:?}");
            store.flush().await.unwrap();
        })
        .await;
    })
    .await;
}

/// On MySQL, keys compare by the `cache` table's collation, as the framework's own store's do:
/// keys that differ only in case or accents are one key within a tenant (never
/// across tenants). The cache page documents it; this pins it.
#[laravel::test(app = collation_app)]
async fn mysql_keys_compare_by_the_tables_collation(app: Application) {
    if driver() != TestDriver::MySql {
        return;
    }
    let Some(url) = database_url("mysql_keys_compare_by_the_tables_collation") else {
        return;
    };
    with_database(&url, &central("collation"), async {
        app.command("migrate").await.assert_successful();
        let keys = vec![process_key("dbcoll")];
        with_keys(&url, keys, |teams| async move {
            let acme = teams[0].0.clone();
            for name in ["tenant", "framework"] {
                let s = laravel::cache::store(name).unwrap();
                let read = inside(&acme, async move {
                    s.put("Café", "v", 1.minutes()).await.unwrap();
                    s.get::<String>("cafe").await.unwrap()
                })
                .await;
                assert_eq!(read.as_deref(), Some("v"), "{name}");
            }
            laravel::cache::store("tenant")
                .unwrap()
                .flush()
                .await
                .unwrap();
        })
        .await;
    })
    .await;
}

/// A `tenancy-database` store refuses a tenant's connection or the tenant template.
#[laravel::test(app = app)]
async fn the_database_store_refuses_a_tenant_connection(_app: Application) {
    for name in ["on_tenant", "on_template"] {
        let error = match laravel::cache::store(name) {
            Err(error) => error.to_string(),
            Ok(store) => match store.get::<String>("k").await {
                Err(error) => format!("{error:#}"),
                Ok(value) => panic!("{name} read {value:?}"),
            },
        };
        assert!(
            error.contains("must be a central connection"),
            "{name}: {error}"
        );
    }
}
