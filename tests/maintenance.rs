//! Per-tenant maintenance mode (0.1.0-beta.4): `tenants:down` and `tenants:up`, requests refused
//! before tenant code runs, queued jobs released. On the driver `TENANCY_TEST_DRIVER` selects.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::large_futures,
    clippy::too_many_lines,
    missing_docs
)]

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};

use laravel::Application;
use laravel::config::database::ConnectionConfig;
use laravel::config::queue;
use laravel::queue::{Attempt, job};
use laravel::routing::Router;
use laravel::testing::{MakesConsoleRequests as _, MakesHttpRequests as _};
use laravel::time::ToSpan as _;
use laravel_rust_tenancy::jobs::{JobTenant, TenantAware};
use laravel_rust_tenancy::middleware::InitializeTenancy;
use laravel_rust_tenancy::resolvers::{HeaderResolver, find_with};
use laravel_rust_tenancy::{Mode, TenancyError, TenantKey, Tenants, tenancy};
use support::{PREFIX, Team, database_builder, database_url, process_key, url_or_unreachable};

/// The connection that holds the queue tables and the `seen` table.
const QUEUE_DB: &str = "queue_db";
const QUEUE: &str = "maintenance";

mod queue_tables {
    laravel::queue::tables!();
}

/// How many times tenant code ran: the handler, and the job.
static HANDLED: AtomicUsize = AtomicUsize::new(0);

type Finder = laravel_rust_tenancy::resolvers::FindWith<
    Team,
    fn(TenantKey) -> std::future::Ready<laravel::Result<Option<Team>>>,
>;

fn teams() -> Finder {
    fn find(key: TenantKey) -> std::future::Ready<laravel::Result<Option<Team>>> {
        std::future::ready(Ok(Some(Team(key.into()))))
    }
    find_with(find as fn(_) -> _)
}

/// The tenants `tenants:down` and `tenants:up` walk without `--tenant`: this test's.
static LISTED: std::sync::LazyLock<std::sync::Mutex<Vec<String>>> =
    std::sync::LazyLock::new(std::sync::Mutex::default);

struct Listed;

impl laravel_rust_tenancy::resolvers::TenantFinder for Listed {
    type Tenant = Team;

    async fn find(&self, key: &TenantKey) -> laravel::Result<Option<Team>> {
        Ok(Some(Team(key.to_string())))
    }

    async fn chunk(
        &self,
        after: Option<&TenantKey>,
        limit: std::num::NonZeroUsize,
    ) -> laravel::Result<Vec<Team>> {
        let mut keys = LISTED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        keys.sort();
        Ok(keys
            .into_iter()
            .filter(|key| after.is_none_or(|after| key.as_str() > after.as_str()))
            .take(limit.get())
            .map(Team)
            .collect())
    }
}

/// Records that it ran, in the queue database.
#[derive(laravel::queue::Queueable)]
struct Touch {
    tenant: JobTenant,
}

#[job(name = "tenancy_tests.maintenance_touch", tries = 3, backoff = 0.seconds())]
impl Touch {
    fn middleware(&self) -> TenantAware<Finder> {
        TenantAware::new(&self.tenant, teams())
    }

    async fn handle(self, attempt: &Attempt) -> laravel::Result<()> {
        laravel::db::connection(QUEUE_DB)?
            .query(support::q(
                "INSERT INTO seen (tenant, attempt) VALUES ($1, $2)",
            ))
            .bind(tenancy::require_key()?)
            .bind(i64::from(attempt.number()))
            .statement()
            .await?;
        Ok(())
    }
}

fn queue_key() -> String {
    process_key("q_maintenance")
}

/// How long a registered tenant connection is trusted before it's checked again, here.
const INTERVAL: std::time::Duration = std::time::Duration::from_millis(1500);

fn app() -> Application {
    app_with(false)
}

fn per_request_app() -> Application {
    app_with(true)
}

fn app_with(per_request: bool) -> Application {
    let url = url_or_unreachable();
    let queue_url = support::with_database_name(&url, &format!("{PREFIX}{}", queue_key()));
    database_builder(&url, move |config| {
        config.readiness_revalidate_interval = INTERVAL;
        config.check_tenant_maintenance_per_request = per_request;
    })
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
    .with_services(|app| {
        app.instance(Tenants::new(Listed));
    })
    .with_routing(|routing, _config| {
        routing.routes(|route: &mut Router| {
            route
                .middleware(InitializeTenancy::new(HeaderResolver::new(), teams()))
                .group(|route| {
                    route.get("/hello", || async {
                        HANDLED.fetch_add(1, Ordering::SeqCst);
                        tenancy::require_key()
                    });
                });
        });
    })
    .create()
}

fn single_app() -> Application {
    support::database_builder(&support::unreachable_url(), |config| {
        config.mode = Mode::SingleDatabase;
    })
    .with_services(|app| {
        app.instance(Tenants::new(teams()));
    })
    .create()
}

async fn hello(app: &Application, key: &str) -> laravel::testing::TestResponse {
    app.get("/hello").header("x-tenant", key).await
}

async fn count(sql: &str) -> i64 {
    laravel::db::connection(QUEUE_DB)
        .unwrap()
        .query(support::q(sql))
        .scalar::<i64>()
        .await
        .unwrap()
        .unwrap_or(0)
}

#[laravel::test(app = app)]
async fn a_tenant_in_maintenance_is_refused_and_its_jobs_wait(app: Application) {
    let Some(url) = database_url("a_tenant_in_maintenance_is_refused_and_its_jobs_wait") else {
        return;
    };
    let keys = vec![queue_key(), process_key("mnt_a"), process_key("mnt_b")];
    let direct_url = url.clone();
    support::with_keys(&url, keys, |teams| async move {
        let connection = laravel::db::connection(QUEUE_DB).unwrap();
        connection
            .transaction(async |tx| queue_tables::migrate(tx).await)
            .await
            .unwrap();
        connection
            .query(support::q(
                "CREATE TABLE seen (tenant TEXT NOT NULL, attempt BIGINT NOT NULL)",
            ))
            .statement()
            .await
            .unwrap();
        let (a, b) = (teams[1].0.clone(), teams[2].0.clone());
        *LISTED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = vec![a.clone(), b.clone()];

        hello(&app, &a).await.assert_status(200).assert_see(&a);

        // One tenant down: refused with its own error before the handler runs; the other isn't.
        app.command(&format!(
            "tenants:down --tenant={a} --message=Upgrading --retry=1"
        ))
        .await
        .assert_successful();
        let before = HANDLED.load(Ordering::SeqCst);
        let down = hello(&app, &a).await;
        down.assert_status(503);
        assert!(matches!(
            down.error().and_then(laravel::Error::downcast_ref),
            Some(TenancyError::TenantInMaintenance { retry_after: Some(1), .. })
        ));
        assert_eq!(HANDLED.load(Ordering::SeqCst), before, "tenant code ran");
        hello(&app, &b).await.assert_status(200);
        // Distinct from a tenant that isn't ready.
        let missing = hello(&app, &process_key("mnt_missing")).await;
        missing.assert_status(503);
        assert!(matches!(
            missing.error().and_then(laravel::Error::downcast_ref),
            Some(TenancyError::TenantNotReady { .. })
        ));

        // A job for the tenant is released, not failed, and runs once it's back up.
        Box::pin(tenancy::run(&teams[1], async {
            Touch {
                tenant: JobTenant::require()?,
            }
            .dispatch()
            .on_queue(QUEUE)
            .await
        }))
        .await
        .unwrap()
        .unwrap();
        let work = format!("queue:work database --queue={QUEUE} --stop-when-empty --sleep=0");
        app.command(&work).await.assert_successful();
        assert_eq!(count("SELECT COUNT(*) FROM seen").await, 0, "it ran");
        assert_eq!(count("SELECT COUNT(*) FROM failed_jobs").await, 0, "it failed");
        assert_eq!(count("SELECT COUNT(*) FROM jobs").await, 1, "it's gone");

        app.command(&format!("tenants:up --tenant={a}"))
            .await
            .assert_successful();
        hello(&app, &a).await.assert_status(200);
        app.travel(2.seconds());
        app.command(&work).await.assert_successful();
        app.travel_back();
        assert_eq!(count("SELECT COUNT(*) FROM seen").await, 1);
        assert_eq!(count("SELECT COUNT(*) FROM failed_jobs").await, 0);

        // The state is in the tenant's database, so it follows the tenant across processes:
        // another process writing the marker takes effect here at the next revalidation.
        let database = support::database_name(
            laravel::config().section::<laravel_rust_tenancy::TenancyConfig>(),
            &b,
        );
        let direct = support::direct_connection(&direct_url, &database);
        app.command(&format!("tenants:down --tenant={b}"))
            .await
            .assert_successful();
        hello(&app, &b).await.assert_status(503);
        direct
            .query("UPDATE tenant_provisioning SET maintenance_since = NULL WHERE id = 1")
            .statement()
            .await
            .unwrap();
        // Within the interval this process still has it down; after it, up.
        hello(&app, &b).await.assert_status(503);
        tokio::time::sleep(INTERVAL + std::time::Duration::from_millis(200)).await;
        hello(&app, &b).await.assert_status(200);
        direct
            .query(support::q(
                "UPDATE tenant_provisioning SET maintenance_since = '2026-12-03T00:00:00Z' WHERE id = 1",
            ))
            .statement()
            .await
            .unwrap();
        hello(&app, &b).await.assert_status(200);
        tokio::time::sleep(INTERVAL + std::time::Duration::from_millis(200)).await;
        hello(&app, &b).await.assert_status(503);

        // A marker from before 0.1.0-beta.4 has no maintenance columns: the tenant isn't down,
        // and `tenants:down` adds them.
        app.command(&format!("tenants:up --tenant={b}"))
            .await
            .assert_successful();
        laravel::db::manager().disconnect(&format!("tenant_{b}"));
        for sql in [
            "DROP TABLE tenant_provisioning",
            "CREATE TABLE tenant_provisioning (id INTEGER PRIMARY KEY, status VARCHAR(16) NOT NULL, identity VARCHAR(64))",
            "INSERT INTO tenant_provisioning (id, status, identity) VALUES (1, 'ready', NULL)",
        ] {
            direct.query(support::q(sql)).statement().await.unwrap();
        }
        hello(&app, &b).await.assert_status(200);
        app.command(&format!("tenants:down --tenant={b}"))
            .await
            .assert_successful();
        hello(&app, &b).await.assert_status(503);
        direct.close().await;

        // Every tenant at once, and back.
        app.command("tenants:up").await.assert_successful();
        app.command("tenants:down").await.assert_successful();
        hello(&app, &a).await.assert_status(503);
        hello(&app, &b).await.assert_status(503);
        app.command("tenants:up").await.assert_successful();
        hello(&app, &a).await.assert_status(200);
        hello(&app, &b).await.assert_status(200);
    })
    .await;
}

/// Without a tenant database to keep the state in, the commands refuse.
#[laravel::test(app = single_app)]
async fn single_database_mode_refuses_maintenance(app: Application) {
    app.command("tenants:down --tenant=acme")
        .await
        .assert_exit_code(1);
    app.command("tenants:up --tenant=acme")
        .await
        .assert_exit_code(1);
}

/// With `check_tenant_maintenance_per_request`, another process's change is seen on the next
/// request, without waiting for the revalidation interval.
#[laravel::test(app = per_request_app)]
async fn per_request_checking_sees_another_process_at_once(app: Application) {
    let Some(url) = database_url("per_request_checking_sees_another_process_at_once") else {
        return;
    };
    let direct_url = url.clone();
    support::with_keys(&url, vec![process_key("mnt_now")], |teams| async move {
        let key = teams[0].0.clone();
        hello(&app, &key).await.assert_status(200);
        let database = support::database_name(
            laravel::config().section::<laravel_rust_tenancy::TenancyConfig>(),
            &key,
        );
        let direct = support::direct_connection(&direct_url, &database);
        direct
            .query(support::q(
                "UPDATE tenant_provisioning SET maintenance_since = '2026-12-03T00:00:00Z' WHERE id = 1",
            ))
            .statement()
            .await
            .unwrap();
        hello(&app, &key).await.assert_status(503);
        direct
            .query("UPDATE tenant_provisioning SET maintenance_since = NULL WHERE id = 1")
            .statement()
            .await
            .unwrap();
        hello(&app, &key).await.assert_status(200);
        direct.close().await;
    })
    .await;
}
