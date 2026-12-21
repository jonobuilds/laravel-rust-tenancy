//! Milestone 2: resolvers and middleware, through the application's HTTP stack.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(clippy::unused_async)]

use laravel::Application;
use laravel::config::Env;
use laravel::routing::Router;
use laravel::testing::MakesHttpRequests;
use laravel_rust_tenancy::middleware::{
    EnsureCentral, InitializeTenancy, PreventAccessFromCentralDomains,
};
use laravel_rust_tenancy::resolvers::{
    DomainResolver, FindWith, HeaderResolver, PathResolver, SubdomainResolver, TenantResolver,
    find_with,
};
use laravel_rust_tenancy::{
    Mode, TenancyConfig, TenancyServiceProvider, Tenant, TenantKey, Unresolved, tenancy,
};

#[derive(Clone, Debug)]
struct Team(String);

impl Tenant for Team {
    fn tenant_key(&self) -> String {
        self.0.clone()
    }
}

type Finder = FindWith<Team, fn(TenantKey) -> std::future::Ready<laravel::Result<Option<Team>>>>;

/// Knows tenants `acme` and `globex`.
fn teams() -> Finder {
    fn find(key: TenantKey) -> std::future::Ready<laravel::Result<Option<Team>>> {
        let known = matches!(key.as_str(), "acme" | "globex");
        std::future::ready(Ok(known.then(|| Team(key.into()))))
    }
    find_with(find as fn(_) -> _)
}

/// Responds with the current tenant key, or `central`.
async fn whoami() -> String {
    tenancy::current_key().unwrap_or_else(|| "central".into())
}

/// Responds with the current tenant key after yielding, so concurrent requests interleave.
async fn whoami_slowly() -> String {
    let before = tenancy::current_key();
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert_eq!(before, tenancy::current_key());
    before.unwrap_or_else(|| "central".into())
}

/// The `testing` environment, where Laravel trusts every host, with no `.env` file.
fn testing_env() -> Env {
    Env::from_iter([("APP_ENV", "testing")])
}

fn app(routes: impl FnOnce(&mut Router) + 'static) -> Application {
    app_with(|_| {}, routes)
}

fn app_with(
    configure: impl FnOnce(&mut TenancyConfig) + 'static,
    routes: impl FnOnce(&mut Router) + 'static,
) -> Application {
    Application::configure()
        .with_config(|config, _env| {
            config.cache.add_store(
                "tenant",
                laravel::config::cache::StoreConfig::custom(
                    laravel_rust_tenancy::cache::MEMORY_DRIVER,
                ),
            );
            config.cache.default = "tenant".into();
        })
        .replace_env(testing_env())
        .with_providers(|providers| {
            providers.add(TenancyServiceProvider);
        })
        .with_config(|config, _env| {
            let tenancy = config.section_mut::<TenancyConfig>();
            // These tests cover resolution, not databases.
            tenancy.mode = Mode::SingleDatabase;
            tenancy.central_domains = vec!["example.test".into()];
            configure(tenancy);
        })
        .with_routing(|routing, _config| {
            routing.routes(routes);
        })
        .create()
}

fn tenant_routes<R: TenantResolver>(resolver: R) -> impl FnOnce(&mut Router) + 'static {
    move |route: &mut Router| {
        route
            .middleware(InitializeTenancy::new(resolver, teams()))
            .group(|route| {
                route.get("/whoami", whoami);
                route.get("/slow", whoami_slowly);
                route.get("/{tenant}/whoami", whoami);
            });
    }
}

// SubdomainResolver

fn subdomain_app() -> Application {
    app(tenant_routes(SubdomainResolver::new()))
}

#[laravel::test(app = subdomain_app)]
async fn subdomain_resolves_a_known_tenant(app: Application) {
    app.get("http://acme.example.test/whoami")
        .await
        .assert_status(200)
        .assert_see("acme");
    app.get("http://GLOBEX.example.test/whoami")
        .await
        .assert_status(200)
        .assert_see("globex");
}

#[laravel::test(app = subdomain_app)]
async fn subdomain_responds_404_to_an_unknown_tenant(app: Application) {
    app.get("http://initech.example.test/whoami")
        .await
        .assert_status(404);
}

#[laravel::test(app = subdomain_app)]
async fn subdomain_responds_404_on_the_central_domain(app: Application) {
    app.get("http://example.test/whoami")
        .await
        .assert_status(404);
}

#[laravel::test(app = subdomain_app)]
async fn subdomain_responds_404_outside_the_central_domains(app: Application) {
    app.get("http://acme.other.test/whoami")
        .await
        .assert_status(404);
    app.get("http://a.acme.example.test/whoami")
        .await
        .assert_status(404);
}

fn subdomain_app_with_own_domains() -> Application {
    app(tenant_routes(SubdomainResolver::with_central_domains([
        "saas.test",
    ])))
}

#[laravel::test(app = subdomain_app_with_own_domains)]
async fn subdomain_resolver_domains_override_the_config(app: Application) {
    app.get("http://acme.saas.test/whoami")
        .await
        .assert_status(200)
        .assert_see("acme");
    app.get("http://acme.example.test/whoami")
        .await
        .assert_status(404);
}

// DomainResolver

fn domain_app() -> Application {
    app(tenant_routes(DomainResolver::new(
        |host: String| async move {
            Ok(match host.as_str() {
                "acme.com" => Some("acme".to_owned()),
                "globex.com" => Some("globex".to_owned()),
                "broken.com" => Some("../etc".to_owned()),
                _ => None,
            })
        },
    )))
}

#[laravel::test(app = domain_app)]
async fn domain_resolves_a_known_domain(app: Application) {
    app.get("http://acme.com/whoami")
        .await
        .assert_status(200)
        .assert_see("acme");
    app.get("http://GLOBEX.com/whoami")
        .await
        .assert_status(200)
        .assert_see("globex");
}

#[laravel::test(app = domain_app)]
async fn domain_responds_404_to_an_unknown_domain(app: Application) {
    app.get("http://unknown.com/whoami")
        .await
        .assert_status(404);
    app.get("http://example.test/whoami")
        .await
        .assert_status(404);
}

#[laravel::test(app = domain_app)]
async fn domain_treats_an_invalid_key_as_unresolved(app: Application) {
    app.get("http://broken.com/whoami").await.assert_status(404);
}

// HeaderResolver

fn header_app() -> Application {
    app(tenant_routes(HeaderResolver::new()))
}

#[laravel::test(app = header_app)]
async fn header_resolves_a_known_tenant(app: Application) {
    app.get("/whoami")
        .header("x-tenant", "acme")
        .await
        .assert_status(200)
        .assert_see("acme");
}

#[laravel::test(app = header_app)]
async fn header_responds_404_when_missing_unknown_or_invalid(app: Application) {
    app.get("/whoami").await.assert_status(404);
    app.get("/whoami")
        .header("x-tenant", "")
        .await
        .assert_status(404);
    app.get("/whoami")
        .header("x-tenant", "initech")
        .await
        .assert_status(404);
    app.get("/whoami")
        .header("x-tenant", "acme; drop")
        .await
        .assert_status(404);
}

fn custom_header_app() -> Application {
    app(tenant_routes(HeaderResolver::named("X-Workspace")))
}

#[laravel::test(app = custom_header_app)]
async fn header_reads_a_custom_header(app: Application) {
    app.get("/whoami")
        .header("x-workspace", "globex")
        .await
        .assert_see("globex");
    app.get("/whoami")
        .header("x-tenant", "globex")
        .await
        .assert_status(404);
}

// PathResolver

fn path_app() -> Application {
    app(tenant_routes(PathResolver))
}

#[laravel::test(app = path_app)]
async fn path_resolves_the_first_segment(app: Application) {
    app.get("/acme/whoami")
        .await
        .assert_status(200)
        .assert_see("acme");
    app.get("/globex/whoami")
        .await
        .assert_status(200)
        .assert_see("globex");
}

#[laravel::test(app = path_app)]
async fn path_responds_404_to_an_unknown_tenant(app: Application) {
    app.get("/initech/whoami").await.assert_status(404);
}

// Unresolved requests

fn central_fallback_app() -> Application {
    app_with(
        |config| config.unresolved = Unresolved::Central,
        tenant_routes(HeaderResolver::new()),
    )
}

#[laravel::test(app = central_fallback_app)]
async fn unresolved_central_in_config_continues_centrally(app: Application) {
    app.get("/whoami")
        .await
        .assert_status(200)
        .assert_see("central");
    app.get("/whoami")
        .header("x-tenant", "acme")
        .await
        .assert_see("acme");
}

fn central_override_app() -> Application {
    app(|route: &mut Router| {
        route
            .middleware(
                InitializeTenancy::new(HeaderResolver::new(), teams())
                    .unresolved(Unresolved::Central),
            )
            .group(|route| {
                route.get("/whoami", whoami);
            });
    })
}

#[laravel::test(app = central_override_app)]
async fn unresolved_override_beats_the_config(app: Application) {
    app.get("/whoami")
        .await
        .assert_status(200)
        .assert_see("central");
}

fn unconfigured_app() -> Application {
    Application::configure()
        .replace_env(testing_env())
        .with_routing(|routing, _config| {
            routing.routes(tenant_routes(HeaderResolver::new()));
        })
        .create()
}

#[laravel::test(app = unconfigured_app)]
async fn missing_provider_fails_closed(app: Application) {
    app.get("/whoami").await.assert_status(500);
}

// Concurrent requests

#[laravel::test(app = subdomain_app)]
async fn concurrent_requests_keep_their_own_tenant(app: Application) {
    let (acme, globex, central) = tokio::join!(
        app.get("http://acme.example.test/slow").into_future(),
        app.get("http://globex.example.test/slow").into_future(),
        app.get("http://initech.example.test/slow").into_future(),
    );

    acme.assert_status(200).assert_see("acme");
    globex.assert_status(200).assert_see("globex");
    central.assert_status(404);
}

// Central-domain middleware

fn domain_split_app() -> Application {
    app(|route: &mut Router| {
        route.middleware(EnsureCentral).group(|route| {
            route.get("/signup", whoami);
        });
        route
            .middleware(PreventAccessFromCentralDomains)
            .group(|route| {
                route
                    .middleware(InitializeTenancy::new(SubdomainResolver::new(), teams()))
                    .group(|route| {
                        route.get("/dashboard", whoami);
                    });
            });
    })
}

#[laravel::test(app = domain_split_app)]
async fn ensure_central_allows_central_domains_without_a_tenant(app: Application) {
    app.get("http://example.test/signup")
        .await
        .assert_status(200)
        .assert_see("central");
}

#[laravel::test(app = domain_split_app)]
async fn ensure_central_rejects_tenant_domains(app: Application) {
    app.get("http://acme.example.test/signup")
        .await
        .assert_status(404);
}

#[laravel::test(app = domain_split_app)]
async fn prevent_access_from_central_domains_rejects_central_hosts(app: Application) {
    app.get("http://example.test/dashboard")
        .await
        .assert_status(404);
    app.get("http://acme.example.test/dashboard")
        .await
        .assert_status(200)
        .assert_see("acme");
}

fn central_without_domains_app() -> Application {
    app_with(
        |config| config.central_domains.clear(),
        |route: &mut Router| {
            route.middleware(EnsureCentral).group(|route| {
                route.get("/signup", whoami);
            });
        },
    )
}

#[laravel::test(app = central_without_domains_app)]
async fn ensure_central_fails_closed_without_central_domains(app: Application) {
    app.get("http://example.test/signup")
        .await
        .assert_status(500);
}
