//! Milestone 4: queued jobs run as the tenant they were dispatched for, with the `database` queue
//! driver against a real PostgreSQL server named by `TENANCY_TEST_DATABASE_URL`.
//!
//! Each test has its own queue database, `tenancy_test_q_<test>_<pid>`, holding the jobs tables
//! and a `seen` table where jobs record how they ran. Each test also uses its own queue name, so
//! parallel tests never work each other's jobs.

// Tests stay async so `#[laravel::test]` runs them inside the application's context. Their
// futures hold the framework's query futures, which are large; boxing them would only add noise.
#![allow(clippy::unused_async, clippy::large_futures)]

mod support;

use laravel::Application;
use laravel::config::database::ConnectionConfig;
use laravel::config::queue;
use laravel::queue::{Attempt, job};
use laravel::routing::Router;
use laravel::testing::{MakesConsoleRequests, MakesHttpRequests};
use laravel::time::ToSpan as _;
use laravel_rust_tenancy::jobs::{JobTenant, TenantAware};
use laravel_rust_tenancy::resolvers::{FindWith, find_with};
use laravel_rust_tenancy::{TenantKey, tenancy};
use support::{
    PREFIX, Team, database_builder, database_url, process_key, url_or_unreachable, with_keys,
};

/// The connection that holds the queue tables and the `seen` table.
const QUEUE_DB: &str = "queue_db";

mod queue_tables {
    laravel::queue::tables!();
}

type Finder = FindWith<Team, fn(TenantKey) -> std::future::Ready<laravel::Result<Option<Team>>>>;

/// Knows every tenant except keys starting with `ghost`.
fn teams() -> Finder {
    fn find(key: TenantKey) -> std::future::Ready<laravel::Result<Option<Team>>> {
        let known = !key.as_str().starts_with("ghost");
        std::future::ready(Ok(known.then(|| Team(key.into()))))
    }
    find_with(find as fn(_) -> _)
}

/// Records how it ran in the `seen` table, and fails its first attempt when asked to.
#[derive(laravel::queue::Queueable)]
struct Record {
    tenant: JobTenant,
    label: String,
    fail_first: bool,
}

#[job(name = "tenancy_tests.record", tries = 2, backoff = 0.seconds())]
impl Record {
    fn middleware(&self) -> TenantAware<Finder> {
        TenantAware::new(&self.tenant, teams())
    }

    async fn handle(self, attempt: &Attempt) -> laravel::Result<()> {
        let database: String = laravel::db::default_connection()?
            .query("SELECT current_database()::text")
            .scalar()
            .await?
            .unwrap_or_default();
        laravel::db::connection(QUEUE_DB)?
            .query("INSERT INTO seen (label, attempt, tenant, database) VALUES ($1, $2, $3, $4)")
            .bind(self.label.as_str())
            .bind(i64::from(attempt.number()))
            .bind(tenancy::current_key())
            .bind(database)
            .statement()
            .await?;

        if self.fail_first && attempt.number() == 1 {
            return Err(laravel::Error::msg("the first attempt fails on purpose"));
        }
        Ok(())
    }
}

/// The queue database's key for `test`. Its database is `tenancy_test_<key>`.
fn queue_key(test: &str) -> String {
    process_key(&format!("q_{test}"))
}

fn swap_database(url: &str, database: &str) -> String {
    let mut url = url::Url::parse(url).expect("a URL");
    url.set_path(&format!("/{database}"));
    url.into()
}

/// A database-per-tenant application whose `database` queue lives in `test`'s queue database.
fn jobs_app(test: &'static str, routes: impl FnOnce(&mut Router) + 'static) -> Application {
    let url = url_or_unreachable();
    let queue_url = swap_database(&url, &format!("{PREFIX}{}", queue_key(test)));

    database_builder(&url, |_| {})
        .with_config(move |config, _env| {
            let mut connection = ConnectionConfig::new(queue_url).acquire_timeout(5.seconds());
            connection.max_connections = 4;
            config.database.add_connection(QUEUE_DB, connection);

            config.queue.default = "database".into();
            for connection in config.queue.connections.values_mut() {
                if let queue::ConnectionConfig::Database(connection) = connection {
                    connection.connection = Some(QUEUE_DB.into());
                }
            }
            if let queue::FailedJobs::Database(failed) = &mut config.queue.failed {
                failed.connection = Some(QUEUE_DB.into());
            }
            config.queue.batches.connection = Some(QUEUE_DB.into());
        })
        .with_routing(|routing, _config| {
            routing.routes(routes);
        })
        .create()
}

/// Create the queue tables and the `seen` table in the queue database.
async fn prepare_queue() {
    let connection = laravel::db::connection(QUEUE_DB).unwrap();
    connection
        .transaction(async |tx| queue_tables::migrate(tx).await)
        .await
        .unwrap();
    connection
        .query("CREATE TABLE seen (label TEXT NOT NULL, attempt BIGINT NOT NULL, tenant TEXT, database TEXT NOT NULL)")
        .statement()
        .await
        .unwrap();
}

/// Work `queue` until it's empty.
async fn work(app: &Application, queue: &str) {
    app.command(&format!(
        "queue:work database --queue={queue} --stop-when-empty --sleep=0"
    ))
    .await
    .assert_successful();
}

/// Every `seen` row as (label, attempt, tenant, database).
async fn seen() -> Vec<(String, i64, Option<String>, String)> {
    laravel::db::connection(QUEUE_DB)
        .unwrap()
        .query("SELECT label, attempt, tenant, database FROM seen ORDER BY label, attempt")
        .select()
        .await
        .unwrap()
        .iter()
        .map(|row| {
            (
                row.try_get("label").unwrap(),
                row.try_get("attempt").unwrap(),
                row.try_get("tenant").unwrap(),
                row.try_get("database").unwrap(),
            )
        })
        .collect()
}

// Invariant 3: one request dispatches jobs for two tenants concurrently.

const CONCURRENT: &str = "concurrent";

/// Dispatches five jobs as `team`, yielding between them so another scope interleaves. Returns
/// how many times the shared context's `tenant` label named another tenant at dispatch.
async fn dispatch_five(team: &Team) -> laravel::Result<usize> {
    let mut mislabelled = 0;
    for n in 0..5 {
        tokio::task::yield_now().await;
        if laravel::context::get::<String>("tenant").as_deref() != Some(team.0.as_str()) {
            mislabelled += 1;
        }
        Record {
            tenant: JobTenant::require()?,
            label: format!("{}-{n}", team.0),
            fail_first: false,
        }
        .dispatch()
        .on_queue(CONCURRENT)
        .await?;
    }
    Ok(mislabelled)
}

fn concurrent_app() -> Application {
    jobs_app(CONCURRENT, |route: &mut Router| {
        route.get("/dispatch", || async {
            let a = Team(process_key("conc_a"));
            let b = Team(process_key("conc_b"));
            let (a, b) = tokio::join!(
                tenancy::run(&a, dispatch_five(&a)),
                tenancy::run(&b, dispatch_five(&b))
            );
            let mislabelled = a?? + b??;
            Ok::<_, laravel::Error>(mislabelled.to_string())
        });
    })
}

#[laravel::test(app = concurrent_app)]
async fn one_request_dispatching_for_two_tenants_runs_each_job_as_its_own_tenant(app: Application) {
    let Some(url) =
        database_url("one_request_dispatching_for_two_tenants_runs_each_job_as_its_own_tenant")
    else {
        return;
    };
    let keys = vec![
        queue_key(CONCURRENT),
        process_key("conc_a"),
        process_key("conc_b"),
    ];

    with_keys(&url, keys, |teams| async move {
        prepare_queue().await;
        // Register both tenants' connections first. A first registration waits on the database
        // to verify the connection, which would let one tenant finish before the other starts.
        for team in &teams[1..] {
            tenancy::run(team, async {}).await.unwrap();
        }

        let response = app.get("/dispatch").await;
        response.assert_status(200);
        // The shared context's label was wrong for some dispatches, which is why jobs carry the
        // tenant in their own data.
        let mislabelled: usize = response.text().trim().parse().unwrap();
        assert!(
            mislabelled > 0,
            "the scopes didn't interleave, so the test proves nothing"
        );

        work(&app, CONCURRENT).await;

        let seen = seen().await;
        assert_eq!(seen.len(), 10, "{seen:?}");
        for (label, attempt, tenant, database) in &seen {
            let owner = label.rsplit_once('-').unwrap().0;
            assert_eq!(*attempt, 1);
            assert_eq!(tenant.as_deref(), Some(owner), "{label} ran as {tenant:?}");
            assert_eq!(
                database,
                &format!("{PREFIX}{owner}"),
                "{label} used {database}"
            );
        }
        for team in &teams[1..] {
            assert_eq!(
                seen.iter()
                    .filter(|row| row.2.as_deref() == Some(team.0.as_str()))
                    .count(),
                5
            );
        }
    })
    .await;
}

// Invariant 3: the tenant survives a retry.

const RETRY: &str = "retry";

fn retry_app() -> Application {
    jobs_app(RETRY, |_| {})
}

#[laravel::test(app = retry_app)]
async fn a_retried_job_runs_as_its_tenant_on_every_attempt(app: Application) {
    let Some(url) = database_url("a_retried_job_runs_as_its_tenant_on_every_attempt") else {
        return;
    };
    let keys = vec![queue_key(RETRY), process_key("retry_a")];

    with_keys(&url, keys, |teams| async move {
        prepare_queue().await;
        let tenant = &teams[1];

        tenancy::run(tenant, async {
            Record {
                tenant: JobTenant::require()?,
                label: "retried".into(),
                fail_first: true,
            }
            .dispatch()
            .on_queue(RETRY)
            .await
        })
        .await
        .unwrap()
        .unwrap();

        work(&app, RETRY).await;

        let database = format!("{PREFIX}{}", tenant.0);
        assert_eq!(
            seen().await,
            [
                (
                    "retried".to_owned(),
                    1,
                    Some(tenant.0.clone()),
                    database.clone()
                ),
                ("retried".to_owned(), 2, Some(tenant.0.clone()), database),
            ]
        );
    })
    .await;
}

// Central jobs, and tenants that no longer exist.

const CENTRAL_JOBS: &str = "central_jobs";

fn central_app() -> Application {
    jobs_app(CENTRAL_JOBS, |_| {})
}

#[laravel::test(app = central_app)]
async fn a_central_job_runs_centrally_even_when_dispatched_inside_a_tenant(app: Application) {
    let Some(url) =
        database_url("a_central_job_runs_centrally_even_when_dispatched_inside_a_tenant")
    else {
        return;
    };
    let central_database = url::Url::parse(&url)
        .unwrap()
        .path()
        .trim_start_matches('/')
        .to_owned();
    let keys = vec![queue_key(CENTRAL_JOBS), process_key("central_a")];

    with_keys(&url, keys, |teams| async move {
        prepare_queue().await;

        tenancy::run(&teams[1], async {
            Record {
                tenant: JobTenant::central(),
                label: "central".into(),
                fail_first: false,
            }
            .dispatch()
            .on_queue(CENTRAL_JOBS)
            .await
        })
        .await
        .unwrap()
        .unwrap();

        work(&app, CENTRAL_JOBS).await;

        assert_eq!(
            seen().await,
            [("central".to_owned(), 1, None, central_database)]
        );
    })
    .await;
}

const GHOST: &str = "ghost";

fn ghost_app() -> Application {
    jobs_app(GHOST, |_| {})
}

#[laravel::test(app = ghost_app)]
async fn a_job_for_a_missing_tenant_fails_without_running(app: Application) {
    let Some(url) = database_url("a_job_for_a_missing_tenant_fails_without_running") else {
        return;
    };

    with_keys(&url, vec![queue_key(GHOST)], |_teams| async move {
        prepare_queue().await;

        let ghost: JobTenant =
            serde_json::from_str(&format!("\"ghost_{}\"", std::process::id())).unwrap();
        Record {
            tenant: ghost,
            label: "ghost".into(),
            fail_first: false,
        }
        .dispatch()
        .on_queue(GHOST)
        .await
        .unwrap();

        work(&app, GHOST).await;

        assert!(seen().await.is_empty(), "the job ran");
        let failed = laravel::db::connection(QUEUE_DB)
            .unwrap()
            .query("SELECT count(*) FROM failed_jobs")
            .scalar::<i64>()
            .await
            .unwrap();
        assert_eq!(failed, Some(1));
    })
    .await;
}

// Dispatch side, without a server.

#[laravel::test]
async fn require_refuses_to_capture_outside_a_tenant() {
    let error = JobTenant::require().unwrap_err();
    assert!(matches!(
        error.downcast_ref(),
        Some(laravel_rust_tenancy::TenancyError::NoTenant)
    ));
    assert_eq!(JobTenant::current().unwrap(), JobTenant::central());
}
