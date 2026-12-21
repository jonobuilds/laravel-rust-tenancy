//! Second, independent review. See `REVIEW-2.md`.
//!
//! Tests marked `#[ignore = "REVIEW-2 …"]` demonstrate a finding. Each asserts the **safe**
//! behaviour, so it fails today, and its failure message says what happened instead. Run them
//! with:
//!
//! ```text
//! TENANCY_TEST_DATABASE_URL=postgres://tenancy_test@127.0.0.1:5432/postgres \
//!     cargo test --all-features --test review2 -- --ignored
//! ```
//!
//! Tests named `sound_*` cover areas this review attacked and could not break. They pass.

// Tests stay async so `#[laravel::test]` runs them inside the application's context. Their
// futures hold the framework's query futures, which are large; boxing them would only add noise.
#![allow(
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::large_futures,
    missing_docs
)]

mod support;

use std::sync::Mutex;

use laravel::Application;
use laravel::config::Env;
use laravel::config::cache::StoreConfig;
use laravel::db::{col, values};
use laravel::event::{Event, listener};
use laravel::http::Streamed;
use laravel::model::model;
use laravel::queue::job;
use laravel::routing::Router;
use laravel::session::Session;
use laravel::stream::{StreamExt as _, stream};
use laravel::testing::MakesHttpRequests;
use laravel::time::ToSpan as _;
use laravel_rust_tenancy::cache::TenantStore;
use laravel_rust_tenancy::jobs::{JobTenant, TenantAware};
use laravel_rust_tenancy::middleware::{
    BindSessionToTenant, EnsureCentral, InitializeTenancy, PreventAccessFromCentralDomains,
};
use laravel_rust_tenancy::models::{TenantModel, TenantRef};
use laravel_rust_tenancy::resolvers::{FindWith, SubdomainResolver, find_with};
use laravel_rust_tenancy::{
    Mode, TenancyConfig, TenancyError, TenancyServiceProvider, TenantKey, belongs_to_tenant,
    tenancy, tenant_model,
};
use support::{
    PREFIX, Team, database_builder, database_builder_on, database_url, execute, process_key,
    unreachable_url, url_or_unreachable, with_database, with_database_name, with_keys,
};

/// A throwaway key for these tests only.
const TEST_APP_KEY: &str = "base64:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";

type Finder = FindWith<Team, fn(TenantKey) -> std::future::Ready<laravel::Result<Option<Team>>>>;

/// Knows every tenant.
fn teams() -> Finder {
    fn find(key: TenantKey) -> std::future::Ready<laravel::Result<Option<Team>>> {
        std::future::ready(Ok(Some(Team(key.into()))))
    }
    find_with(find as fn(_) -> _)
}

fn team(key: &str) -> Team {
    Team(key.into())
}

/// The tenant key in scope and the connection queries would use, as one comparable string.
fn where_am_i() -> String {
    format!(
        "key={:?} connection={}",
        tenancy::current_key(),
        laravel::db::manager().default_connection_name()
    )
}

/// What jobs and listeners saw when they ran, by label.
static OBSERVED: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

fn observed(label: &str) -> Vec<String> {
    OBSERVED
        .lock()
        .unwrap()
        .iter()
        .filter(|(seen, _)| seen == label)
        .map(|(_, value)| value.clone())
        .collect()
}

// ---------------------------------------------------------------------------------------------
// A database-per-tenant application that never connects: scopes, connection names and the
// in-memory `TenantStore` only.
// ---------------------------------------------------------------------------------------------

/// A job with no `TenantAware` middleware, as framework-built jobs are.
#[derive(laravel::queue::Queueable)]
struct Observe {
    label: String,
}

#[job(name = "review2.observe")]
impl Observe {
    async fn handle(self) -> laravel::Result<()> {
        OBSERVED
            .lock()
            .unwrap()
            .push((self.label.clone(), where_am_i()));
        OBSERVED
            .lock()
            .unwrap()
            .push((format!("{}:helper", self.label), helper_outcome()));
        Ok(())
    }
}

/// What a tenant-scoped helper returns here: the key, or the error's name.
fn helper_outcome() -> String {
    match tenancy::require_key() {
        Ok(key) => format!("key {key}"),
        Err(error) => match error.downcast_ref::<TenancyError>() {
            Some(TenancyError::ScopeConnectionMismatch { .. }) => "ScopeConnectionMismatch".into(),
            Some(TenancyError::NoTenant) => "NoTenant".into(),
            _ => format!("other error: {error}"),
        },
    }
}

/// Safe for R2-1: either the job runs on the tenant's connection, or tenant-scoped helpers fail
/// closed instead of reading the central database with the tenant's key.
fn assert_inline_run_is_safe(label: &str) {
    let seen = observed(label);
    let helper = observed(&format!("{label}:helper"));
    let on_tenant_connection = seen == ["key=Some(\"acme\") connection=tenant_acme"];
    let fails_closed = helper == ["ScopeConnectionMismatch"];
    assert!(
        on_tenant_connection || fails_closed,
        "the inline run saw {seen:?} and the helper returned {helper:?}"
    );
}

/// A job that follows the package's instructions.
#[derive(laravel::queue::Queueable)]
struct ObserveAsTenant {
    tenant: JobTenant,
    label: String,
}

#[job(name = "review2.observe_as_tenant")]
impl ObserveAsTenant {
    fn middleware(&self) -> TenantAware<Finder> {
        TenantAware::new(&self.tenant, teams())
    }

    async fn handle(self) -> laravel::Result<()> {
        OBSERVED.lock().unwrap().push((self.label, where_am_i()));
        Ok(())
    }
}

#[derive(laravel::event::Event, laravel::queue::Queueable)]
pub struct Pinged {
    pub label: String,
}

#[listener(queued, name = "review2.on_pinged")]
async fn on_pinged(event: Event<Pinged>) -> laravel::Result<()> {
    OBSERVED
        .lock()
        .unwrap()
        .push((event.label.clone(), where_am_i()));
    OBSERVED
        .lock()
        .unwrap()
        .push((format!("{}:helper", event.label), helper_outcome()));
    Ok(())
}

fn scope_builder() -> laravel::foundation::ApplicationBuilder {
    database_builder(&unreachable_url(), |config| {
        config.central_domains = vec!["example.test".into()];
    })
    .with_events(|events, _config| {
        events.listen(on_pinged);
    })
    .with_routing(|routing, _config| {
        routing.routes(|route: &mut Router| {
            route
                .middleware(PreventAccessFromCentralDomains)
                .group(|route| {
                    route.get("/tenant-only", || async { "tenant only" });
                });
        });
    })
}

/// The scope application with the package's `TenantStore` as the default cache store, and jobs
/// run inline by the `sync` queue connection.
fn scope_app() -> Application {
    scope_builder()
        .with_config(|config, _env| {
            config.cache.add_store(
                "tenant",
                StoreConfig::custom(TenantStore::<laravel::cache::MemoryStore>::MEMORY_DRIVER),
            );
            config.cache.default = "tenant".into();
            config.queue.default = "sync".into();
            // A tenant called `central` attacks the cache segments below; the key is reserved
            // by default, which an application can undo.
            config
                .section_mut::<laravel_rust_tenancy::TenancyConfig>()
                .reserved_keys
                .clear();
        })
        .create()
}

/// The scope application with the framework's default cache store.
fn default_cache_app() -> Application {
    scope_builder().create()
}

// ---------------------------------------------------------------------------------------------
// R2-1 (high): a job run inline keeps the tenant key but loses the tenant's connection.
// ---------------------------------------------------------------------------------------------

#[laravel::test(app = scope_app)]
async fn r2_1_a_job_run_inline_inside_a_tenant_scope_keeps_the_tenants_connection(
    _app: Application,
) {
    tenancy::run(&team("acme"), async {
        laravel::queue::dispatch_sync(Observe {
            label: "r2_1".into(),
        })
        .await
    })
    .await
    .unwrap()
    .unwrap();

    // Safe: the job sees the tenant and its connection, or tenant-scoped helpers fail closed.
    assert_inline_run_is_safe("r2_1");
}

#[laravel::test(app = scope_app)]
async fn r2_1_a_queued_listener_run_inline_keeps_the_tenants_connection(_app: Application) {
    tenancy::run(&team("acme"), async {
        laravel::event::dispatch(Pinged {
            label: "r2_1_listener".into(),
        })
        .await
    })
    .await
    .unwrap()
    .unwrap();

    assert_inline_run_is_safe("r2_1_listener");
}

#[laravel::test(app = scope_app)]
async fn sound_a_tenant_aware_job_run_inline_uses_the_tenants_connection(_app: Application) {
    tenancy::run(&team("acme"), async {
        laravel::queue::dispatch_sync(ObserveAsTenant {
            tenant: JobTenant::require()?,
            label: "sound_inline".into(),
        })
        .await
    })
    .await
    .unwrap()
    .unwrap();

    assert_eq!(
        observed("sound_inline"),
        ["key=Some(\"acme\") connection=tenant_acme"]
    );
}

// ---------------------------------------------------------------------------------------------
// R2-1 and R2-2 with real databases: the central database and one tenant database each hold a
// `notes` table with different rows.
// ---------------------------------------------------------------------------------------------

#[model]
pub struct Note {
    pub id: i64,
    pub body: String,
}

tenant_model!(Note);

static NOTES_READ: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

/// Loads a tenant's note the way the package documents: a `TenantRef`, loaded in `handle`.
#[derive(laravel::queue::Queueable)]
struct ReadNote {
    label: String,
    note: TenantRef<Note>,
}

#[job(name = "review2.read_note")]
impl ReadNote {
    async fn handle(self) -> laravel::Result<()> {
        let note = self.note.load().await?;
        NOTES_READ.lock().unwrap().push((self.label, note.body));
        Ok(())
    }
}

fn central_database(test: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("r2c_{test}")))
}

/// A tenant key that is also a valid host label.
fn host_key(label: &str) -> String {
    format!("r2{label}{}", std::process::id())
}

fn notes_app_for(test: &'static str) -> Application {
    let url = url_or_unreachable();
    database_builder_on(
        &url,
        &with_database_name(&url, &central_database(test)),
        |config| {
            config.central_domains = vec!["example.test".into()];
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
                    // The body is produced as it is sent, and queries as it goes.
                    // Wrapped as the package documents, so the body runs as the tenant.
                    route.get("/export", || async {
                        Streamed::new(tenancy::stream(stream! {
                            match Note::query().get().await {
                                Ok(notes) => {
                                    for note in notes {
                                        yield note.body;
                                    }
                                }
                                Err(error) => yield format!("error: {error}"),
                            }
                        }))
                    });
                    // The cursor is started in the handler, inside the tenant scope.
                    route.get("/cursor", || async {
                        Streamed::new(Note::query().cursor().map(|note| {
                            note.map_or_else(|error| format!("error: {error}"), |note| note.body)
                        }))
                    });
                    // The same cursor, wrapped so that it's polled inside the scope.
                    route.get("/cursor-wrapped", || async {
                        Streamed::new(tenancy::stream(Note::query().cursor().map(|note| {
                            note.map_or_else(|error| format!("error: {error}"), |note| note.body)
                        })))
                    });
                });
        });
    })
    .create()
}

/// Run `body` with a central `notes` table holding `central secret` and a tenant database whose
/// `notes` table holds `tenant note`.
async fn with_notes<F, Fut>(test: &'static str, label: &'static str, body: F)
where
    F: FnOnce(Team) -> Fut,
    Fut: Future<Output = ()>,
{
    let Some(url) = database_url(test) else {
        return;
    };
    with_database(&url, &central_database(test), async {
        execute("CREATE TABLE notes (id BIGINT PRIMARY KEY, body TEXT NOT NULL)").await;
        execute("INSERT INTO notes VALUES (1, 'central secret')").await;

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

fn inline_notes_app() -> Application {
    notes_app_for("inline")
}

#[laravel::test(app = inline_notes_app)]
async fn r2_1_a_tenant_ref_loaded_in_an_inline_job_reads_the_tenants_row(_app: Application) {
    with_notes("inline", "i", |team| async move {
        let dispatched = Box::pin(tenancy::run(&team, async {
            laravel::queue::dispatch_sync(ReadNote {
                label: "r2_1_ref".into(),
                note: TenantRef::from_key(1),
            })
            .await
        }))
        .await
        .unwrap();

        let read: Vec<String> = NOTES_READ
            .lock()
            .unwrap()
            .iter()
            .filter(|(label, _)| label == "r2_1_ref")
            .map(|(_, body)| body.clone())
            .collect();
        // Safe: the tenant's row, or an error. Never the central database's row.
        let failed_closed = dispatched.as_ref().is_err_and(|error| {
            matches!(
                error.downcast_ref(),
                Some(TenancyError::ScopeConnectionMismatch { .. })
            )
        });
        assert!(
            read == ["tenant note"] || (read.is_empty() && failed_closed),
            "`TenantRef::load` read {read:?}; dispatch returned {dispatched:?}"
        );
    })
    .await;
}

fn stream_notes_app() -> Application {
    notes_app_for("stream")
}

#[laravel::test(app = stream_notes_app)]
async fn r2_2_a_streamed_response_body_queries_the_tenants_database(app: Application) {
    with_notes("stream", "s", |team| async move {
        let response = app
            .get(format!("http://{}.example.test/export", team.0))
            .await;
        let body = response.text();

        // Safe: the tenant's rows, or an error. Today: the central database's rows are sent to
        // the tenant's client.
        assert!(
            !body.contains("central secret"),
            "the tenant's streamed export contained the central database's rows: {body:?}"
        );
        assert_eq!(body, "tenant note");
    })
    .await;
}

fn cursor_notes_app() -> Application {
    notes_app_for("cursor")
}

#[laravel::test(app = cursor_notes_app)]
async fn sound_a_cursor_started_in_the_handler_fails_closed_unless_wrapped(app: Application) {
    with_notes("cursor", "c", |team| async move {
        let response = app
            .get(format!("http://{}.example.test/cursor", team.0))
            .await;

        // The cursor resolved the tenant's connection when the handler built it, but its query
        // runs when the body is polled, after the scope has ended. Since REVIEW-3 R3-5, a query on
        // a tenant connection outside that tenant's scope is refused: it fails closed, and never
        // reads the central database. (Before R3-5 this read the tenant's rows.)
        let body = response.text();
        assert!(
            body.contains("ran outside that tenant's scope"),
            "the unwrapped cursor sent {body:?}"
        );
        assert!(!body.contains("central secret"));

        // Wrapped in `tenancy::stream`, it's polled inside the scope and streams the tenant's rows.
        let wrapped = app
            .get(format!("http://{}.example.test/cursor-wrapped", team.0))
            .await;
        assert_eq!(wrapped.text(), "tenant note");
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// R2-6 (medium): `TenantStore` falls back to the central segment where the tenant key is lost.
// ---------------------------------------------------------------------------------------------

#[laravel::test(app = scope_app)]
async fn r2_6_a_framework_task_inside_a_tenant_scope_does_not_share_its_cache_with_other_tenants(
    _app: Application,
) {
    let store = laravel::cache::manager().default_store().unwrap();

    let writer = store.clone();
    let written = tenancy::run(&team("acme"), async move {
        laravel::task::spawn(
            async move { writer.put("report", "acme's report", 1.minutes()).await },
        )
        .await
        .unwrap()
    })
    .await
    .unwrap();
    // The write in a task that lost the tenant is refused rather than put in the central segment.
    assert!(
        written.as_ref().is_err_and(|error| matches!(
            error.downcast_ref(),
            Some(TenancyError::TenantConnectionWithoutTenant { .. })
        )),
        "the write returned {written:?}"
    );

    let reader = store.clone();
    let read = tenancy::run(&team("globex"), async move {
        laravel::task::spawn(async move { reader.get::<String>("report").await })
            .await
            .unwrap()
    })
    .await
    .unwrap();

    // Safe: nothing, or an error like `TenantConnectionWithoutTenant`. Today: acme's value.
    assert!(
        !matches!(&read, Ok(Some(value)) if value == "acme's report"),
        "globex read acme's cache entry: {read:?}"
    );
}

// ---------------------------------------------------------------------------------------------
// Incomplete fixes from REVIEW.md.
// ---------------------------------------------------------------------------------------------

#[laravel::test(app = default_cache_app)]
async fn f6_incomplete_the_default_cache_store_keeps_framework_keys_apart(_app: Application) {
    // The key Laravel's password broker uses for user 1 (`auth/passwords.rs:291`).
    const KEY: &str = "password_reset:web:1";
    let store = laravel::cache::manager().default_store().unwrap();

    let writer = store.clone();
    tenancy::run(&team("acme"), async move {
        writer.put(KEY, "acme's token", 1.minutes()).await
    })
    .await
    .unwrap()
    .unwrap();
    let reader = store.clone();
    let read = tenancy::run(
        &team("globex"),
        async move { reader.get::<String>(KEY).await },
    )
    .await
    .unwrap()
    .unwrap();

    // An application that adds the provider and changes nothing else no longer boots (see the
    // boot tests below); this one, like every database-mode test app, makes its default store a
    // `tenancy-memory` store, so framework keys are kept apart.
    assert_eq!(
        read, None,
        "globex read acme's password reset entry from the default store"
    );
}

/// A database-per-tenant app whose default cache store is `default`, after `configure`.
fn cache_boot_app(
    default: &'static str,
    configure: impl FnOnce(&mut TenancyConfig) + 'static,
) -> Application {
    database_builder(&unreachable_url(), configure)
        .with_config(move |config, _env| {
            config
                .cache
                .add_store("mine", StoreConfig::custom("my-tenant-store"))
                .add_store("both", StoreConfig::failover(["tenant", "discard"]))
                .add_store("mixed", StoreConfig::failover(["tenant", "memory"]));
            config.cache.default = default.into();
        })
        .with_services(|app| {
            app.cache()
                .extend("my-tenant-store", |_app, _definition| async {
                    Ok(laravel_rust_tenancy::cache::TenantStore::new(
                        laravel::cache::MemoryStore::default(),
                    ))
                });
        })
        .create()
}

#[laravel::test]
async fn f6_database_mode_refuses_to_boot_with_a_shared_default_cache_store() {
    for store in ["memory", "mixed", "mine"] {
        let error = cache_boot_app(store, |_| {}).boot().await.unwrap_err();
        assert!(
            matches!(
                error.downcast_ref(),
                Some(TenancyError::SharedDefaultCacheStore { store: name }) if name == store
            ),
            "{store}: {error}"
        );
    }
}

#[laravel::test]
async fn f6_database_mode_boots_with_a_tenant_scoped_or_opted_out_default_cache_store() {
    cache_boot_app("tenant", |_| {}).boot().await.unwrap();
    cache_boot_app("both", |_| {}).boot().await.unwrap();
    cache_boot_app("discard", |_| {}).boot().await.unwrap();
    cache_boot_app("mine", |config| {
        config.tenant_cache_drivers = vec!["my-tenant-store".into()];
    })
    .boot()
    .await
    .unwrap();
    cache_boot_app("memory", |config| config.allow_shared_default_cache = true)
        .boot()
        .await
        .unwrap();
}

fn single_scope_app() -> Application {
    database_builder(&unreachable_url(), |config| {
        config.mode = Mode::SingleDatabase;
    })
    .create()
}

#[laravel::test(app = single_scope_app)]
#[ignore = "REVIEW-2 F13 incomplete: in single-database mode a job built in a spawned task is still recorded as central"]
async fn f13_incomplete_a_job_built_in_a_spawned_task_is_not_central_in_single_database_mode(
    _app: Application,
) {
    let recorded = tenancy::run(&team("acme"), async {
        laravel::task::spawn(async { JobTenant::current().map(|tenant| tenant.key().cloned()) })
            .await
            .unwrap()
    })
    .await
    .unwrap();

    // Safe: an error, as in database-per-tenant mode, or the tenant. Today: `Ok(None)`, a
    // central job.
    assert!(
        !matches!(recorded, Ok(None)),
        "a job built inside tenant acme's spawned task was recorded as central"
    );
}

// ---------------------------------------------------------------------------------------------
// R2-7 (low) and R2-8 (low): middleware that fails open.
// ---------------------------------------------------------------------------------------------

fn session_routes(route: &mut Router) {
    route.get("/login", |session: Session| async move {
        session.put("user_id", format!("admin of {:?}", tenancy::current_key()));
        "signed in"
    });
    route.get("/whoami", |session: Session| async move {
        session
            .get::<String>("user_id")
            .unwrap_or_else(|| "guest".into())
    });
}

fn session_app(routes: fn(&mut Router)) -> Application {
    Application::configure()
        .with_config(|config, _env| support::tenant_cache_store(config))
        .replace_env(Env::from_iter([
            ("APP_ENV", "testing"),
            ("APP_KEY", TEST_APP_KEY),
        ]))
        .with_providers(|providers| {
            providers.add(TenancyServiceProvider);
        })
        .with_config(|config, _env| {
            let tenancy = config.section_mut::<TenancyConfig>();
            tenancy.mode = Mode::SingleDatabase;
            tenancy.central_domains = vec!["example.test".into()];
        })
        .with_routing(move |routing, _config| {
            routing.web(routes);
        })
        .create()
}

fn misordered_session_app() -> Application {
    session_app(|route| {
        // The wrong order: the session is checked before the tenant is known.
        route
            .middleware(BindSessionToTenant)
            .middleware(InitializeTenancy::new(SubdomainResolver::new(), teams()))
            .group(session_routes);
    })
}

#[laravel::test(app = misordered_session_app)]
async fn r2_7_bind_session_to_tenant_in_the_wrong_order_does_not_pass_requests_unchecked(
    app: Application,
) {
    // The misordered binding fails every request with a 500 naming the misconfiguration.
    let login = app.get("http://acme.example.test/login").await;
    login.assert_status(500);

    let replay = app
        .get("http://globex.example.test/whoami")
        .with_cookies_from(&login)
        .await;
    replay.assert_status(500);

    // Safe: a 500 that names the misconfiguration, or a 403.
    assert!(
        !replay.text().contains("admin of"),
        "acme's session was accepted on globex: {:?}",
        replay.text()
    );
}

fn ordered_session_app() -> Application {
    session_app(|route| {
        route
            .middleware(InitializeTenancy::new(SubdomainResolver::new(), teams()))
            .middleware(BindSessionToTenant)
            .group(session_routes);
        route
            .prefix("/central")
            .middleware(EnsureCentral)
            .middleware(BindSessionToTenant)
            .group(session_routes);
    })
}

#[laravel::test(app = ordered_session_app)]
async fn sound_a_session_does_not_cross_between_the_central_domain_and_a_tenant(app: Application) {
    // Started centrally, replayed on a tenant.
    let central = app.get("http://example.test/central/login").await;
    central.assert_status(200);
    app.get("http://acme.example.test/whoami")
        .with_cookies_from(&central)
        .await
        .assert_status(403);

    // Started on a tenant, replayed centrally.
    let tenant = app.get("http://acme.example.test/login").await;
    tenant.assert_status(200);
    app.get("http://example.test/central/whoami")
        .with_cookies_from(&tenant)
        .await
        .assert_status(403);

    // A session still works where it started.
    let own = app.get("http://globex.example.test/login").await;
    app.get("http://globex.example.test/whoami")
        .with_cookies_from(&own)
        .await
        .assert_status(200)
        .assert_see("globex");
}

#[laravel::test(app = scope_app)]
async fn r2_8_prevent_access_from_central_domains_refuses_the_central_host_with_a_trailing_dot(
    app: Application,
) {
    // The guard works for the plain host, in any case and with a port.
    for host in ["example.test", "EXAMPLE.test", "example.test:8080"] {
        app.get("/tenant-only")
            .header("host", host)
            .await
            .assert_status(404);
    }

    // `example.test.` is the same host in DNS. Safe: 404.
    let response = app
        .get("/tenant-only")
        .header("host", "example.test.")
        .await;
    response.assert_status(404);
    assert!(
        !response.text().contains("tenant only"),
        "the central host with a trailing dot reached a tenant-only route"
    );
}

#[test]
fn sound_the_subdomain_resolver_ignores_host_tricks() {
    let resolver = SubdomainResolver::with_central_domains(["example.com"]);
    let key = |host: &str| resolver.key_for_host(host, &[]);

    assert_eq!(key("ACME.Example.COM").as_deref(), Some("acme"));
    // A trailing dot is the same host in DNS (item 6, R2-8: one normalisation everywhere).
    assert_eq!(key("acme.example.com.").as_deref(), Some("acme"));
    // A lookalike suffix, a host that only contains the central domain, nested subdomains and an
    // empty label resolve no tenant.
    for host in [
        "acmeexample.com",
        "acme.notexample.com",
        "acme.example.com.evil.com",
        "example.com.evil.com",
        "a.b.example.com",
        ".example.com",
        "acme.example.com..",
        "example.com",
    ] {
        assert_eq!(key(host), None, "{host}");
    }
    // A punycode label is a key of its own, never another tenant's.
    assert_eq!(
        key("xn--acm-dma.example.com").as_deref(),
        Some("xn--acm-dma")
    );
}

#[test]
fn sound_keys_reject_unicode_length_and_case_tricks() {
    for key in [
        "",
        "ａｃｍｅ",
        "acme\u{301}",
        "acme\0",
        "acme.evil",
        "acme:x",
        "acme/x",
        "acme x",
        "acme\"",
        &"a".repeat(65),
        // Lowercase only: an uppercase key is rejected, not folded.
        "Acme",
        "ACME",
        "acmE",
    ] {
        assert!(TenantKey::parse(key).is_err(), "{key:?} was accepted");
    }

    // The longest key doesn't fit after the prefix, and is refused rather than truncated into
    // another tenant's database name.
    let config = TenancyConfig::default();
    let error = config
        .database_name(&TenantKey::parse("a".repeat(64)).unwrap())
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref(),
        Some(TenancyError::DatabaseNameTooLong { .. })
    ));
}

// ---------------------------------------------------------------------------------------------
// `TenantStore`, attacked directly.
// ---------------------------------------------------------------------------------------------

#[laravel::test(app = scope_app)]
async fn sound_tenant_store_segments_cannot_collide_or_share_locks(_app: Application) {
    let store = laravel::cache::manager().default_store().unwrap();
    let put = |tenant: Option<&'static str>, key: &'static str, value: &'static str| {
        let store = store.clone();
        async move {
            match tenant {
                Some(tenant) => tenancy::run(&team(tenant), store.put(key, value, 1.minutes()))
                    .await
                    .unwrap()
                    .unwrap(),
                None => store.put(key, value, 1.minutes()).await.unwrap(),
            }
        }
    };
    let get = |tenant: Option<&'static str>, key: &'static str| {
        let store = store.clone();
        async move {
            match tenant {
                Some(tenant) => tenancy::run(&team(tenant), store.get::<String>(key))
                    .await
                    .unwrap()
                    .unwrap(),
                None => store.get::<String>(key).await.unwrap(),
            }
        }
    };

    // A tenant called `central`, central code, and keys that spell another segment.
    put(Some("central"), "k", "tenant central").await;
    put(None, "k", "the central application").await;
    put(None, "tenant:acme:k", "central, spelling acme's segment").await;
    put(Some("acme"), "k", "acme").await;
    put(
        Some("tenant"),
        "acme:k",
        "tenant `tenant`, spelling acme's key",
    )
    .await;

    assert_eq!(
        get(Some("central"), "k").await.as_deref(),
        Some("tenant central")
    );
    assert_eq!(
        get(None, "k").await.as_deref(),
        Some("the central application")
    );
    assert_eq!(get(Some("acme"), "k").await.as_deref(), Some("acme"));
    assert_eq!(get(Some("globex"), "k").await, None);

    // Two tenants hold the same lock name, and one can't release the other's with its owner.
    let lock = store.lock("import", 1.minutes());
    let owner = lock.owner().to_owned();
    assert!(
        tenancy::run(&team("acme"), lock.acquire())
            .await
            .unwrap()
            .unwrap()
    );
    let theirs = store.lock("import", 1.minutes());
    assert!(
        tenancy::run(&team("globex"), theirs.acquire())
            .await
            .unwrap()
            .unwrap()
    );
    tenancy::run(&team("globex"), theirs.release())
        .await
        .unwrap()
        .unwrap();
    let stolen = store.restore_lock("import", &owner);
    assert!(
        !tenancy::run(&team("globex"), stolen.release())
            .await
            .unwrap()
            .unwrap()
    );
    let again = store.lock("import", 1.minutes());
    assert!(
        !tenancy::run(&team("acme"), again.acquire())
            .await
            .unwrap()
            .unwrap(),
        "acme's lock was released from globex"
    );

    // A tenant can't flush everyone.
    let flush = store.clone();
    let error = tenancy::run(&team("globex"), async move { flush.flush().await })
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(error.downcast_ref(), Some(&TenancyError::TenantFlush));
    assert_eq!(get(Some("acme"), "k").await.as_deref(), Some("acme"));
}

// ---------------------------------------------------------------------------------------------
// Single-database mode: the write guard and `for_tenant()`.
// ---------------------------------------------------------------------------------------------

#[model(hooks)]
pub struct Post {
    pub id: i64,
    pub tenant_id: String,
    pub slug: String,
    pub title: String,
}

belongs_to_tenant!(Post, tenant_id);

const A: &str = "tenant_a";
const B: &str = "tenant_b";

fn shared_database(test: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("r2_{test}")))
}

fn single_app_for(test: &'static str) -> Application {
    let url = url_or_unreachable();
    database_builder_on(
        &url,
        &with_database_name(&url, &shared_database(test)),
        |config| {
            config.mode = Mode::SingleDatabase;
        },
    )
    .create()
}

/// Posts 1 (tenant A, `A secret`) and 2 (tenant B, `B public`), both slug `hello`.
async fn with_posts<Fut: Future<Output = ()>>(test: &'static str, body: Fut) {
    let Some(url) = database_url(test) else {
        return;
    };
    with_database(&url, &shared_database(test), async {
        execute(
            "CREATE TABLE posts (id BIGSERIAL PRIMARY KEY, tenant_id TEXT NOT NULL, \
             slug TEXT NOT NULL, title TEXT NOT NULL)",
        )
        .await;
        execute(
            "INSERT INTO posts (tenant_id, slug, title) VALUES \
             ('tenant_a', 'hello', 'A secret'), ('tenant_b', 'hello', 'B public')",
        )
        .await;
        Box::pin(body).await;
    })
    .await;
}

/// Every post as `id:tenant:slug:title`, read with no tenant filter.
async fn posts() -> Vec<String> {
    laravel::db::default_connection()
        .unwrap()
        .query(support::q(
            "SELECT id, tenant_id, slug, title FROM posts ORDER BY id",
        ))
        .select()
        .await
        .unwrap()
        .iter()
        .map(|row| {
            format!(
                "{}:{}:{}:{}",
                row.try_get::<i64>("id").unwrap(),
                row.try_get::<String>("tenant_id").unwrap(),
                row.try_get::<String>("slug").unwrap(),
                row.try_get::<String>("title").unwrap()
            )
        })
        .collect()
}

/// Whether the write guard refused the write.
fn is_refused<T>(result: &laravel::Result<T>) -> bool {
    result.as_ref().err().is_some_and(|error| {
        matches!(
            error.downcast_ref(),
            Some(TenancyError::UncheckedTenantWrite { .. })
        )
    })
}

fn outcome<T: std::fmt::Debug>(result: &laravel::Result<T>) -> String {
    match result {
        Ok(value) => format!("Ok({value:?})"),
        Err(error) => format!("Err({error})"),
    }
}

fn insert_id_app() -> Application {
    single_app_for("insid")
}

#[laravel::test(app = insert_id_app)]
async fn r2_3_the_write_guard_refuses_an_insert_get_id_for_another_tenant(_app: Application) {
    with_posts("insid", async {
        let result = Box::pin(tenancy::run(&team(B), async {
            laravel::db::table("posts")
                .insert_get_id(
                    values! { tenant_id: A, slug: "planted", title: "written by B" },
                    "id",
                )
                .await
        }))
        .await
        .unwrap();

        // Safe: refused like `insert`, whose values the guard can't check either. Today: the
        // statement ends in `returning "id"`, which the guard takes for a model create.
        assert!(
            is_refused(&result),
            "tenant B's unchecked insert returned {}; rows: {:?}",
            outcome(&result),
            posts().await
        );
    })
    .await;
}

fn alias_app() -> Application {
    single_app_for("alias")
}

#[laravel::test(app = alias_app)]
async fn r2_3_the_write_guard_refuses_an_aliased_update_that_sets_the_tenant_column(
    _app: Application,
) {
    with_posts("alias", async {
        let result = Box::pin(tenancy::run(&team(B), async {
            laravel::db::table("posts as p")
                .filter(col("p.tenant_id").eq(B))
                .update(values! { tenant_id: A, slug: "moved" })
                .await
        }))
        .await
        .unwrap();

        // Safe: refused, as the same update without the alias is (REVIEW.md F3). Today: B's
        // post becomes A's.
        assert!(
            is_refused(&result),
            "tenant B's update of the tenant column returned {}; rows: {:?}",
            outcome(&result),
            posts().await
        );
    })
    .await;
}

fn raw_app() -> Application {
    single_app_for("raw")
}

#[laravel::test(app = raw_app)]
async fn r2_3_the_write_guard_refuses_raw_sql_that_sets_the_tenant_column(_app: Application) {
    with_posts("raw", async {
        let result = Box::pin(tenancy::run(&team(B), async {
            laravel::db::default_connection()?
                .query(support::q(
                    "UPDATE posts SET tenant_id = $1 WHERE tenant_id = $2",
                ))
                .bind(A)
                .bind(B)
                .statement()
                .await
                .map(|_| ())
        }))
        .await
        .unwrap();

        assert!(
            is_refused(&result),
            "raw SQL that sets the tenant column returned {}; rows: {:?}",
            outcome(&result),
            posts().await
        );
    })
    .await;
}

fn truncate_app() -> Application {
    single_app_for("trunc")
}

#[laravel::test(app = truncate_app)]
async fn r2_4_truncating_a_tenant_scoped_query_leaves_other_tenants_rows(_app: Application) {
    with_posts("trunc", async {
        let result = Box::pin(tenancy::run(&team(B), async {
            Post::for_tenant()?.truncate().await
        }))
        .await
        .unwrap();

        // Safe: refused, or only B's rows removed. Today: `truncate` ignores the query's
        // filter, and the guard doesn't look at it, so A's rows are gone too.
        let left = posts().await;
        assert!(
            left.iter().any(|post| post.contains(":tenant_a:")),
            "tenant B's scoped truncate returned {} and left {left:?}",
            outcome(&result)
        );
    })
    .await;
}

fn truncate_layers_app() -> Application {
    single_app_for("trunc2")
}

/// Since `laravel-rust` 0.1.5 the framework refuses a `truncate` that chooses rows
/// (laravel/rust-framework#423), so R2-4's scoped `truncate` stops there, before the package's
/// guard sees it. The guard stays as the second layer: an unfiltered `truncate` passes the
/// framework, and the guard refuses it.
#[laravel::test(app = truncate_layers_app)]
async fn r2_4_the_guard_still_refuses_a_truncate_the_framework_allows(_app: Application) {
    with_posts("trunc2", async {
        let filtered = Box::pin(tenancy::run(&team(B), async {
            Post::for_tenant()?.truncate().await
        }))
        .await
        .unwrap();
        assert!(
            outcome(&filtered).contains("`truncate` deletes every row"),
            "a filtered truncate wasn't refused by the framework: {}",
            outcome(&filtered)
        );

        let unfiltered = Box::pin(tenancy::run(&team(B), async {
            laravel::db::table("posts").truncate().await
        }))
        .await
        .unwrap();
        assert!(
            is_refused(&unfiltered),
            "an unfiltered truncate in tenant B's scope returned {}",
            outcome(&unfiltered)
        );

        let left = posts().await;
        assert_eq!(left.len(), 2, "rows were removed: {left:?}");
    })
    .await;
}

fn multiline_app() -> Application {
    single_app_for("multi")
}

#[laravel::test(app = multiline_app)]
async fn r2_5_the_write_guard_allows_a_tenants_update_of_its_own_rows(_app: Application) {
    with_posts("multi", async {
        // Whitespace is normalised: a multi-line statement with the tenant's own literal
        // predicate is recognised as scoped.
        let literal = Box::pin(tenancy::run(&team(B), async {
            laravel::db::default_connection()?
                .query(support::q(
                    "update \"posts\" set \"title\" = $1\n\
                     where \"tenant_id\" = 'tenant_b'\n   and \"slug\" = $2",
                ))
                .bind("B edits its own post")
                .bind("hello")
                .statement()
                .await
                .map(|_| ())
        }))
        .await
        .unwrap();
        assert!(
            literal.is_ok(),
            "a tenant's scoped update was refused: {}",
            outcome(&literal)
        );

        // The builder's scoped mass update is allowed too.
        let scoped = Box::pin(tenancy::run(&team(B), async {
            Post::for_tenant()?
                .filter(Post::slug.eq("hello"))
                .update()
                .title("B again")
                .await
        }))
        .await
        .unwrap();
        assert!(
            scoped.is_ok(),
            "`for_tenant()` mass update was refused: {}",
            outcome(&scoped)
        );

        // With the tenant bound as a parameter, the guard can't see whose rows the statement
        // touches, so the allowlist refuses it. This is the trade-off of the allowlist.
        let bound = Box::pin(tenancy::run(&team(B), async {
            laravel::db::default_connection()?
                .query(support::q(
                    "update \"posts\" set \"title\" = $1\nwhere \"tenant_id\" = $2",
                ))
                .bind("unverifiable")
                .bind(B)
                .statement()
                .await
                .map(|_| ())
        }))
        .await
        .unwrap();
        assert!(
            is_refused(&bound),
            "an unverifiable update returned {}",
            outcome(&bound)
        );
    })
    .await;
}

fn or_app() -> Application {
    single_app_for("or")
}

#[laravel::test(app = or_app)]
async fn sound_or_conditions_cannot_widen_a_tenant_scoped_query(_app: Application) {
    with_posts("or", async {
        Box::pin(tenancy::run(&team(B), async {
            // An `or` that matches every row stays inside the tenant filter.
            let everything = || Post::slug.eq("no such slug") | Post::title.like("%");
            let found = Post::for_tenant()?.filter(everything()).get().await?;
            assert_eq!(
                found
                    .iter()
                    .map(|post| post.tenant_id.as_str())
                    .collect::<Vec<_>>(),
                [B]
            );
            assert_eq!(Post::for_tenant()?.filter(everything()).count().await?, 1);

            // The scoped helper groups its condition too: it creates B's own row rather than
            // returning A's post 1.
            let post = Post::first_or_create_for_tenant(
                Post::slug.eq("no such slug") | Post::id.eq(1),
                Post::create().slug("mine").title("B's new post"),
            )?
            .await?;
            assert_eq!(post.tenant_id, B);
            assert_ne!(post.id, 1);

            // A scoped delete with the same condition removes only B's rows.
            Post::for_tenant()?.filter(everything()).delete().await?;
            Ok::<_, laravel::Error>(())
        }))
        .await
        .unwrap()
        .unwrap();

        assert_eq!(posts().await, ["1:tenant_a:hello:A secret"]);
    })
    .await;
}
