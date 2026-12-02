//! The central-connection rule for database-per-tenant mode (REVIEW-2 item 2), and
//! `tenants:doctor`.
//!
//! The central database is a writable `tenancy_test_*` database. It and the tenant's database
//! each hold a `notes` table: the central one says `central secret`, the tenant's says
//! `tenant note`. `Note` is a tenant model, so `notes` is a declared tenant table.

// Tests stay async so `#[laravel::test]` runs them inside the application's context. Their
// futures hold the framework's query futures, which are large; boxing them would only add noise.
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use std::sync::Mutex;

use laravel::Application;
use laravel::http::Streamed;
use laravel::model::model;
use laravel::queue::job;
use laravel::routing::Router;
use laravel::stream::stream;
use laravel::testing::{MakesConsoleRequests, MakesHttpRequests};
use laravel_rust_tenancy::middleware::InitializeTenancy;
use laravel_rust_tenancy::resolvers::{FindWith, SubdomainResolver, find_with};
use laravel_rust_tenancy::{
    CentralTableRule, TenancyConfig, TenancyError, TenantKey, tenancy, tenant_model,
};
use support::{
    PREFIX, Team, database_builder_on, database_url, execute, process_key, url_or_unreachable,
    with_database, with_database_name, with_keys,
};

#[model]
pub struct Note {
    pub id: i64,
    pub body: String,
}

tenant_model!(Note);

type Finder = FindWith<Team, fn(TenantKey) -> std::future::Ready<laravel::Result<Option<Team>>>>;

fn teams() -> Finder {
    fn find(key: TenantKey) -> std::future::Ready<laravel::Result<Option<Team>>> {
        std::future::ready(Ok(Some(Team(key.into()))))
    }
    find_with(find as fn(_) -> _)
}

/// How a plain `Note::query()` ended: the bodies it read, or the tenancy error's name.
async fn read_notes() -> String {
    match Note::query().get().await {
        Ok(notes) => notes
            .into_iter()
            .map(|note| note.body)
            .collect::<Vec<_>>()
            .join(","),
        Err(error) => match error.downcast_ref::<TenancyError>() {
            Some(TenancyError::TenantTableOnCentral { .. }) => "TenantTableOnCentral".into(),
            _ => format!("other error: {error}"),
        },
    }
}

static SEEN: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

fn seen(label: &str) -> Vec<String> {
    SEEN.lock()
        .unwrap()
        .iter()
        .filter(|(seen, _)| seen == label)
        .map(|(_, value)| value.clone())
        .collect()
}

/// A job with no `TenantAware`, doing a plain model query, as R2-1 describes.
#[derive(laravel::queue::Queueable)]
struct PlainQuery {
    label: String,
}

#[job(name = "central_rule.plain_query")]
impl PlainQuery {
    async fn handle(self) -> laravel::Result<()> {
        let result = read_notes().await;
        SEEN.lock().unwrap().push((self.label, result));
        Ok(())
    }
}

fn central_database(test: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("cr_{test}")))
}

/// A host label that's also a tenant key.
fn host_key(label: &str) -> String {
    format!("cr{label}{}", std::process::id())
}

fn app_for(
    test: &'static str,
    configure: impl FnOnce(&mut TenancyConfig) + 'static,
) -> Application {
    let url = url_or_unreachable();
    database_builder_on(
        &url,
        &with_database_name(&url, &central_database(test)),
        move |config| {
            config.central_domains = vec!["example.test".into()];
            configure(config);
        },
    )
    .with_config(|config, _env| {
        config.queue.default = "sync".into();
    })
    .with_routing(|routing, _config| {
        routing.routes(|route: &mut Router| {
            route
                .middleware(InitializeTenancy::new(SubdomainResolver::new(), teams()))
                .group(|route| {
                    // A raw streamed body: polled after the tenant scope has ended.
                    route.get("/export", || async {
                        Streamed::new(stream! {
                            yield read_notes().await;
                        })
                    });
                });
        });
    })
    .create()
}

/// Run `body` with a central `notes` table and one tenant whose `notes` table differs.
async fn with_notes<F, Fut>(test: &'static str, label: &'static str, body: F)
where
    F: FnOnce(Team) -> Fut,
    Fut: Future<Output = ()>,
{
    let Some(url) = database_url(test) else {
        return;
    };
    with_database(&url, &central_database(test), async {
        // Set up through an unregistered connection to the central database, which the
        // central-connection rule doesn't watch (rule B would refuse `notes` on `central`).
        let manager = laravel::db::manager();
        let setup = manager
            .connect(manager.configuration(support::CENTRAL).unwrap())
            .unwrap();
        for sql in [
            "CREATE TABLE notes (id BIGINT PRIMARY KEY, body TEXT NOT NULL)",
            "INSERT INTO notes VALUES (1, 'central secret')",
            "CREATE TABLE users (id BIGINT PRIMARY KEY)",
        ] {
            setup.query(support::q(sql)).statement().await.unwrap();
        }
        setup.close().await;

        with_keys(&url, vec![host_key(label)], |teams| async move {
            let team = teams[0].clone();
            Box::pin(tenancy::run(&team, async {
                execute("CREATE TABLE notes (id BIGINT PRIMARY KEY, body TEXT NOT NULL)").await;
                execute("INSERT INTO notes VALUES (1, 'tenant note')").await;
            }))
            .await
            .unwrap();
            Box::pin(body(team)).await;
        })
        .await;
    })
    .await;
}

// Rule A, the default.

fn rule_a_app() -> Application {
    // `shared_tables` is ignored under rule A.
    app_for("a", |config| config.shared_tables = vec!["notes".into()])
}

#[laravel::test(app = rule_a_app)]
async fn rule_a_refuses_a_plain_query_in_an_inline_job_and_allows_central_routes(
    _app: Application,
) {
    with_notes("a", "a", |team| async move {
        // An inline job: the framework resets the connection to central, the scope remains.
        Box::pin(tenancy::run(&team, async {
            laravel::queue::dispatch_sync(PlainQuery {
                label: "a_inline".into(),
            })
            .await
        }))
        .await
        .unwrap()
        .unwrap();
        assert_eq!(seen("a_inline"), ["TenantTableOnCentral"]);

        // tenancy::central is the legitimate route to the central table from a tenant scope.
        let central = Box::pin(tenancy::run(&team, tenancy::central(read_notes())))
            .await
            .unwrap();
        assert_eq!(central, "central secret");

        // The tenant's own queries are unaffected.
        let tenant = Box::pin(tenancy::run(&team, read_notes())).await.unwrap();
        assert_eq!(tenant, "tenant note");

        // Central code outside any tenant scope is never affected by rule A.
        assert_eq!(read_notes().await, "central secret");
    })
    .await;
}

// Rule B, opt-in.

fn rule_b_app() -> Application {
    app_for("b", |config| {
        config.central_table_rule = CentralTableRule::Always;
        config.tenant_tables = vec!["users".into()];
        config.shared_tables = vec!["users".into()];
    })
}

#[laravel::test(app = rule_b_app)]
async fn rule_b_refuses_a_streamed_body_and_a_raw_spawn_that_lost_the_scope(app: Application) {
    with_notes("b", "b", |team| async move {
        // A raw streamed body runs after the scope ends, on the central connection.
        let body = app
            .get(format!("http://{}.example.test/export", team.0))
            .await
            .text();
        assert_eq!(body, "TenantTableOnCentral", "the export sent {body:?}");

        // A raw tokio::spawn with a context captured outside the scope: central, no tenant.
        let central_context = laravel::context::Context::current().unwrap();
        let spawned = Box::pin(tenancy::run(&team, async move {
            tokio::spawn(central_context.scope(read_notes()))
                .await
                .unwrap()
        }))
        .await
        .unwrap();
        assert_eq!(spawned, "TenantTableOnCentral");

        // Under rule B, central code is refused too, unless the table is shared.
        assert_eq!(read_notes().await, "TenantTableOnCentral");
        let users = laravel::db::default_connection()
            .unwrap()
            .query(support::q("SELECT count(*) FROM users"))
            .scalar::<i64>()
            .await;
        assert_eq!(
            users.unwrap(),
            Some(0),
            "a shared table stays reachable centrally"
        );

        // tenancy::central and the tenant's own connection keep working for shared tables, and the
        // tenant's queries are unaffected.
        assert_eq!(
            Box::pin(tenancy::run(&team, read_notes())).await.unwrap(),
            "tenant note"
        );
    })
    .await;
}

// tenants:doctor

fn doctor_app() -> Application {
    app_for("doctor", |_| {})
}

#[laravel::test(app = doctor_app)]
async fn doctor_reports_tenant_tables_that_exist_centrally(app: Application) {
    with_notes("doctor", "d", |_team| async move {
        app.command("tenants:doctor")
            .await
            .assert_exit_code(1)
            .assert_output_contains("notes")
            .assert_output_contains("rename one of the tables");
    })
    .await;
}

fn doctor_shared_app() -> Application {
    app_for("doctor_shared", |config| {
        config.shared_tables = vec!["notes".into()];
    })
}

#[laravel::test(app = doctor_shared_app)]
async fn doctor_passes_when_same_named_tables_are_listed_as_shared(app: Application) {
    with_notes("doctor_shared", "e", |_team| async move {
        app.command("tenants:doctor")
            .await
            .assert_successful()
            .assert_output_contains("notes")
            .assert_output_contains("shared_tables");
    })
    .await;
}
