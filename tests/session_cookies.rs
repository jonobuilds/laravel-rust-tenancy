//! `ScopeSessionCookies`: a session cookie per tenant, with path tenancy under one host, where
//! every tenant otherwise shares one cookie. Needs no database server.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use laravel::Application;
use laravel::config::Env;
use laravel::routing::Router;
use laravel::session::Session;
use laravel::testing::MakesHttpRequests;
use laravel_rust_tenancy::middleware::{
    BindSessionToTenant, EnsureCentral, InitializeTenancy, ScopeSessionCookies,
};
use laravel_rust_tenancy::resolvers::{FindWith, PathResolver, find_with};
use laravel_rust_tenancy::{Mode, TenancyConfig, TenancyServiceProvider, TenantKey, tenancy};
use support::Team;

const TEST_APP_KEY: &str = "base64:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";

type Finder = FindWith<Team, fn(TenantKey) -> std::future::Ready<laravel::Result<Option<Team>>>>;

/// Knows `acme` and `globex` only, so `/login` and `/whoami` stay central.
fn teams() -> Finder {
    fn find(key: TenantKey) -> std::future::Ready<laravel::Result<Option<Team>>> {
        let known = ["acme", "globex"].contains(&key.as_str());
        std::future::ready(Ok(known.then(|| Team(key.into()))))
    }
    find_with(find as fn(_) -> _)
}

fn app(scoped: bool) -> Application {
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
        .with_middleware(move |middleware, _config| {
            if scoped {
                middleware.web(|web| {
                    web.prepend(ScopeSessionCookies::new(PathResolver, teams()));
                });
            }
        })
        .with_routing(|routing, _config| {
            routing.web(|route: &mut Router| {
                route
                    .middleware(InitializeTenancy::new(PathResolver, teams()))
                    .middleware(BindSessionToTenant)
                    .group(|route| {
                        route.get("/{tenant}/login", |session: Session| async move {
                            session.put("user", format!("admin of {}", tenancy::require_key()?));
                            Ok::<_, laravel::Error>("signed in")
                        });
                        route.get("/{tenant}/whoami", whoami);
                    });
                route
                    .middleware(EnsureCentral)
                    .middleware(BindSessionToTenant)
                    .group(|route| {
                        route.get("/login", |session: Session| async move {
                            session.put("user", "central admin");
                            "signed in"
                        });
                        route.get("/whoami", whoami);
                    });
                route.fallback(async || laravel::abort(404));
            });
        })
        .create()
}

async fn whoami(session: Session) -> String {
    session
        .get::<String>("user")
        .unwrap_or_else(|| "guest".into())
}

fn scoped_app() -> Application {
    app(true)
}

fn shared_app() -> Application {
    app(false)
}

const HOST: &str = "http://example.test";

fn session_cookie() -> String {
    laravel::config().session.cookie.clone()
}

#[laravel::test(app = shared_app)]
async fn without_it_one_browser_has_one_session_for_every_tenant(app: Application) {
    // The problem it solves: under one host every tenant shares one cookie, so globex sees
    // acme's session, which the binding refuses and ends...
    let acme = app.get(format!("{HOST}/acme/login")).await;
    let globex = app
        .get(format!("{HOST}/globex/login"))
        .with_cookies_from(&acme)
        .await;
    globex.assert_status(403);
    // ...signing the browser out of acme as well.
    app.get(format!("{HOST}/acme/whoami"))
        .with_cookies_from(&acme)
        .with_cookies_from(&globex)
        .await
        .assert_status(200)
        .assert_see("guest");
}

#[laravel::test(app = scoped_app)]
async fn one_browser_keeps_a_session_for_each_tenant(app: Application) {
    let acme = app.get(format!("{HOST}/acme/login")).await;
    acme.assert_status(200)
        .assert_cookie_present(&format!("{}_acme", session_cookie()))
        .assert_cookie_present("XSRF-TOKEN_acme")
        .assert_cookie_missing(&session_cookie())
        .assert_cookie_missing("XSRF-TOKEN");
    let globex = app
        .get(format!("{HOST}/globex/login"))
        .with_cookies_from(&acme)
        .await;
    globex
        .assert_status(200)
        .assert_cookie_present(&format!("{}_globex", session_cookie()));
    let central = app
        .get(format!("{HOST}/login"))
        .with_cookies_from(&acme)
        .with_cookies_from(&globex)
        .await;
    central
        .assert_status(200)
        .assert_cookie_present(&session_cookie());

    for (path, expected) in [
        ("/acme/whoami", "admin of acme"),
        ("/globex/whoami", "admin of globex"),
        ("/whoami", "central admin"),
    ] {
        app.get(format!("{HOST}{path}"))
            .with_cookies_from(&acme)
            .with_cookies_from(&globex)
            .with_cookies_from(&central)
            .await
            .assert_status(200)
            .assert_see(expected);
    }
}

#[laravel::test(app = scoped_app)]
async fn a_central_session_never_reaches_a_tenant(app: Application) {
    let central = app.get(format!("{HOST}/login")).await;
    central.assert_status(200);
    // The unscoped cookie is dropped on the tenant's routes: a guest there, not a 403.
    app.get(format!("{HOST}/acme/whoami"))
        .with_cookies_from(&central)
        .await
        .assert_status(200)
        .assert_see("guest");
    // And the central session is untouched.
    app.get(format!("{HOST}/whoami"))
        .with_cookies_from(&central)
        .await
        .assert_see("central admin");
}

#[laravel::test(app = scoped_app)]
async fn central_paths_and_unknown_tenants_keep_the_configured_names(app: Application) {
    // `/login` reads as the key `login` to `PathResolver`; no tenant has it, so it stays central.
    app.get(format!("{HOST}/login"))
        .await
        .assert_cookie_present(&session_cookie())
        .assert_cookie_missing(&format!("{}_login", session_cookie()));
    // An unknown tenant is a 404, and gets no cookie of its own.
    app.get(format!("{HOST}/initech/login"))
        .await
        .assert_status(404)
        .assert_cookie_missing(&format!("{}_initech", session_cookie()));
}

/// Laravel Rust 0.3 runs a fallback for `GET` and `HEAD` only. A `GET` for an unknown path runs
/// the `web` group, so the tenant's own cookie names apply there as on its routes; any other
/// method gets a bare `404` that starts no session and sets no cookie, scoped or not.
#[laravel::test(app = scoped_app)]
async fn fallbacks_scope_get_requests_and_other_methods_start_no_session(app: Application) {
    app.get(format!("{HOST}/acme/missing/page"))
        .await
        .assert_status(404)
        .assert_cookie_present(&format!("{}_acme", session_cookie()))
        .assert_cookie_missing(&session_cookie());
    app.post(format!("{HOST}/acme/missing/page"))
        .await
        .assert_status(404)
        .assert_header_missing("x-csrf-error")
        .assert_cookie_missing(&format!("{}_acme", session_cookie()))
        .assert_cookie_missing(&session_cookie());
}
