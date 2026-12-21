//! Laravel Rust 0.4's finish callbacks (`context::on_finish` and `on_finish_for`) registered inside
//! a tenant scope: in a request under `InitializeTenancy`, in a job under `TenantAware`, and in a
//! command run by `tenants:run`.
//!
//! The framework keeps the callbacks in the request's, job's or command's context and runs them
//! when that context finishes, after the package's tenant scope has ended. So they run centrally:
//! no tenant, and in database-per-tenant mode on the central database. These tests pin that, and
//! the tenant-safe pattern: capture the tenant, and enter it again inside the callback.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::large_futures,
    missing_docs
)]

mod support;

use std::sync::Mutex;

use laravel::Application;
use laravel::console::{Console, clap, command};
use laravel::context;
use laravel::queue::job;
use laravel::routing::Router;
use laravel::testing::{MakesConsoleRequests as _, MakesHttpRequests as _};
use laravel_rust_tenancy::jobs::{JobTenant, TenantAware};
use laravel_rust_tenancy::middleware::InitializeTenancy;
use laravel_rust_tenancy::resolvers::{FindWith, HeaderResolver, find_with};
use laravel_rust_tenancy::tenant_commands::TenantCommands;
use laravel_rust_tenancy::{Mode, TenantKey, Tenants, tenancy};
use support::{
    CENTRAL, PREFIX, Team, database_builder_on, database_url, process_key, url_or_unreachable,
    with_database, with_database_name, with_keys,
};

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

/// What each callback saw: `(label, tenant or "central", database)`. Labels carry the tenant's
/// key, so tests read only their own entries.
static SEEN: Mutex<Vec<(String, String, String)>> = Mutex::new(Vec::new());

fn seen(label: &str) -> Vec<(String, String)> {
    SEEN.lock()
        .unwrap()
        .iter()
        .filter(|(seen, _, _)| seen == label)
        .map(|(_, tenant, database)| (tenant.clone(), database.clone()))
        .collect()
}

async fn record(label: String) -> laravel::Result<()> {
    let tenant = tenancy::checked_key()?.unwrap_or_else(|| "central".to_owned());
    let database = support::current_database().await;
    SEEN.lock().unwrap().push((label, tenant, database));
    Ok(())
}

/// Registers both kinds of callback for `what` in the current tenant: one as it is, labelled
/// `{what}:{key}`, and one that enters the tenant again, labelled `{what}-safe:{key}`. Also an
/// `on_finish_for` one, labelled `{what}-for:{key}`.
fn register(what: &str) {
    let key = tenancy::require_key().unwrap();
    let plain = format!("{what}:{key}");
    context::on_finish(move || record(plain));
    let keyed = format!("{what}-for:{key}");
    context::on_finish_for("finish-test", move || record(keyed));
    let safe = format!("{what}-safe:{key}");
    let team = Team(key);
    context::on_finish(move || async move { tenancy::run(&team, record(safe)).await? });
}

#[derive(laravel::queue::Queueable)]
struct Finish {
    tenant: JobTenant,
}

#[job(name = "finish_tests.finish")]
impl Finish {
    fn middleware(&self) -> TenantAware<Finder> {
        TenantAware::new(&self.tenant, teams())
    }

    async fn handle(self) -> laravel::Result<()> {
        register("job");
        Ok(())
    }
}

#[derive(clap::Parser)]
#[command(name = "probe:finish")]
struct FinishCommand;

#[command]
impl FinishCommand {
    async fn handle(self, _console: &mut Console) -> laravel::Result<u8> {
        register("command");
        Ok(0)
    }
}

fn routes(route: &mut Router) {
    route
        .middleware(InitializeTenancy::new(HeaderResolver::new(), teams()))
        .group(|route| {
            route.get("/finish", || async {
                register("request");
                "registered"
            });
        });
}

fn central(test: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("fin_{test}")))
}

fn app(test: &str, mode: Mode) -> Application {
    let url = url_or_unreachable();
    database_builder_on(
        &url,
        &with_database_name(&url, &central(test)),
        move |config| {
            config.mode = mode;
        },
    )
    .replace_env(laravel::config::Env::from_iter([
        ("APP_ENV", "testing"),
        (
            "APP_KEY",
            "base64:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=",
        ),
    ]))
    .with_config(|config, _env| {
        config.queue.default = "database".into();
    })
    .with_services(|app| {
        app.instance(Tenants::new(teams()));
        app.instance(TenantCommands::new().add::<FinishCommand>());
    })
    .with_routing(|routing, _config| {
        routing.web(routes);
    })
    .create()
}

/// Runs a request, a job and a `tenants:run` command in `key`'s scope, each registering
/// callbacks, and returns `key`'s database name as the tenant sees it.
async fn run_everything(app: &Application, key: &str) -> String {
    laravel::db::connection(CENTRAL)
        .unwrap()
        .transaction(async |tx| queue_tables::migrate(tx).await)
        .await
        .unwrap();
    let team = Team(key.to_owned());
    let tenant_database = tenancy::run(&team, support::current_database())
        .await
        .unwrap();

    app.get("/finish")
        .header("x-tenant", key)
        .await
        .assert_status(200);
    tenancy::run(&team, async {
        laravel::queue::dispatch(Finish {
            tenant: JobTenant::require().unwrap(),
        })
        .await
        .unwrap();
    })
    .await
    .unwrap();
    app.command("queue:work database --stop-when-empty --sleep=0")
        .await
        .assert_successful();
    app.command(&format!("tenants:run probe:finish --tenant={key}"))
        .await
        .assert_successful();
    tenant_database
}

/// Every plain callback ran centrally; every one that entered the tenant again ran as it.
fn assert_central_then_safe(key: &str, central_database: &str, tenant_database: &str) {
    for what in ["request", "job", "command"] {
        for plain in [format!("{what}:{key}"), format!("{what}-for:{key}")] {
            assert_eq!(
                seen(&plain),
                vec![("central".to_owned(), central_database.to_owned())],
                "{plain}"
            );
        }
        let safe = format!("{what}-safe:{key}");
        assert_eq!(
            seen(&safe),
            vec![(key.to_owned(), tenant_database.to_owned())],
            "{safe}"
        );
    }
}

fn per_tenant_app() -> Application {
    app("db", Mode::Database)
}

#[laravel::test(app = per_tenant_app)]
async fn finish_callbacks_run_centrally_after_the_tenant_scope_per_tenant_database(
    app: Application,
) {
    let Some(url) = database_url("finish_callbacks_per_tenant_database") else {
        return;
    };
    let key = process_key("fin_db_tenant");
    with_database(&url, &central("db"), async {
        let central_database = support::current_database().await;
        with_keys(&url, vec![key.clone()], |_teams| async move {
            let tenant_database = run_everything(&app, &key).await;
            assert_ne!(tenant_database, central_database);
            assert_central_then_safe(&key, &central_database, &tenant_database);
        })
        .await;
    })
    .await;
}

fn single_app() -> Application {
    app("single", Mode::SingleDatabase)
}

#[laravel::test(app = single_app)]
async fn finish_callbacks_run_centrally_after_the_tenant_scope_single_database(app: Application) {
    let Some(url) = database_url("finish_callbacks_single_database") else {
        return;
    };
    let key = process_key("fin_single_tenant");
    with_database(&url, &central("single"), async {
        let central_database = support::current_database().await;
        let tenant_database = run_everything(&app, &key).await;
        assert_eq!(tenant_database, central_database);
        assert_central_then_safe(&key, &central_database, &tenant_database);
    })
    .await;
}
