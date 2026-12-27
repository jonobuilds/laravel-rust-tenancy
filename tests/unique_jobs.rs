//! Unique jobs (`#[job(unique)]`, `#[job(unique_for = ..)]`, Laravel Rust 0.4) with a tenant
//! cache store as the default, dispatched inside a tenant scope.
//!
//! The framework takes the job's lock (`laravel:unique:…`) through the default store when the
//! job is dispatched, inside the tenant's scope, so in the tenant's segment. The worker releases
//! it after the job finishes or fails for good, outside every job middleware, so outside the
//! tenant's scope. The worker is another process: these tests run it in a second application on
//! the same central database (and Redis), so nothing the dispatching process remembers in memory
//! helps it.
//!
//! On the `tenancy-database` store, on the driver `TENANCY_TEST_DRIVER` selects; skips without
//! `TENANCY_TEST_DATABASE_URL`, except on SQLite. The Redis tests run on `tenancy-redis` when
//! `TENANCY_TEST_REDIS_URL` is set too.

// Tests stay async so `#[laravel::test]` runs them inside the application's context. Their
// futures hold the framework's query futures, which are large; boxing them would only add noise.
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

#[path = "support/lossy_proxy.rs"]
mod lossy_proxy;
mod support;

use std::sync::Mutex;

use laravel::Application;
use laravel::config::cache::StoreConfig;
use laravel::queue::job;
use laravel::testing::MakesConsoleRequests as _;
use laravel_rust_tenancy::cache::{DATABASE_DRIVER, DatabaseStoreSettings};
use laravel_rust_tenancy::jobs::{JobTenant, TenantAware};
use laravel_rust_tenancy::resolvers::{FindWith, find_with};
use laravel_rust_tenancy::{TenantKey, tenancy};
use lossy_proxy::{Lose, LossyProxy};
use support::{
    CENTRAL, PREFIX, Team, database_builder_on, database_url, process_key, url_or_unreachable,
    with_database, with_database_name, with_keys,
};

laravel::db::migrations!(fn cache_tables = "tests/support/cache_migrations");

mod queue_tables {
    laravel::queue::tables!();
}

type Finder = FindWith<Team, fn(TenantKey) -> std::future::Ready<laravel::Result<Option<Team>>>>;

fn teams() -> Finder {
    fn find(key: TenantKey) -> std::future::Ready<laravel::Result<Option<Team>>> {
        std::future::ready(Ok(Some(Team(key.into()))))
    }
    find_with(find as fn(_) -> _)
}

/// What each job run recorded: `{tenant}:{label}`. Tests use their own tenant keys, so they
/// read only their own entries.
static RAN: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn ran_for(tenant: &str) -> Vec<String> {
    let prefix = format!("{tenant}:");
    RAN.lock()
        .unwrap()
        .iter()
        .filter(|entry| entry.starts_with(&prefix))
        .cloned()
        .collect()
}

async fn record(label: String) -> laravel::Result<()> {
    let tenant = tenancy::require_key()?;
    RAN.lock().unwrap().push(format!("{tenant}:{label}"));
    Ok(())
}

/// `unique`: the lock lasts until the job finishes or fails for good, however long that is.
#[derive(laravel::queue::Queueable)]
struct Reindex {
    tenant: JobTenant,
    id: i64,
    label: String,
}

#[job(name = "unique_tests.reindex", unique)]
impl Reindex {
    fn unique_id(&self) -> i64 {
        self.id
    }

    fn middleware(&self) -> TenantAware<Finder> {
        TenantAware::new(&self.tenant, teams())
    }

    async fn handle(self) -> laravel::Result<()> {
        record(self.label).await
    }
}

/// `unique_for`: the same, for at most an hour.
#[derive(laravel::queue::Queueable)]
struct ReindexFor {
    tenant: JobTenant,
    id: i64,
    label: String,
}

#[job(name = "unique_tests.reindex_for", unique_for = 1.hours())]
impl ReindexFor {
    fn unique_id(&self) -> i64 {
        self.id
    }

    fn middleware(&self) -> TenantAware<Finder> {
        TenantAware::new(&self.tenant, teams())
    }

    async fn handle(self) -> laravel::Result<()> {
        record(self.label).await
    }
}

/// Fails on its only try, so it fails for good.
#[derive(laravel::queue::Queueable)]
struct ReindexFails {
    tenant: JobTenant,
    id: i64,
    label: String,
}

#[job(name = "unique_tests.reindex_fails", unique, tries = 1)]
impl ReindexFails {
    fn unique_id(&self) -> i64 {
        self.id
    }

    fn middleware(&self) -> TenantAware<Finder> {
        TenantAware::new(&self.tenant, teams())
    }

    async fn handle(self) -> laravel::Result<()> {
        record(self.label).await?;
        Err(laravel::Error::msg("the index is unavailable"))
    }
}

/// The default store the apps use.
#[derive(Clone, Copy, PartialEq)]
enum Store {
    Database,
    #[cfg(feature = "redis")]
    Redis,
}

/// Each test's central database, so the tests run in parallel.
fn central(test: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("uq_{test}")))
}

/// An application on `test`'s central database, with the queue there too and `store` as the
/// default cache store. The test's dispatching application, and with a second call its worker.
fn build(test: &'static str, store: Store) -> Application {
    build_on(&url_or_unreachable(), test, store)
}

fn build_on(url: &str, test: &'static str, store: Store) -> Application {
    database_builder_on(url, &with_database_name(url, &central(test)), |_| {})
        .with_migrations(cache_tables())
        .with_config(move |config, _env| {
            config.queue.default = "database".into();
            match store {
                Store::Database => {
                    config.cache.add_store(
                        "tenant",
                        StoreConfig::custom(DATABASE_DRIVER)
                            .settings(DatabaseStoreSettings::default()),
                    );
                }
                #[cfg(feature = "redis")]
                Store::Redis => {
                    let redis = redis_url().unwrap_or_else(|| "redis://127.0.0.1:1".into());
                    config.redis.add_connection(
                        "cache",
                        laravel::config::redis::ConnectionConfig::new(redis),
                    );
                    config.cache.add_store(
                        "tenant",
                        StoreConfig::custom(laravel_rust_tenancy::cache::REDIS_DRIVER).settings(
                            laravel_rust_tenancy::cache::RedisStoreSettings {
                                prefix: format!("{PREFIX}{}:", process_key(&format!("uq_{test}"))),
                                ..Default::default()
                            },
                        ),
                    );
                }
            }
            config.cache.default = "tenant".into();
        })
        .create()
}

#[cfg(feature = "redis")]
fn redis_url() -> Option<String> {
    std::env::var("TENANCY_TEST_REDIS_URL")
        .ok()
        .filter(|url| !url.is_empty())
}

async fn prepare(app: &Application) {
    app.command("migrate").await.assert_successful();
    laravel::db::connection(CENTRAL)
        .unwrap()
        .transaction(async |tx| queue_tables::migrate(tx).await)
        .await
        .unwrap();
}

/// The jobs waiting on the queue.
async fn queued() -> usize {
    laravel::db::connection(CENTRAL)
        .unwrap()
        .table("jobs")
        .pluck::<i64>("id")
        .await
        .unwrap()
        .len()
}

/// Run every queued job in the worker application, as `queue:work` in another process would.
async fn work(worker: &Application) {
    worker
        .command("queue:work database --stop-when-empty --sleep=0")
        .await
        .assert_successful();
}

/// The unique locks left in the database store's `cache_locks` table.
async fn unique_locks() -> Vec<String> {
    let keys: Vec<String> = laravel::db::connection(CENTRAL)
        .unwrap()
        .table("cache_locks")
        .pluck("key")
        .await
        .unwrap();
    keys.into_iter()
        .filter(|key| key.contains("laravel:unique:"))
        .collect()
}

/// The records of which tenant took each lock (`lock-owner:…`), left in `cache_locks`.
async fn lock_records() -> Vec<String> {
    let keys: Vec<String> = laravel::db::connection(CENTRAL)
        .unwrap()
        .table("cache_locks")
        .pluck("key")
        .await
        .unwrap();
    keys.into_iter()
        .filter(|key| key.starts_with("lock-owner:"))
        .collect()
}

async fn as_tenant<F: Future>(key: &str, work: F) -> F::Output {
    Box::pin(tenancy::run(&Team(key.into()), work))
        .await
        .unwrap()
}

fn tenant_job() -> JobTenant {
    JobTenant::require().unwrap()
}

/// Dispatch, work, dispatch again, for one tenant: the second dispatch must be queued.
async fn redispatch_after_worker<J, F>(
    app: &Application,
    url: &str,
    test: &'static str,
    store: Store,
    job: F,
) where
    J: laravel::queue::Job + Send + 'static,
    F: Fn(&str) -> J,
{
    prepare(app).await;
    let worker = build(test, store);
    let key = process_key(&format!("uq_{test}_tenant"));
    with_keys(url, vec![key.clone()], |_| async {
        // Taken inside the tenant: a duplicate waiting dispatch is ignored.
        as_tenant(&key, async {
            laravel::queue::dispatch(job("first")).await.unwrap();
            laravel::queue::dispatch(job("duplicate")).await.unwrap();
        })
        .await;
        assert_eq!(queued().await, 1, "the duplicate dispatch was queued");

        work(&worker).await;
        assert_eq!(ran_for(&key), [format!("{key}:first")]);
        assert_eq!(queued().await, 0);

        // The job finished, so its lock is free and the next dispatch is queued.
        as_tenant(&key, async { laravel::queue::dispatch(job("second")).await.unwrap() }).await;
        assert_eq!(
            queued().await,
            1,
            "the dispatch after the worker finished the job was skipped: its unique lock is still held"
        );
        work(&worker).await;
        assert_eq!(
            ran_for(&key),
            [format!("{key}:first"), format!("{key}:second")]
        );
        if store == Store::Database {
            assert_eq!(unique_locks().await, Vec::<String>::new());
            assert_eq!(lock_records().await, Vec::<String>::new());
        }
    })
    .await;
}

fn unique_app() -> Application {
    build("unique", Store::Database)
}

/// `#[job(unique)]`: a tenant's job, finished by a worker in another process, can be
/// dispatched again.
#[laravel::test(app = unique_app)]
async fn a_finished_unique_job_can_be_dispatched_again_inside_a_tenant(app: Application) {
    let Some(url) = database_url("a_finished_unique_job_can_be_dispatched_again_inside_a_tenant")
    else {
        return;
    };
    with_database(&url, &central("unique"), async {
        redispatch_after_worker(&app, &url, "unique", Store::Database, |label| Reindex {
            tenant: tenant_job(),
            id: 7,
            label: label.into(),
        })
        .await;
    })
    .await;
}

fn unique_for_app() -> Application {
    build("unique_for", Store::Database)
}

/// `#[job(unique_for = 1.hours())]`: the same, well within the hour.
#[laravel::test(app = unique_for_app)]
async fn a_finished_unique_for_job_can_be_dispatched_again_inside_a_tenant(app: Application) {
    let Some(url) =
        database_url("a_finished_unique_for_job_can_be_dispatched_again_inside_a_tenant")
    else {
        return;
    };
    with_database(&url, &central("unique_for"), async {
        redispatch_after_worker(&app, &url, "unique_for", Store::Database, |label| {
            ReindexFor {
                tenant: tenant_job(),
                id: 7,
                label: label.into(),
            }
        })
        .await;
    })
    .await;
}

fn failed_app() -> Application {
    build("failed", Store::Database)
}

/// A unique job that fails for good releases its lock too: the next dispatch is queued.
#[laravel::test(app = failed_app)]
async fn a_permanently_failed_unique_job_can_be_dispatched_again_inside_a_tenant(app: Application) {
    let Some(url) =
        database_url("a_permanently_failed_unique_job_can_be_dispatched_again_inside_a_tenant")
    else {
        return;
    };
    with_database(&url, &central("failed"), async {
        prepare(&app).await;
        let worker = build("failed", Store::Database);
        let key = process_key("uq_failed_tenant");
        with_keys(&url, vec![key.clone()], |_| async {
            let job = |label: &str| ReindexFails {
                tenant: tenant_job(),
                id: 7,
                label: label.into(),
            };
            as_tenant(&key, async { laravel::queue::dispatch(job("first")).await.unwrap() }).await;
            work(&worker).await;
            assert_eq!(ran_for(&key), [format!("{key}:first")]);
            let failed: Vec<i64> = laravel::db::connection(CENTRAL)
                .unwrap()
                .table("failed_jobs")
                .pluck("id")
                .await
                .unwrap();
            assert_eq!(failed.len(), 1, "the job didn't fail for good");

            as_tenant(&key, async { job("second").dispatch().await.unwrap() }).await;
            assert_eq!(
                queued().await,
                1,
                "the dispatch after the job failed for good was skipped: its unique lock is still held"
            );
            assert_eq!(unique_locks().await.len(), 1);
        })
        .await;
    })
    .await;
}

fn two_tenants_app() -> Application {
    build("two_tenants", Store::Database)
}

/// Two tenants dispatch the same job with the same unique ID: each holds its own lock, so both
/// are queued, and each one's lock is freed when its job finishes, never the other's.
#[laravel::test(app = two_tenants_app)]
async fn two_tenants_hold_the_same_unique_job_apart(app: Application) {
    let Some(url) = database_url("two_tenants_hold_the_same_unique_job_apart") else {
        return;
    };
    with_database(&url, &central("two_tenants"), async {
        prepare(&app).await;
        let worker = build("two_tenants", Store::Database);
        let keys = vec![process_key("uq_two_a"), process_key("uq_two_b")];
        with_keys(&url, keys.clone(), |_| async {
            let (a, b) = (&keys[0], &keys[1]);
            let job = |label: &str| Reindex {
                tenant: tenant_job(),
                id: 7,
                label: label.into(),
            };
            as_tenant(a, async { job("a1").dispatch().await.unwrap() }).await;
            as_tenant(b, async { job("b1").dispatch().await.unwrap() }).await;
            assert_eq!(
                queued().await,
                2,
                "one tenant's lock blocked the other's dispatch"
            );
            // Central code doesn't share them either.
            Reindex {
                tenant: JobTenant::central(),
                id: 7,
                label: "central".into(),
            }
            .dispatch()
            .await
            .unwrap();
            assert_eq!(queued().await, 3);

            // While a's job waits, a's duplicate is ignored and b's isn't affected.
            as_tenant(a, async { job("a duplicate").dispatch().await.unwrap() }).await;
            assert_eq!(queued().await, 3);

            work(&worker).await;
            assert_eq!(ran_for(a), [format!("{a}:a1")]);
            assert_eq!(ran_for(b), [format!("{b}:b1")]);
            assert_eq!(unique_locks().await, Vec::<String>::new());

            // Both are free again, each in its own tenant.
            as_tenant(a, async { job("a2").dispatch().await.unwrap() }).await;
            as_tenant(b, async { job("b2").dispatch().await.unwrap() }).await;
            assert_eq!(queued().await, 2);

            work(&worker).await;
            assert_eq!(ran_for(a), [format!("{a}:a1"), format!("{a}:a2")]);
            assert_eq!(ran_for(b), [format!("{b}:b1"), format!("{b}:b2")]);
            assert_eq!(unique_locks().await, Vec::<String>::new());
            assert_eq!(lock_records().await, Vec::<String>::new());
        })
        .await;
    })
    .await;
}

#[cfg(feature = "redis")]
fn redis_app() -> Application {
    build("redis", Store::Redis)
}

/// `tenancy-redis`: the same as the database store.
#[cfg(feature = "redis")]
#[laravel::test(app = redis_app)]
async fn a_finished_unique_job_can_be_dispatched_again_on_redis(app: Application) {
    let Some(url) = database_url("a_finished_unique_job_can_be_dispatched_again_on_redis") else {
        return;
    };
    if redis_url().is_none() {
        eprintln!("skipping: TENANCY_TEST_REDIS_URL isn't set");
        return;
    }
    with_database(&url, &central("redis"), async {
        redispatch_after_worker(&app, &url, "redis", Store::Redis, |label| Reindex {
            tenant: tenant_job(),
            id: 7,
            label: label.into(),
        })
        .await;
    })
    .await;
}

fn retry_app() -> Application {
    build("retry", Store::Database)
}

fn again_app() -> Application {
    build("again", Store::Database)
}

/// Known limit: `queue:retry` pushes a failed job's payload again from a console command, with
/// no tenant scope, so the store takes the job's unique lock in the central segment. While the
/// retried job waits, a dispatch inside its tenant isn't held back by it, and a second tenant's
/// retry of the same job and unique ID is refused until the first one finishes. The store can't
/// tell the tenant there: it travels in the job's data, which the store never sees.
#[laravel::test(app = retry_app)]
async fn known_limit_queue_retry_takes_a_tenants_unique_lock_centrally(app: Application) {
    let Some(url) = database_url("known_limit_queue_retry_takes_a_tenants_unique_lock_centrally")
    else {
        return;
    };
    with_database(&url, &central("retry"), async {
        prepare(&app).await;
        let worker = build("retry", Store::Database);
        let keys = vec![process_key("uq_retry_a"), process_key("uq_retry_b")];
        with_keys(&url, keys.clone(), |_| async {
            let (a, b) = (&keys[0], &keys[1]);
            let job = |label: &str| ReindexFails {
                tenant: tenant_job(),
                id: 7,
                label: label.into(),
            };
            let a_id = as_tenant(a, async {
                laravel::queue::dispatch(job("a1"))
                    .await
                    .unwrap()
                    .expect("queued")
            })
            .await;
            let b_id = as_tenant(b, async {
                laravel::queue::dispatch(job("b1"))
                    .await
                    .unwrap()
                    .expect("queued")
            })
            .await;
            work(&worker).await;
            assert_eq!(unique_locks().await, Vec::<String>::new());

            // a's retry takes the lock centrally, not in a's segment.
            worker
                .command(&format!("queue:retry {a_id}"))
                .await
                .assert_successful();
            let locks = unique_locks().await;
            assert_eq!(locks.len(), 1, "{locks:?}");
            assert!(locks[0].starts_with("central:"), "{locks:?}");

            // b's retry of the same job and unique ID is refused while a's waits: it stays failed.
            worker
                .command(&format!("queue:retry {b_id}"))
                .await
                .assert_failed();

            // A dispatch inside a isn't held back by a's retried job.
            as_tenant(a, async {
                laravel::queue::dispatch(job("a2")).await.unwrap()
            })
            .await;
            assert_eq!(queued().await, 2);

            // Once a's retried job finishes (it fails again), the central lock is freed and b's
            // retry goes through.
            work(&worker).await;
            worker
                .command(&format!("queue:retry {b_id}"))
                .await
                .assert_successful();
            assert_eq!(queued().await, 1);
        })
        .await;
    })
    .await;
}

/// `queue::retry` from application code runs in a scope, so unlike `queue:retry` it takes the
/// lock of the tenant in scope, and the worker frees it there. It finds a failed job by its ID
/// alone, whoever's it is, so called for another tenant's job it takes the caller's lock.
#[laravel::test(app = again_app)]
async fn queue_retry_in_a_scope_takes_that_tenants_unique_lock(app: Application) {
    let Some(url) = database_url("queue_retry_in_a_scope_takes_that_tenants_unique_lock") else {
        return;
    };
    with_database(&url, &central("again"), async {
        prepare(&app).await;
        let worker = build("again", Store::Database);
        let keys = vec![process_key("uq_again_a"), process_key("uq_again_b")];
        with_keys(&url, keys.clone(), |_| async {
            let (a, b) = (&keys[0], &keys[1]);
            let dispatch = async |key: &str, label: &str| {
                as_tenant(key, async {
                    laravel::queue::dispatch(ReindexFails {
                        tenant: tenant_job(),
                        id: 7,
                        label: label.into(),
                    })
                    .await
                    .unwrap()
                })
                .await
            };
            let retry = async |key: &str, id| {
                as_tenant(key, async { laravel::queue::retry(id).await }).await
            };
            let a_id = dispatch(a, "a1").await.expect("queued");
            let b_id = dispatch(b, "b1").await.expect("queued");
            work(&worker).await;
            assert_eq!(unique_locks().await, Vec::<String>::new());

            // Both tenants' retries go through, each with its own lock, and each holds back only
            // its own tenant's dispatches.
            assert!(retry(a, a_id).await.unwrap());
            let locks = unique_locks().await;
            assert!(
                locks.len() == 1 && locks[0].starts_with(&format!("tenant:{a}:")),
                "{locks:?}"
            );
            assert!(dispatch(a, "a2").await.is_none());
            assert!(retry(b, b_id).await.unwrap());
            assert_eq!(unique_locks().await.len(), 2);
            assert_eq!(queued().await, 2);

            // The worker frees both.
            work(&worker).await;
            assert_eq!(unique_locks().await, Vec::<String>::new());

            // While a tenant's own dispatch waits, its retry is refused, and the job stays failed.
            assert!(dispatch(a, "a3").await.is_some());
            let error = retry(a, a_id).await.unwrap_err();
            assert!(
                error.to_string().contains("holds its unique lock"),
                "{error}"
            );
            work(&worker).await;

            // b, given a's job ID, retries a's job, with b's lock: b's next dispatch is held back.
            assert!(retry(b, a_id).await.unwrap());
            let locks = unique_locks().await;
            assert!(
                locks.len() == 1 && locks[0].starts_with(&format!("tenant:{b}:")),
                "{locks:?}"
            );
            assert!(dispatch(b, "b2").await.is_none());
            // It runs as a's, and the lock is freed.
            work(&worker).await;
            assert_eq!(unique_locks().await, Vec::<String>::new());

            // Outside a scope the lock is central, as `queue:retry`'s is.
            assert!(laravel::queue::retry(a_id).await.unwrap());
            let locks = unique_locks().await;
            assert!(
                locks.len() == 1 && locks[0].starts_with("central:"),
                "{locks:?}"
            );
            work(&worker).await;
        })
        .await;
    })
    .await;
}

/// Fails on its first try for each tenant and label, then succeeds: the worker retries it.
#[derive(laravel::queue::Queueable)]
struct ReindexFlaky {
    tenant: JobTenant,
    id: i64,
    label: String,
}

/// The `{tenant}:{label}` runs of [`ReindexFlaky`] that have failed once.
static FAILED_ONCE: Mutex<Vec<String>> = Mutex::new(Vec::new());

#[job(name = "unique_tests.reindex_flaky", unique, tries = 2)]
impl ReindexFlaky {
    fn unique_id(&self) -> i64 {
        self.id
    }

    fn middleware(&self) -> TenantAware<Finder> {
        TenantAware::new(&self.tenant, teams())
    }

    async fn handle(self) -> laravel::Result<()> {
        let run = format!("{}:{}", tenancy::require_key()?, self.label);
        {
            let mut failed = FAILED_ONCE.lock().unwrap();
            if !failed.contains(&run) {
                failed.push(run);
                return Err(laravel::Error::msg("the index is busy"));
            }
        }
        record(self.label).await
    }
}

/// Not unique: a chain's tail in the concurrent test.
#[derive(laravel::queue::Queueable)]
struct Publish {
    tenant: JobTenant,
    label: String,
}

#[job(name = "unique_tests.publish")]
impl Publish {
    fn middleware(&self) -> TenantAware<Finder> {
        TenantAware::new(&self.tenant, teams())
    }

    async fn handle(self) -> laravel::Result<()> {
        record(self.label).await
    }
}

/// `unique`, with the tenant's key in the unique ID: the workaround for a unique job after the
/// first link of a chain.
#[derive(laravel::queue::Queueable)]
struct ReindexPerTenant {
    tenant: JobTenant,
    tenant_key: String,
    id: i64,
    label: String,
}

#[job(name = "unique_tests.reindex_per_tenant", unique)]
impl ReindexPerTenant {
    fn unique_id(&self) -> String {
        format!("{}:{}", self.tenant_key, self.id)
    }

    fn middleware(&self) -> TenantAware<Finder> {
        TenantAware::new(&self.tenant, teams())
    }

    async fn handle(self) -> laravel::Result<()> {
        record(self.label).await
    }
}

fn concurrent_app() -> Application {
    build("concurrent", Store::Database)
}

/// `LockOwnerInAnotherTenant` comes only from one `Lock` (or one owner token) taken in two
/// tenants. Ordinary dispatches never do that: each push of a unique job, including each link
/// of a chain, takes a new lock with a new random owner, and the worker only releases. Two
/// tenants dispatching the same jobs with the same unique IDs at the same moment, over several
/// rounds, with `unique`, `unique_for`, a chain whose first job is unique and a job the worker
/// retries, never see it, and each tenant gets exactly one of each job queued. (A unique job
/// later in a chain is a known limit: see the next test.)
#[laravel::test(app = concurrent_app)]
async fn concurrent_dispatches_from_two_tenants_never_meet_another_tenants_lock_owner(
    app: Application,
) {
    let Some(url) = database_url(
        "concurrent_dispatches_from_two_tenants_never_meet_another_tenants_lock_owner",
    ) else {
        return;
    };
    with_database(&url, &central("concurrent"), async {
        prepare(&app).await;
        let worker = build("concurrent", Store::Database);
        let keys = vec![process_key("uq_conc_a"), process_key("uq_conc_b")];
        with_keys(&url, keys.clone(), |_| async {
            for round in 0..3 {
                // Four dispatches of each job per tenant, all in flight at once, interleaved.
                let teams: Vec<Team> = keys.iter().map(|key| Team(key.clone())).collect();
                let mut dispatches = Vec::new();
                for copy in 0..4 {
                    for team in &teams {
                        let label = format!("r{round}c{copy}");
                        dispatches.push(Box::pin(tenancy::run(team, async move {
                            Reindex {
                                tenant: tenant_job(),
                                id: 7,
                                label: format!("{label} unique"),
                            }
                            .dispatch()
                            .await?;
                            ReindexFor {
                                tenant: tenant_job(),
                                id: 7,
                                label: format!("{label} unique_for"),
                            }
                            .dispatch()
                            .await?;
                            ReindexFlaky {
                                tenant: tenant_job(),
                                id: 7,
                                label: format!("{label} retried"),
                            }
                            .dispatch()
                            .await?;
                            if copy == 0 {
                                laravel::queue::chain((
                                    ReindexFor {
                                        tenant: tenant_job(),
                                        id: 8,
                                        label: format!("{label} chain head"),
                                    },
                                    Publish {
                                        tenant: tenant_job(),
                                        label: format!("{label} chain tail"),
                                    },
                                ))
                                .await?;
                            }
                            Ok::<_, laravel::Error>(())
                        })));
                    }
                }
                for result in futures_util::future::join_all(dispatches).await {
                    // `tenancy::run`'s error, then the dispatch's: neither may be
                    // `LockOwnerInAnotherTenant`.
                    result
                        .and_then(|dispatched| dispatched)
                        .unwrap_or_else(|error| panic!("round {round}: {error}"));
                }
                assert_eq!(
                    queued().await,
                    8,
                    "round {round}: each tenant should have one of each job queued"
                );

                work(&worker).await;
                for key in &keys {
                    let mut ran: Vec<String> = ran_for(key)
                        .into_iter()
                        .filter(|run| run.contains(&format!(":r{round}c")))
                        .map(|run| {
                            run.split_once(' ')
                                .map(|(_, kind)| kind.to_owned())
                                .unwrap()
                        })
                        .collect();
                    ran.sort();
                    assert_eq!(
                        ran,
                        [
                            "chain head",
                            "chain tail",
                            "retried",
                            "unique",
                            "unique_for"
                        ],
                        "round {round}, tenant {key}"
                    );
                }
                assert_eq!(queued().await, 0);
                assert_eq!(unique_locks().await, Vec::<String>::new(), "round {round}");
                assert_eq!(lock_records().await, Vec::<String>::new(), "round {round}");
            }
        })
        .await;
    })
    .await;
}

fn chain_tail_app() -> Application {
    build("chain_tail", Store::Database)
}

/// Known limit: the worker pushes a chain's next job after the job before it finished, outside
/// `TenantAware`, so a unique job after a chain's first link takes its lock in the central
/// segment. Two tenants' chains that reach the same unique job with the same unique ID while the
/// other's waits share that one lock, and the second tenant's job, with the rest of its chain,
/// is dropped without an error, as the framework drops any duplicate unique dispatch. Putting the
/// tenant's key in the unique ID keeps them apart.
#[laravel::test(app = chain_tail_app)]
async fn known_limit_a_unique_job_later_in_a_chain_takes_its_lock_centrally(app: Application) {
    let Some(url) =
        database_url("known_limit_a_unique_job_later_in_a_chain_takes_its_lock_centrally")
    else {
        return;
    };
    with_database(&url, &central("chain_tail"), async {
        prepare(&app).await;
        let worker = build("chain_tail", Store::Database);
        let keys = vec![process_key("uq_chain_a"), process_key("uq_chain_b")];
        with_keys(&url, keys.clone(), |_| async {
            let (a, b) = (&keys[0], &keys[1]);
            let chain = |label: &'static str| async move {
                laravel::queue::chain((
                    Publish {
                        tenant: tenant_job(),
                        label: format!("{label} head"),
                    },
                    Reindex {
                        tenant: tenant_job(),
                        id: 9,
                        label: format!("{label} tail"),
                    },
                ))
                .await
                .unwrap();
            };
            as_tenant(a, chain("a")).await;
            as_tenant(b, chain("b")).await;

            // One `queue:work` runs both heads, then pushes both tails: a's tail takes the
            // central lock, and b's is refused by it.
            work(&worker).await;
            assert_eq!(ran_for(a), [format!("{a}:a head"), format!("{a}:a tail")]);
            assert_eq!(
                ran_for(b),
                [format!("{b}:b head")],
                "b's unique chain tail ran: the known limit is gone, so update the docs"
            );
            assert_eq!(unique_locks().await, Vec::<String>::new());

            // With the tenant's key in the unique ID, both tails run.
            let chain = |label: &'static str| async move {
                let key = tenancy::require_key().unwrap().clone();
                laravel::queue::chain((
                    Publish {
                        tenant: tenant_job(),
                        label: format!("{label} head 2"),
                    },
                    ReindexPerTenant {
                        tenant: tenant_job(),
                        tenant_key: key,
                        id: 9,
                        label: format!("{label} tail 2"),
                    },
                ))
                .await
                .unwrap();
            };
            as_tenant(a, chain("a")).await;
            as_tenant(b, chain("b")).await;
            work(&worker).await;
            assert!(
                ran_for(a).contains(&format!("{a}:a tail 2")),
                "{:?}",
                ran_for(a)
            );
            assert!(
                ran_for(b).contains(&format!("{b}:b tail 2")),
                "{:?}",
                ran_for(b)
            );
            assert_eq!(unique_locks().await, Vec::<String>::new());
            assert_eq!(lock_records().await, Vec::<String>::new());
        })
        .await;
    })
    .await;
}

/// The write that takes the job's lock commits, but its reply is lost and the framework sends it
/// again. The lock is our own, so the job is queued; were it taken for someone else's, nothing
/// would ever release it, and the tenant's job would be skipped from then on.
#[tokio::test]
async fn a_unique_job_whose_lock_reply_was_lost_is_queued() {
    let Some(url) = database_url("a_unique_job_whose_lock_reply_was_lost_is_queued") else {
        return;
    };
    let proxy = LossyProxy::start(&url);
    let app = build_on(&proxy.url(&url), "lost", Store::Database);
    let running = app.clone();
    app.scope(async move || {
        with_database(&url, &central("lost"), async {
            prepare(&running).await;
            let worker = build("lost", Store::Database);
            let key = process_key("uq_lost_tenant");
            with_keys(&url, vec![key.clone()], |_| async {
                let job = |label: &str| Reindex {
                    tenant: tenant_job(),
                    id: 7,
                    label: label.into(),
                };
                for (n, lose) in [Lose::Reply, Lose::CommitReply, Lose::Request]
                    .into_iter()
                    .enumerate()
                {
                    // Two locks per job: the record of whose it is, then the lock itself.
                    for (m, needle) in ["into cache_locks", "into cache_locks"].iter().enumerate() {
                        if m == 1 {
                            proxy.lose_after(lose, needle, 1);
                        } else {
                            proxy.lose(lose, needle);
                        }
                        let id = as_tenant(&key, async {
                            let id = laravel::queue::dispatch(job(&format!("{n}{m}"))).await;
                            let duplicate = laravel::queue::dispatch(job("duplicate")).await;
                            assert_eq!(duplicate.unwrap(), None, "{lose:?}: two in the queue");
                            id
                        })
                        .await
                        .unwrap();
                        proxy.assert_lost(n * 2 + m + 1);
                        assert!(id.is_some(), "{lose:?}: the job was skipped");
                        work(&worker).await;
                        assert_eq!(unique_locks().await, Vec::<String>::new());
                        assert_eq!(lock_records().await, Vec::<String>::new());
                    }
                }
                assert_eq!(ran_for(&key).len(), 6);
            })
            .await;
        })
        .await;
    })
    .await;
}
