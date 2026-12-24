//! The language (`lang::locale`) belongs to the tenant scope it's set in: a scope starts in the
//! language it's entered with, and a change made inside ends with it, however the scope ends.
//! Requests are the exception that needs care: a language set inside a request's tenant scope is
//! the language of its response, so it still applies to what runs after the scope.
//!
//! In both modes, on the driver `TENANCY_TEST_DRIVER` selects. Scopes are entered on an
//! unreachable URL, so only the queue test needs a server.

// Tests stay async so `#[laravel::test]` runs them inside the application's context. Their
// futures hold the framework's query futures, which are large; boxing them would only add noise.
#![allow(
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::large_futures,
    missing_docs
)]

mod support;

use std::num::NonZeroUsize;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex};

use futures_util::{FutureExt as _, StreamExt as _};
use laravel::Application;
use laravel::config::database::ConnectionConfig;
use laravel::config::queue;
use laravel::console::{Console, clap, command};
use laravel::http::{Middleware, Next, Request, Response, Streamed};
use laravel::lang;
use laravel::queue::{Attempt, job};
use laravel::stream::stream;
use laravel::testing::{MakesConsoleRequests as _, MakesHttpRequests as _};
use laravel::time::ToSpan as _;
use laravel_rust_tenancy::jobs::{JobTenant, TenantAware};
use laravel_rust_tenancy::middleware::{
    EnsureCentral, InitializeTenancy, InitializeTenancyFromOrigin,
};
use laravel_rust_tenancy::resolvers::{FindWith, HeaderResolver, SubdomainResolver, find_with};
use laravel_rust_tenancy::tenant_commands::TenantCommands;
use laravel_rust_tenancy::{Mode, TenantKey, Tenants, Unresolved, tenancy};
use support::{
    PREFIX, Team, database_builder, database_url, process_key, unreachable_url, url_or_unreachable,
    with_keys,
};

type Finder = FindWith<Team, fn(TenantKey) -> std::future::Ready<laravel::Result<Option<Team>>>>;

fn teams() -> Finder {
    fn find(key: TenantKey) -> std::future::Ready<laravel::Result<Option<Team>>> {
        std::future::ready(Ok(Some(Team(key.into()))))
    }
    find_with(find as fn(_) -> _)
}

fn team(key: &str) -> Team {
    Team(key.to_owned())
}

const KEYS: [&str; 3] = ["acme", "globex", "initech"];

fn directory() -> Tenants {
    Tenants::new(teams().chunk_with(
        move |after: Option<TenantKey>, limit: NonZeroUsize| async move {
            Ok(KEYS
                .iter()
                .filter(|key| after.as_ref().is_none_or(|after| **key > after.as_str()))
                .take(limit.get())
                .map(|key| team(key))
                .collect())
        },
    ))
}

/// Prints the language it starts in, then changes it.
#[derive(clap::Parser)]
#[command(name = "locale:probe")]
struct Probe;

#[command]
impl Probe {
    async fn handle(self, console: &mut Console) -> laravel::Result<u8> {
        let key = tenancy::require_key()?;
        console.line(format!("{key} starts in {}", lang::locale()));
        lang::set_locale(format!("x-{key}"));
        console.line(format!("{key} ends in {}", lang::locale()));
        Ok(0)
    }
}

/// Sets the request's language before the rest of the stack, as a `localize` middleware does.
struct SetLocale(&'static str);

impl Middleware for SetLocale {
    async fn handle(&self, request: Request, next: Next) -> laravel::Result<Response> {
        lang::set_locale(self.0);
        Ok(next.run(request).await)
    }
}

/// Puts the language it sees once the rest of the stack has run in a header.
struct LocaleAfter;

impl Middleware for LocaleAfter {
    async fn handle(&self, request: Request, next: Next) -> laravel::Result<Response> {
        let mut response = next.run(request).await;
        response
            .headers_mut()
            .insert("x-locale-after", lang::locale().parse().unwrap());
        Ok(response)
    }
}

/// Answers in the tenant's own language, as the documentation shows: inside the tenant's scope.
struct SpeakTenantsLanguage;

impl Middleware for SpeakTenantsLanguage {
    async fn handle(&self, request: Request, next: Next) -> laravel::Result<Response> {
        lang::set_locale(format!("x-{}", tenancy::current::<Team>()?.0));
        Ok(next.run(request).await)
    }
}

/// Changes the language, then answers in it.
async fn speak_french() -> String {
    let before = lang::locale();
    lang::set_locale("fr");
    format!("{before} then {}", lang::locale())
}

async fn fail_in_french() -> laravel::Result<String> {
    lang::set_locale("fr");
    Err(laravel::Error::msg("fails on purpose"))
}

async fn panic_in_french() -> String {
    lang::set_locale("fr");
    panic!("panics on purpose")
}

/// A body that isn't wrapped with `tenancy::stream`, so it runs in the request's own context.
async fn stream_in_french() -> Streamed {
    lang::set_locale("fr");
    Streamed::new(stream! {
        yield format!("streamed in {}", lang::locale());
    })
}

/// Works as another tenant, in that tenant's language, then answers in its own.
async fn visit_another() -> laravel::Result<String> {
    tenancy::run(&team("globex"), async { lang::set_locale("de") }).await?;
    tenancy::central(async { lang::set_locale("it") }).await;
    Ok(lang::locale())
}

fn app_in(mode: Mode) -> Application {
    database_builder(&unreachable_url(), move |config| {
        config.mode = mode;
        config.central_domains = vec!["example.test".into()];
    })
    .with_services(|app| {
        app.instance(directory());
        app.instance(TenantCommands::new().add::<Probe>());
    })
    .with_errors(|errors, _| {
        errors.respond(|mut response, _error, _request| {
            response
                .headers_mut()
                .insert("x-locale-error", lang::locale().parse().unwrap());
            response
        });
    })
    .with_routing(|routing, _config| {
        routing.routes(|route| {
            let routes = |route: &mut laravel::routing::Router| {
                route.get("/speak", speak_french);
                route.get("/read", async || lang::locale());
                route.get("/fail", fail_in_french);
                route.get("/panic", panic_in_french);
                route.get("/stream", stream_in_french);
                route.get("/visit", visit_another);
            };
            let tenant = || {
                InitializeTenancy::new(HeaderResolver::new(), teams())
                    .unresolved(Unresolved::Central)
            };
            route
                .prefix("header")
                .middleware(LocaleAfter)
                .middleware(SetLocale("es"))
                .middleware(tenant())
                .group(routes);
            route
                .prefix("plain")
                .middleware(LocaleAfter)
                .middleware(tenant())
                .group(routes);
            route
                .prefix("own")
                .middleware(LocaleAfter)
                .middleware(InitializeTenancy::new(HeaderResolver::new(), teams()))
                .middleware(SpeakTenantsLanguage)
                .group(routes);
            route
                .prefix("origin")
                .middleware(LocaleAfter)
                .middleware(SetLocale("es"))
                .middleware(InitializeTenancyFromOrigin::new(
                    SubdomainResolver::new(),
                    teams(),
                ))
                .group(routes);
            route
                .prefix("central")
                .middleware(LocaleAfter)
                .middleware(SetLocale("es"))
                .middleware(EnsureCentral)
                .group(routes);
        });
    })
    .create()
}

fn database_app() -> Application {
    app_in(Mode::Database)
}

fn single_app() -> Application {
    app_in(Mode::SingleDatabase)
}

/// Each test in both modes.
macro_rules! in_both_modes {
    ($($name:ident($($arg:ident)?) $body:block)*) => {
        mod database_per_tenant {
            use super::*;
            $(#[laravel::test(app = database_app)]
            async fn $name(app: Application) { let _ = &app; $(let $arg = &app;)? $body })*
        }
        mod single_database {
            use super::*;
            $(#[laravel::test(app = single_app)]
            async fn $name(app: Application) { let _ = &app; $(let $arg = &app;)? $body })*
        }
    };
}

in_both_modes! {
    a_tenants_language_ends_with_its_scope() {
        tenancy::run(&team("acme"), async { lang::set_locale("es") }).await.unwrap();
        let globex = tenancy::run(&team("globex"), async { lang::locale() }).await.unwrap();
        assert_eq!(globex, "en", "globex was given acme's language");
        assert_eq!(lang::locale(), "en", "central code was given acme's language");
    }

    a_scope_starts_in_the_language_it_is_entered_with() {
        lang::set_locale("fr");
        let seen = tenancy::run(&team("acme"), async {
            let before = lang::locale();
            lang::set_locale("es");
            (before, lang::locale())
        })
        .await
        .unwrap();
        assert_eq!(seen, ("fr".to_owned(), "es".to_owned()));
        assert_eq!(lang::locale(), "fr");
        // Central code may still change its own.
        lang::set_locale("pt");
        assert_eq!(tenancy::run(&team("globex"), async { lang::locale() }).await.unwrap(), "pt");
    }

    an_error_a_panic_and_a_cancelled_scope_restore_it() {
        let failed: laravel::Result<()> = tenancy::run(&team("acme"), async {
            lang::set_locale("es");
            Err(laravel::Error::msg("fails on purpose"))
        })
        .await
        .unwrap();
        assert!(failed.is_err());
        assert_eq!(lang::locale(), "en");

        let panicked = AssertUnwindSafe(tenancy::run(&team("acme"), async {
            lang::set_locale("es");
            panic!("panics on purpose")
        }))
        .catch_unwind()
        .await;
        assert!(panicked.is_err());
        assert_eq!(lang::locale(), "en");

        let set = Arc::new(tokio::sync::Notify::new());
        let ready = Arc::clone(&set);
        let acme = team("acme");
        tokio::select! {
            _ = tenancy::run(&acme, async move {
                lang::set_locale("es");
                ready.notify_one();
                std::future::pending::<()>().await;
            }) => unreachable!("the scope never finishes"),
            () = set.notified() => {}
        }
        assert_eq!(lang::locale(), "en");
    }

    central_and_nested_scopes_keep_their_own() {
        let after = tenancy::run(&team("acme"), async {
            lang::set_locale("es");
            let central = tenancy::central(async {
                let before = lang::locale();
                lang::set_locale("fr");
                (before, lang::locale())
            })
            .await;
            assert_eq!(central, ("es".to_owned(), "fr".to_owned()));
            assert_eq!(lang::locale(), "es", "central work changed the tenant's language");
            let nested = tenancy::run(&team("globex"), async {
                let before = lang::locale();
                lang::set_locale("de");
                (before, lang::locale())
            })
            .await
            .unwrap();
            assert_eq!(nested, ("es".to_owned(), "de".to_owned()));
            lang::locale()
        })
        .await
        .unwrap();
        assert_eq!(after, "es", "a nested tenant changed the outer tenant's language");
        assert_eq!(lang::locale(), "en");
        tenancy::central(async { lang::set_locale("it") }).await;
        assert_eq!(lang::locale(), "en");
    }

    run_each_gives_every_tenant_a_fresh_start() {
        let tenants = laravel::resolve::<Tenants>().await.unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        tenants
            .run_each(NonZeroUsize::new(2).unwrap(), |key| {
                let seen = Arc::clone(&seen);
                async move {
                    seen.lock().unwrap().push(lang::locale());
                    lang::set_locale(format!("x-{key}"));
                    Ok(())
                }
            })
            .await
            .unwrap();
        assert_eq!(*seen.lock().unwrap(), ["en", "en", "en"]);
        assert_eq!(lang::locale(), "en");
    }

    tenants_running_at_once_each_keep_their_own() {
        let tenants = laravel::resolve::<Tenants>().await.unwrap();
        // Every tenant has set its language before any reads its own back.
        let barrier = Arc::new(tokio::sync::Barrier::new(KEYS.len()));
        let results = tenants
            .run_each_concurrent(
                NonZeroUsize::new(3).unwrap(),
                NonZeroUsize::new(3).unwrap(),
                |key| {
                    let barrier = Arc::clone(&barrier);
                    async move {
                        assert_eq!(lang::locale(), "en");
                        barrier.wait().await;
                        lang::set_locale(format!("x-{key}"));
                        barrier.wait().await;
                        assert_eq!(lang::locale(), format!("x-{key}"));
                        Ok(())
                    }
                },
            )
            .await
            .unwrap();
        assert_eq!(results.iter().filter(|(_, result)| result.is_ok()).count(), 3);
        assert_eq!(lang::locale(), "en");
    }

    tenants_run_starts_each_tenants_command_afresh(app) {
        let result = app.command("tenants:run locale:probe").await;
        result.assert_successful();
        for key in KEYS {
            result
                .assert_output_contains(&format!("{key} starts in en"))
                .assert_output_contains(&format!("{key} ends in x-{key}"));
        }
    }

    a_stream_keeps_the_language_of_the_scope_that_made_it() {
        let mut body = tenancy::run(&team("acme"), async {
            lang::set_locale("es");
            Box::pin(tenancy::stream(stream! {
                yield lang::locale();
                lang::set_locale("fr");
                yield lang::locale();
                yield lang::locale();
            }))
        })
        .await
        .unwrap();
        lang::set_locale("de");
        assert_eq!(body.next().await.as_deref(), Some("es"));
        // Polled inside another tenant's scope, it's still acme's.
        let (streamed, globex) = tenancy::run(&team("globex"), async {
            (body.next().await, lang::locale())
        })
        .await
        .unwrap();
        assert_eq!((streamed.as_deref(), globex.as_str()), (Some("fr"), "de"));
        assert_eq!(lang::locale(), "de", "the stream changed its reader's language");
        assert_eq!(body.next().await.as_deref(), Some("fr"));
    }

    a_spawned_task_runs_in_its_scopes_language() {
        let seen = tenancy::run(&team("acme"), async {
            lang::set_locale("es");
            tenancy::spawn(async { lang::locale() }).await.unwrap()
        })
        .await
        .unwrap();
        assert_eq!(seen, "es");
        assert_eq!(lang::locale(), "en");
    }

    a_requests_language_reaches_the_tenant_and_its_response(app) {
        for (path, header) in [
            ("http://example.test/header/speak", Some(("x-tenant", "acme"))),
            // No tenant, so `Unresolved::Central`.
            ("http://example.test/header/speak", None),
            ("http://api.example.test/origin/speak", Some(("origin", "http://acme.example.test"))),
            ("http://example.test/central/speak", None),
        ] {
            let mut request = app.get(path);
            if let Some((name, value)) = header {
                request = request.header(name, value);
            }
            request
                .await
                .assert_status(200)
                .assert_see("es then fr")
                .assert_header("x-locale-after", "fr");
        }
    }

    a_tenants_own_language_reaches_its_response(app) {
        for key in KEYS {
            let own = format!("x-{key}");
            for path in ["read", "visit", "fail"] {
                let language = if path == "fail" { "fr" } else { own.as_str() };
                let response = app
                    .get(format!("http://example.test/own/{path}"))
                    .header("x-tenant", key)
                    .await;
                response.assert_header("x-locale-after", language);
                if path == "fail" {
                    response.assert_header("x-locale-error", language);
                } else {
                    response.assert_see(language);
                }
            }
        }
    }

    a_request_that_changes_nothing_keeps_its_language(app) {
        app.get("http://example.test/header/read")
            .header("x-tenant", "acme")
            .await
            .assert_see("es")
            .assert_header("x-locale-after", "es");
        app.get("http://example.test/plain/read")
            .header("x-tenant", "acme")
            .await
            .assert_see("en")
            .assert_header("x-locale-after", "en");
    }

    an_error_page_is_in_the_language_the_handler_chose(app) {
        for path in ["fail", "panic"] {
            app.get(format!("http://example.test/header/{path}"))
                .header("x-tenant", "acme")
                .await
                .assert_status(500)
                .assert_header("x-locale-error", "fr")
                .assert_header("x-locale-after", "fr");
        }
    }

    a_streamed_body_is_in_the_language_the_handler_chose(app) {
        app.get("http://example.test/header/stream")
            .header("x-tenant", "acme")
            .await
            .assert_see("streamed in fr");
    }

    work_as_another_tenant_leaves_the_requests_language(app) {
        app.get("http://example.test/header/visit")
            .header("x-tenant", "acme")
            .await
            .assert_status(200)
            .assert_see("es")
            .assert_header("x-locale-after", "es");
    }
}

// Queued jobs: the worker runs each in the language it was dispatched in, in the tenant's scope.

const QUEUE_DB: &str = "queue_db";

mod queue_tables {
    laravel::queue::tables!();
}

/// What each job saw: `{label}: {tenant} {language}`.
static SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn note(label: &str) {
    let tenant = tenancy::current_key().map_or_else(|| "central".to_owned(), |_| "tenant".into());
    SEEN.lock()
        .unwrap()
        .push(format!("{label}: {tenant} {}", lang::locale()));
}

/// Outside `TenantAware`: what's left once the tenant's scope has ended.
struct AfterTenant;

impl laravel::queue::Middleware for AfterTenant {
    async fn handle(self, _attempt: &Attempt, next: laravel::queue::Next) -> laravel::Result<()> {
        let result = next.run().await;
        note("after");
        result
    }
}

#[derive(laravel::queue::Queueable)]
struct Speak {
    tenant: JobTenant,
}

#[job(name = "locale_tests.speak")]
impl Speak {
    fn middleware(&self) -> (AfterTenant, TenantAware<Finder>) {
        (AfterTenant, TenantAware::new(&self.tenant, teams()))
    }

    async fn handle(self) -> laravel::Result<()> {
        note("started");
        lang::set_locale("de");
        note("changed");
        Ok(())
    }
}

fn queue_app() -> Application {
    let url = url_or_unreachable();
    let queue_url =
        support::with_database_name(&url, &format!("{PREFIX}{}", process_key("q_locale")));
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
        .create()
}

#[laravel::test(app = queue_app)]
async fn a_queued_job_runs_in_the_language_of_its_dispatch(app: Application) {
    let Some(url) = database_url("a_queued_job_runs_in_the_language_of_its_dispatch") else {
        return;
    };
    let keys = vec![process_key("q_locale"), process_key("locale_acme")];
    with_keys(&url, keys, |teams| async move {
        laravel::db::connection(QUEUE_DB)
            .unwrap()
            .transaction(async |tx| queue_tables::migrate(tx).await)
            .await
            .unwrap();
        let acme = &teams[1];
        tenancy::run(acme, async {
            lang::set_locale("es");
            laravel::queue::dispatch(Speak {
                tenant: JobTenant::current()?,
            })
            .await
        })
        .await
        .unwrap()
        .unwrap();
        // Dispatched after the scope, so in the language central code has.
        tenancy::run(acme, async {
            laravel::queue::dispatch(Speak {
                tenant: JobTenant::current()?,
            })
            .await
        })
        .await
        .unwrap()
        .unwrap();
        app.command("queue:work database --stop-when-empty --sleep=0")
            .await
            .assert_successful();
        assert_eq!(
            *SEEN.lock().unwrap(),
            [
                "started: tenant es",
                "changed: tenant de",
                "after: central es",
                "started: tenant en",
                "changed: tenant de",
                "after: central en",
            ]
        );
    })
    .await;
}
