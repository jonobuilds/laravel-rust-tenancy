//! REVIEW-2's unverified suspicions, each settled by a test (REVIEW-2 item 8).
//!
//! A suspicion that turned out to be a real hole keeps an `#[ignore = "suspicion confirmed: …"]`
//! test asserting the safe behaviour, as the review findings do. One that turned out safe has a
//! passing test. Two live elsewhere: the stale lease after `forget` in `src/connections.rs`, and
//! schema-qualified tables and `case` expressions in `src/single_guard.rs`.

// Tests stay async so `#[laravel::test]` runs them inside the application's context. Their
// futures hold the framework's query futures, which are large; boxing them would only add noise.
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use std::sync::Mutex;

use laravel::Application;
use laravel::config::Env;
use laravel::config::database::ConnectionConfig;
use laravel::config::queue;
use laravel::event::{Event, listener};
use laravel::routing::Router;
use laravel::testing::{MakesConsoleRequests, MakesHttpRequests};
use laravel::time::ToSpan as _;
use laravel_tenancy::jobs::{JobTenant, TenantAware};
use laravel_tenancy::middleware::InitializeTenancy;
use laravel_tenancy::migrations::TenantMigrations;
use laravel_tenancy::resolvers::{FindWith, HeaderResolver, find_with};
use laravel_tenancy::signed::ValidateTenantSignature;
use laravel_tenancy::{
    Mode, TenancyConfig, TenancyError, TenancyServiceProvider, TenantKey, Tenants, tenancy,
};
use support::{
    PREFIX, Team, UNREACHABLE_URL, database_builder, database_url, process_key, url_or_unreachable,
    with_database_name, with_keys,
};

type Finder = FindWith<Team, fn(TenantKey) -> std::future::Ready<laravel::Result<Option<Team>>>>;

fn teams() -> Finder {
    fn find(key: TenantKey) -> std::future::Ready<laravel::Result<Option<Team>>> {
        std::future::ready(Ok(Some(Team(key.into()))))
    }
    find_with(find as fn(_) -> _)
}

async fn current_database() -> String {
    laravel::db::default_connection()
        .unwrap()
        .query("SELECT current_database()::text")
        .scalar::<String>()
        .await
        .unwrap()
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------------------------
// Queued listeners on a real worker.
// ---------------------------------------------------------------------------------------------

const QUEUE_DB: &str = "queue_db";

mod queue_tables {
    laravel::queue::tables!();
}

static HEARD: Mutex<Vec<(String, Option<String>, String)>> = Mutex::new(Vec::new());

#[derive(laravel::event::Event, laravel::queue::Queueable)]
pub struct Pinged {
    pub tenant: JobTenant,
    pub label: String,
}

async fn heard(listener: &str, event: &Pinged) {
    let database = current_database().await;
    HEARD.lock().unwrap().push((
        format!("{}:{listener}", event.label),
        tenancy::current_key(),
        database,
    ));
}

/// A queued listener with no middleware.
#[listener(queued, name = "suspicions.plain")]
async fn plain_listener(event: Event<Pinged>) -> laravel::Result<()> {
    heard("plain", &event).await;
    Ok(())
}

/// A queued listener that re-enters the event's tenant through `middleware(event)`.
pub struct AwareListener;

#[listener(queued, name = "suspicions.aware")]
impl AwareListener {
    fn middleware(event: &Pinged) -> TenantAware<Finder> {
        TenantAware::new(&event.tenant, teams())
    }

    async fn handle(event: Event<Pinged>) -> laravel::Result<()> {
        heard("aware", &event).await;
        Ok(())
    }
}

fn worker_app() -> Application {
    let url = url_or_unreachable();
    let queue_url = with_database_name(&url, &format!("{PREFIX}{}", process_key("s_queue")));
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
        .with_events(|events, _config| {
            events.listen(plain_listener).listen(AwareListener);
        })
        .create()
}

/// A framework-built queued listener runs on the worker with no tenant on the central connection;
/// one that declares `middleware(event)` with `TenantAware` runs as the event's tenant.
#[laravel::test(app = worker_app)]
async fn a_queued_listener_on_a_worker_runs_centrally_unless_it_uses_tenant_aware(
    app: Application,
) {
    let Some(url) =
        database_url("a_queued_listener_on_a_worker_runs_centrally_unless_it_uses_tenant_aware")
    else {
        return;
    };
    let central = url::Url::parse(&url).unwrap().path()[1..].to_owned();
    with_keys(
        &url,
        vec![process_key("s_queue"), process_key("s_worker")],
        |teams| async move {
            let connection = laravel::db::connection(QUEUE_DB).unwrap();
            connection
                .transaction(async |tx| queue_tables::migrate(tx).await)
                .await
                .unwrap();
            let tenant = teams[1].clone();
            Box::pin(tenancy::run(&tenant, async {
                laravel::event::dispatch(Pinged {
                    tenant: JobTenant::require()?,
                    label: "worker".into(),
                })
                .await
            }))
            .await
            .unwrap()
            .unwrap();

            app.command("queue:work database --stop-when-empty --sleep=0")
                .await
                .assert_successful();

            let mut heard = HEARD.lock().unwrap().clone();
            heard.sort();
            assert_eq!(
                heard,
                [
                    (
                        "worker:aware".to_owned(),
                        Some(tenant.0.clone()),
                        format!("{PREFIX}{}", tenant.0)
                    ),
                    ("worker:plain".to_owned(), None, central),
                ]
            );
        },
    )
    .await;
}

// ---------------------------------------------------------------------------------------------
// Signed URLs with HeaderResolver.
// ---------------------------------------------------------------------------------------------

async fn download() -> String {
    format!(
        "download for {}",
        tenancy::current_key().unwrap_or_default()
    )
}

fn signed_app() -> Application {
    Application::configure()
        .replace_env(Env::from_iter([
            ("APP_ENV", "testing"),
            (
                "APP_KEY",
                "base64:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=",
            ),
        ]))
        .with_providers(|providers| {
            providers.add(TenancyServiceProvider);
        })
        .with_config(|config, _env| {
            config.section_mut::<TenancyConfig>().mode = Mode::SingleDatabase;
        })
        .with_routing(|routing, _config| {
            routing.routes(|route: &mut Router| {
                route
                    .middleware(InitializeTenancy::new(HeaderResolver::new(), teams()))
                    .group(|route| {
                        route.get("/link", || async {
                            laravel_tenancy::signed::signed_route(
                                download,
                                Vec::<(&str, &str)>::new(),
                            )
                        });
                        route.get("/plain-link", || async {
                            laravel::url::signed_route(download, ())
                        });
                        route.middleware(ValidateTenantSignature).group(|route| {
                            route.get("/download", download);
                        });
                    });
            });
        })
        .create()
}

/// A URL signed for one tenant shouldn't open another tenant's resource. The signature covers
/// scheme, host, path and query; with `HeaderResolver` the tenant is in none of them.
#[laravel::test(app = signed_app)]
async fn a_signed_url_from_one_tenant_does_not_verify_in_another_with_header_resolver(
    app: Application,
) {
    let link = app.get("/link").header("X-Tenant", "acme").await;
    link.assert_status(200);
    let url = link.text();
    let path = &url[url.find("/download").expect("a download URL")..];

    app.get(path)
        .header("X-Tenant", "acme")
        .await
        .assert_status(200)
        .assert_see("download for acme");

    let other = app.get(path).header("X-Tenant", "globex").await;
    assert!(
        !other.text().contains("download for globex"),
        "acme's signed URL opened globex's download"
    );
    other.assert_status(403);

    // The tenant parameter can't be edited: the signature covers it.
    let edited = path.replace("_tenant=acme", "_tenant=globex");
    assert_ne!(edited, path);
    app.get(&edited)
        .header("X-Tenant", "globex")
        .await
        .assert_status(403);

    // A URL signed without the tenant (the framework's helper) is refused on the route.
    let plain = app
        .get("/plain-link")
        .header("X-Tenant", "acme")
        .await
        .text();
    let plain = &plain[plain.find("/download").expect("a download URL")..];
    app.get(plain)
        .header("X-Tenant", "acme")
        .await
        .assert_status(403);

    // No tenant at all.
    app.get(path).await.assert_status(404);
}

// ---------------------------------------------------------------------------------------------
// A tenant keyed `template`.
// ---------------------------------------------------------------------------------------------

fn unreachable_app() -> Application {
    database_builder(UNREACHABLE_URL, |_| {}).create()
}

/// `tenant_template` is the template connection's name, so the tenant `template` is refused
/// rather than given the template connection. Safe, but that key can never be entered.
#[laravel::test(app = unreachable_app)]
async fn a_tenant_keyed_template_is_refused_with_connection_name_taken(_app: Application) {
    let error = tenancy::run(&Team("template".into()), async {})
        .await
        .unwrap_err();
    assert!(
        matches!(
            error.downcast_ref(),
            Some(TenancyError::ConnectionNameTaken { name }) if name == "tenant_template"
        ),
        "{error}"
    );
}

// ---------------------------------------------------------------------------------------------
// Keys that differ only in case.
// ---------------------------------------------------------------------------------------------

fn case_app() -> Application {
    database_builder(&url_or_unreachable(), |_| {}).create()
}

/// On PostgreSQL, `Acme` and `acme` get distinct database and connection names, and each reads
/// its own database. Case-insensitive servers (MySQL on some platforms) aren't testable here.
#[laravel::test(app = case_app)]
async fn keys_that_differ_only_in_case_reach_their_own_databases_on_postgres(_app: Application) {
    let Some(url) =
        database_url("keys_that_differ_only_in_case_reach_their_own_databases_on_postgres")
    else {
        return;
    };
    let lower = process_key("scase");
    let upper = lower.replacen("scase", "SCASE", 1);
    let config = laravel::config();
    let tenancy_config = config.section::<TenancyConfig>();
    let name = |key: &str| {
        tenancy_config
            .database_name(&TenantKey::parse(key).unwrap())
            .unwrap()
    };
    assert_ne!(name(&lower), name(&upper));

    with_keys(&url, vec![lower, upper], |teams| async move {
        for team in &teams {
            let database = Box::pin(tenancy::run(team, current_database()))
                .await
                .unwrap();
            assert_eq!(database, format!("{PREFIX}{}", team.0));
        }
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// Commands in single-database mode.
// ---------------------------------------------------------------------------------------------

fn single_commands_app() -> Application {
    database_builder(UNREACHABLE_URL, |config| config.mode = Mode::SingleDatabase)
        .with_services(|app| {
            app.instance(Tenants::new(teams()));
            app.instance(TenantMigrations::new());
        })
        .create()
}

/// The per-tenant database commands have nothing to do in single-database mode and should say
/// so, rather than migrate the shared database once per tenant or drop a `tenant_*` database.
#[laravel::test(app = single_commands_app)]
#[ignore = "suspicion confirmed: database commands don't check the mode"]
async fn database_commands_refuse_to_run_in_single_database_mode(app: Application) {
    for command in [
        "tenants:migrate --tenant=acme",
        "tenants:create-database --tenant=acme",
        "tenants:drop-database --tenant=acme --force",
    ] {
        app.command(command)
            .await
            .assert_failed()
            .assert_error_output_contains("database-per-tenant");
    }
}
