//! `TenancyConfig::refuse_unscoped_queries`: a query outside every scope is refused, and tenant
//! and central work isn't. On the driver `TENANCY_TEST_DRIVER` selects; tests that need a server
//! skip without one.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use laravel::Application;
use laravel::config::database::ConnectionConfig;
use laravel::config::queue;
use laravel::foundation::ApplicationBuilder;
use laravel::queue::job;
use laravel::testing::{MakesConsoleRequests as _, MakesHttpRequests as _};
use laravel::time::ToSpan as _;
use laravel_rust_tenancy::jobs::{JobTenant, TenantAware};
use laravel_rust_tenancy::middleware::{EnsureCentral, InitializeTenancy};
use laravel_rust_tenancy::resolvers::{HeaderResolver, TenantFinder, find_with};
use laravel_rust_tenancy::{Mode, TenancyConfig, TenancyError, TenantKey, Tenants, tenancy};
use support::{
    CENTRAL, PREFIX, Team, current_database, database_builder, database_name, database_url,
    process_key, unreachable_url, url_or_unreachable, with_database_name, with_keys,
};

/// The tenant, whose finder queries the central database, as an application's does.
async fn find(key: TenantKey) -> laravel::Result<Option<Team>> {
    support::query("SELECT 1::text").scalar::<String>().await?;
    Ok(key
        .as_str()
        .starts_with("unscoped")
        .then(|| Team(key.into())))
}

fn builder(url: &str) -> ApplicationBuilder {
    database_builder(url, |tenancy| {
        tenancy.central_connection = None;
        tenancy.central_domains = vec!["example.test".into()];
    })
    .with_config(|config, _env| TenancyConfig::refuse_unscoped_queries(config))
    .with_services(|app| {
        app.instance(Tenants::new(find_with(find)));
    })
    .with_routing(|routing, _config| {
        routing.routes(|route| {
            route
                .middleware(InitializeTenancy::new(
                    HeaderResolver::new(),
                    find_with(find),
                ))
                .group(|route| {
                    route.get("/tenant", || async { current_database().await });
                });
            route.middleware(EnsureCentral).group(|route| {
                route.get("/central", || async { current_database().await });
            });
            route.get("/neither", || async {
                support::query("SELECT 1::text").scalar::<String>().await?;
                Ok::<_, laravel::Error>("ran")
            });
        });
    })
}

fn app() -> Application {
    builder(&url_or_unreachable()).create()
}

fn is_refused(error: &laravel::Error) -> bool {
    matches!(
        error.downcast_ref(),
        Some(TenancyError::UnscopedQuery { .. })
    )
}

#[laravel::test(app = app)]
async fn a_query_outside_every_scope_is_refused(app: Application) {
    let Some(url) = database_url("a_query_outside_every_scope_is_refused") else {
        return;
    };
    with_keys(&url, vec![process_key("unscoped")], |teams| async move {
        let team = &teams[0];
        let config = laravel::config();
        let theirs = database_name(config.section(), &team.0);
        assert_eq!(
            config
                .section::<TenancyConfig>()
                .central_connection
                .as_deref(),
            Some(CENTRAL)
        );

        let refused = || async {
            let error = support::query("SELECT 1::text")
                .scalar::<String>()
                .await
                .unwrap_err();
            assert!(is_refused(&error), "{error}");
        };
        refused().await;
        let error = laravel::db::transaction(async |_| {
            support::query("SELECT 1::text").scalar::<String>().await
        })
        .await
        .unwrap_err();
        assert!(is_refused(&error), "{error}");

        // As a tenant, centrally, and centrally inside a tenant.
        let (tenant, inner) = tenancy::run(team, async {
            (
                current_database().await,
                tenancy::central(current_database()).await,
            )
        })
        .await
        .unwrap();
        assert_eq!(tenant, theirs);
        let central = tenancy::central(current_database()).await;
        assert_eq!(inner, central);
        assert_ne!(central, theirs);
        // Named explicitly.
        laravel::db::connection(CENTRAL)
            .unwrap()
            .query(support::q("SELECT 1::text"))
            .scalar::<String>()
            .await
            .unwrap();
        // Outside again once the scopes are over.
        refused().await;

        // The finder's own queries are central work, for requests and for the directory.
        app.get("/tenant")
            .header("x-tenant", &team.0)
            .await
            .assert_status(200)
            .assert_see(&theirs);
        app.get("http://example.test/central")
            .await
            .assert_status(200)
            .assert_see(&central);
        app.get("/neither").await.assert_status(500);
        app.command(&format!("tenants:list --tenant={}", team.0))
            .await
            .assert_successful()
            .assert_output_contains(&team.0);
    })
    .await;
}

/// The connection that holds the queue tables.
const QUEUE_DB: &str = "queue_db";

mod queue_tables {
    laravel::queue::tables!();
}

fn queue_key() -> String {
    process_key("q_unscoped")
}

/// Queries the default connection, with nothing saying whose work it is.
#[derive(laravel::queue::Queueable)]
struct Forgot {}

#[job(name = "tenancy_tests.unscoped_forgot", tries = 1)]
impl Forgot {
    async fn handle(self) -> laravel::Result<()> {
        support::query("SELECT 1::text").scalar::<String>().await?;
        Ok(())
    }
}

/// The same, declared as central or a tenant's.
#[derive(laravel::queue::Queueable)]
struct Declared {
    tenant: JobTenant,
}

#[job(name = "tenancy_tests.unscoped_declared", tries = 1)]
impl Declared {
    fn middleware(&self) -> TenantAware<impl TenantFinder<Tenant = Team> + use<>> {
        TenantAware::new(&self.tenant, find_with(find))
    }

    async fn handle(self) -> laravel::Result<()> {
        support::query("SELECT 1::text").scalar::<String>().await?;
        Ok(())
    }
}

fn jobs_app() -> Application {
    let url = url_or_unreachable();
    let queue_url = with_database_name(&url, &format!("{PREFIX}{}", queue_key()));
    builder(&url)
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
        })
        .create()
}

#[laravel::test(app = jobs_app)]
async fn a_job_that_forgot_its_tenant_fails_and_a_declared_one_runs(app: Application) {
    let Some(url) = database_url("a_job_that_forgot_its_tenant_fails_and_a_declared_one_runs")
    else {
        return;
    };
    let keys = vec![queue_key(), process_key("unscoped_job")];
    with_keys(&url, keys, |teams| async move {
        let queue = laravel::db::connection(QUEUE_DB).unwrap();
        queue
            .transaction(async |tx| queue_tables::migrate(tx).await)
            .await
            .unwrap();
        tenancy::run(&teams[1], async {
            Forgot {}.dispatch().await?;
            Declared {
                tenant: JobTenant::require()?,
            }
            .dispatch()
            .await?;
            Declared {
                tenant: JobTenant::central(),
            }
            .dispatch()
            .await
        })
        .await
        .unwrap()
        .unwrap();
        app.command("queue:work database --stop-when-empty --sleep=0")
            .await
            .assert_successful();

        let failed: Vec<String> = queue
            .query(support::q("SELECT error FROM failed_jobs"))
            .select()
            .await
            .unwrap()
            .iter()
            .map(|row| row.try_get("error").unwrap())
            .collect();
        assert_eq!(failed.len(), 1, "{failed:?}");
        assert!(
            failed[0].contains("outside every tenancy scope"),
            "{failed:?}"
        );
    })
    .await;
}

/// The boot error of an application whose configuration `change`s after the refusal is set up.
async fn boot_error(change: impl FnOnce(&mut laravel::config::Config) + 'static) -> String {
    let app = builder(&unreachable_url())
        .with_config(move |config, _env| change(config))
        .create();
    let error = app.boot().await.unwrap_err();
    assert!(
        matches!(
            error.downcast_ref(),
            Some(TenancyError::UnscopedConnection { .. })
        ),
        "{error}"
    );
    error.to_string()
}

#[tokio::test]
async fn a_configuration_it_cant_work_with_doesnt_boot() {
    boot_error(|config| config.database.default = CENTRAL.into()).await;
    boot_error(|config| {
        config.section_mut::<TenancyConfig>().central_connection = Some("tenancy_unscoped".into());
    })
    .await;
    boot_error(|config| {
        config.section_mut::<TenancyConfig>().template_connection = "tenancy_unscoped".into();
    })
    .await;
    boot_error(|config| config.section_mut::<TenancyConfig>().mode = Mode::SingleDatabase).await;
}
