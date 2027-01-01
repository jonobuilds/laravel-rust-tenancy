//! Tenant URLs (0.1.0-beta.4): URLs on a tenant's host from jobs, commands and central code.
//! No database is needed; they run the same on every driver.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use laravel::Application;
use laravel::config::Env;
use laravel::routing::{Params, Router};
use laravel::testing::MakesHttpRequests as _;
use laravel_rust_tenancy::middleware::InitializeTenancy;
use laravel_rust_tenancy::resolvers::{SubdomainResolver, find_with};
use laravel_rust_tenancy::signed::ValidateTenantSignature;
use laravel_rust_tenancy::{Mode, TenancyError, Tenant, TenantKey, tenancy, urls};

const APP_KEY: &str = "base64:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";

#[derive(Clone)]
struct Team {
    key: String,
    domain: Option<String>,
}

impl Tenant for Team {
    fn tenant_key(&self) -> String {
        self.key.clone()
    }

    fn primary_domain(&self) -> Option<String> {
        self.domain.clone()
    }
}

fn team(key: &str) -> Team {
    Team {
        key: key.into(),
        domain: None,
    }
}

async fn project(Params(project): Params<String>) -> laravel::Result<String> {
    Ok(format!("{} project {project}", tenancy::require_key()?))
}

async fn invoice(Params((tenant, invoice)): Params<(String, String)>) -> laravel::Result<String> {
    Ok(format!("{tenant} invoice {invoice}"))
}

fn app_with(
    app_url: &'static str,
    configure: impl FnOnce(&mut laravel_rust_tenancy::TenancyConfig) + 'static,
) -> Application {
    support::database_builder(&support::unreachable_url(), move |config| {
        config.mode = Mode::SingleDatabase;
        config.central_domains = vec!["saas.test".into()];
        configure(config);
    })
    .replace_env(Env::from_iter([
        ("APP_ENV", "testing"),
        ("APP_KEY", APP_KEY),
        ("APP_URL", app_url),
    ]))
    .with_routing(|routing, _config| {
        routing.routes(|route: &mut Router| {
            let teams = || find_with(|key: TenantKey| async move { Ok(Some(team(key.as_str()))) });
            route
                .middleware(InitializeTenancy::new(SubdomainResolver::new(), teams()))
                .group(|route| {
                    route.middleware(ValidateTenantSignature).group(|route| {
                        route.get("/projects/{project}", project);
                    });
                });
            route.domain("{tenant}.saas.test").group(|route| {
                route
                    .middleware(InitializeTenancy::new(SubdomainResolver::new(), teams()))
                    .middleware(ValidateTenantSignature)
                    .group(|route| {
                        route.get("/invoices/{invoice}", invoice);
                    });
            });
        });
    })
    .create()
}

fn app() -> Application {
    app_with("https://saas.test", |_| {})
}

fn configured_app() -> Application {
    app_with("http://localhost:8000", |config| {
        config.tenant_url_domain = Some("customers.example.com".into());
        config.tenant_url_scheme = Some("https".into());
    })
}

fn is(error: &laravel::Error, expected: fn(&TenancyError) -> bool) -> bool {
    error.downcast_ref::<TenancyError>().is_some_and(expected)
}

/// Outside a request, as in a job or a command: `APP_URL`'s scheme and host.
#[laravel::test(app = app)]
async fn urls_on_the_tenants_host_outside_a_request(_app: Application) {
    let acme = team("acme");
    assert_eq!(urls::origin(&acme).unwrap(), "https://acme.saas.test");
    assert_eq!(
        urls::to(&acme, "/dashboard?tab=1").unwrap(),
        "https://acme.saas.test/dashboard?tab=1"
    );
    assert_eq!(
        urls::route(&acme, project, [("project", "42")]).unwrap(),
        "https://acme.saas.test/projects/42"
    );
    // A primary domain wins over the subdomain.
    let custom = Team {
        key: "globex".into(),
        domain: Some("Globex.Example.".into()),
    };
    assert_eq!(urls::origin(&custom).unwrap(), "https://globex.example");

    // Paths and domains that would leave the tenant's host are refused.
    for path in [
        "//evil.example",
        "https://evil.example",
        "dashboard",
        "/\\evil",
    ] {
        assert!(is(&urls::to(&acme, path).unwrap_err(), |error| matches!(
            error,
            TenancyError::InvalidRedirectPath { .. }
        )));
    }
    for domain in ["saas.test", "", "evil.example/x", "evil.example:1@x"] {
        let bad = Team {
            key: "acme".into(),
            domain: Some(domain.into()),
        };
        assert!(
            is(&urls::origin(&bad).unwrap_err(), |error| matches!(
                error,
                TenancyError::TenantUrlUnavailable { .. }
            )),
            "{domain}"
        );
    }
    assert!(urls::origin(&team("Not A Key")).is_err());
}

/// Configured scheme and domain, whatever `APP_URL` says.
#[laravel::test(app = configured_app)]
async fn the_configured_scheme_and_domain_win(_app: Application) {
    assert_eq!(
        urls::to(&team("acme"), "/").unwrap(),
        "https://acme.customers.example.com/"
    );
}

/// Signed: outside a request, the framework can sign only a route whose domain group builds the
/// tenant's host; the result opens on that tenant and nowhere else. A route without one is
/// refused rather than returned unverifiable.
#[laravel::test(app = app)]
async fn signed_tenant_urls(app: Application) {
    let acme = team("acme");
    let url = urls::signed_route(&acme, invoice, [("tenant", "acme"), ("invoice", "7")]).unwrap();
    assert!(
        url.starts_with("https://acme.saas.test/invoices/7?"),
        "{url}"
    );
    let path = &url["https://acme.saas.test".len()..];
    app.get(format!("https://acme.saas.test{path}"))
        .await
        .assert_status(200)
        .assert_see("acme invoice 7");
    // On another tenant's host: the signature covers the host.
    app.get(format!("https://globex.saas.test{path}"))
        .await
        .assert_status(403);

    // A route the framework builds on APP_URL: not signable for the tenant's host.
    let error = urls::signed_route(&acme, project, [("project", "1")]).unwrap_err();
    assert!(is(&error, |error| matches!(
        error,
        TenancyError::TenantUrlNotSignable { .. }
    )));
    // `_tenant` is the package's.
    assert!(urls::signed_route(&acme, invoice, [("_tenant", "globex")]).is_err());
}

fn portal_app() -> Application {
    app_with("https://saas.test", |config| {
        config.central_domains = vec!["saas.test".into(), "portal.saas.test".into()];
        config.tenant_url_domain = Some("tenants.test".into());
    })
}

/// R5-5: a URL is never built on a central domain or on a host that resolves to another tenant,
/// however the host was made; a tenant's own subdomain as its primary domain is fine.
#[laravel::test(app = portal_app)]
async fn tenant_urls_stay_on_the_tenants_own_hosts(_app: Application) {
    let unavailable = |result: laravel::Result<String>| {
        result.is_err_and(|error| {
            is(&error, |error| {
                matches!(error, TenancyError::TenantUrlUnavailable { .. })
            })
        })
    };
    let with = |key: &str, domain: &str| Team {
        key: key.into(),
        domain: Some(domain.into()),
    };
    // Another tenant's subdomain, of a central domain or of the tenant URL domain.
    assert!(unavailable(urls::origin(&with("acme", "globex.saas.test"))));
    assert!(unavailable(urls::origin(&with(
        "acme",
        "globex.tenants.test"
    ))));
    assert!(unavailable(urls::origin(&with(
        "acme",
        "x.acme.tenants.test"
    ))));
    // A central domain, as a primary domain or as the one a subdomain would make.
    assert!(unavailable(urls::origin(&with("acme", "portal.saas.test"))));
    // Its own subdomains, and a domain of its own.
    assert_eq!(
        urls::origin(&with("acme", "acme.saas.test")).unwrap(),
        "https://acme.saas.test"
    );
    assert_eq!(
        urls::origin(&with("acme", "ACME.tenants.test.")).unwrap(),
        "https://acme.tenants.test"
    );
    assert_eq!(
        urls::origin(&with("acme", "acme.com")).unwrap(),
        "https://acme.com"
    );
    assert_eq!(
        urls::origin(&team("acme")).unwrap(),
        "https://acme.tenants.test"
    );
}

fn portal_subdomain_app() -> Application {
    app_with("https://saas.test", |config| {
        config.central_domains = vec!["saas.test".into(), "portal.saas.test".into()];
    })
}

/// R5-5: a key that is a central domain's first label gets no URL on it.
#[laravel::test(app = portal_subdomain_app)]
async fn a_key_that_names_a_central_domain_gets_no_url(_app: Application) {
    let error = urls::origin(&team("portal")).unwrap_err();
    assert!(error.to_string().contains("central domain"), "{error}");
    assert_eq!(
        urls::origin(&team("acme")).unwrap(),
        "https://acme.saas.test"
    );
}

/// With no model at hand: the tenant in scope's own host, its primary domain included.
#[laravel::test(app = app)]
async fn urls_of_the_tenant_in_scope(_app: Application) {
    let custom = Team {
        key: "globex".into(),
        domain: Some("globex.example".into()),
    };
    for (tenant, origin) in [
        (team("acme"), "https://acme.saas.test"),
        (custom, "https://globex.example"),
    ] {
        tenancy::run(&tenant, async {
            assert_eq!(urls::current_origin().unwrap(), origin);
            assert_eq!(urls::current("/a?b=1").unwrap(), format!("{origin}/a?b=1"));
            assert_eq!(
                urls::current_route(project, [("project", "42")]).unwrap(),
                format!("{origin}/projects/42")
            );
            assert!(urls::current("//evil.example").is_err());
        })
        .await
        .unwrap();
    }
    assert!(is(&urls::current("/a").unwrap_err(), |error| matches!(
        error,
        TenancyError::NoTenant
    )));
}
