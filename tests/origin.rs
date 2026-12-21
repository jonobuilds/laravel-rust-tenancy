//! Identifying the tenant by the request's `Origin`: the same host checks as the other
//! resolvers, never central, and refused when `Origin` and `Host` name different tenants.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(clippy::unused_async)]

mod support;

use laravel::Application;
use laravel::config::Env;
use laravel::routing::Router;
use laravel::testing::MakesHttpRequests;
use laravel_rust_tenancy::middleware::InitializeTenancyFromOrigin;
use laravel_rust_tenancy::resolvers::{DomainResolver, SubdomainResolver, find_with};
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

async fn whoami() -> String {
    tenancy::current_key().unwrap_or_else(|| "central".into())
}

fn known(key: &TenantKey) -> bool {
    matches!(key.as_str(), "acme" | "globex" | "www")
}

fn app_with(allow_mismatch: bool, domain: bool) -> Application {
    Application::configure()
        .with_config(|config, _env| support::tenant_cache_store(config))
        .replace_env(Env::from_iter([("APP_ENV", "testing")]))
        .with_providers(|providers| {
            providers.add(TenancyServiceProvider);
        })
        .with_config(|config, _env| {
            let tenancy = config.section_mut::<TenancyConfig>();
            tenancy.mode = Mode::SingleDatabase;
            tenancy.central_domains = vec!["example.test".into(), "api.test".into()];
            // Even with unresolved requests sent to the central app, Origin never decides that.
            tenancy.unresolved = Unresolved::Central;
        })
        .with_routing(move |routing, _config| {
            routing.routes(move |route: &mut Router| {
                let teams =
                    find_with(
                        |key: TenantKey| async move { Ok(known(&key).then(|| Team(key.into()))) },
                    );
                if domain {
                    let lookup = DomainResolver::new(|host: String| async move {
                        Ok(match host.as_str() {
                            // `example.test` is a central domain: refused before the lookup
                            // runs, so this mapping is never used.
                            "acme.com" | "example.test" => Some("acme".to_owned()),
                            "globex.com" => Some("globex".to_owned()),
                            _ => None,
                        })
                    });
                    route
                        .middleware(InitializeTenancyFromOrigin::new(lookup, teams))
                        .group(|route| {
                            route.get("/whoami", whoami);
                        });
                } else {
                    let middleware =
                        InitializeTenancyFromOrigin::new(SubdomainResolver::new(), teams);
                    let middleware = if allow_mismatch {
                        middleware.allow_host_tenant_mismatch()
                    } else {
                        middleware
                    };
                    route.middleware(middleware).group(|route| {
                        route.get("/whoami", whoami);
                    });
                }
            });
        })
        .create()
}

fn subdomain_app() -> Application {
    app_with(false, false)
}

fn lenient_app() -> Application {
    app_with(true, false)
}

fn domain_app() -> Application {
    app_with(false, true)
}

async fn call(app: &Application, host: &str, origin: Option<&str>) -> (u16, String) {
    let mut request = app.get(format!("http://{host}/whoami"));
    if let Some(origin) = origin {
        request = request.header("Origin", origin);
    }
    let response = request.await;
    (response.status().as_u16(), response.text())
}

/// An API host that names no tenant, called from a tenant's page: `Origin` identifies it,
/// through the same normalisation as a `Host`.
#[laravel::test(app = subdomain_app)]
async fn origin_identifies_the_tenant(app: Application) {
    for origin in [
        "https://acme.example.test",
        "http://acme.example.test:5173",
        "HTTPS://ACME.Example.Test",
        "https://acme.example.test.",
    ] {
        assert_eq!(
            call(&app, "api.test", Some(origin)).await,
            (200, "acme".to_owned()),
            "{origin}"
        );
    }
    let response = app
        .get("http://api.test/whoami")
        .header("Origin", "https://globex.example.test")
        .await;
    response.assert_status(200).assert_see("globex");
    assert!(
        response
            .headers()
            .get_all("vary")
            .iter()
            .any(|value| value.to_str().unwrap_or("").eq_ignore_ascii_case("origin")),
        "the response must vary by Origin"
    );
}

/// No tenant from `Origin` is a 404, never the central application, even though this app sends
/// unresolved requests to the central app elsewhere.
#[laravel::test(app = subdomain_app)]
async fn origin_never_makes_a_request_central(app: Application) {
    for origin in [
        None,
        Some("null"),
        Some(""),
        Some("https://example.test"),
        Some("https://api.test"),
        Some("https://initech.example.test"),
        Some("https://a.b.example.test"),
        Some("https://acme.other.test"),
        Some("https://acme.example.test/path"),
        Some("https://user@acme.example.test"),
        Some("https://acme.example.test?x=1"),
        Some("ftp://acme.example.test"),
        Some("acme.example.test"),
        Some("https://acme example.test"),
        // A reserved key is never a tenant.
        Some("https://www.example.test"),
    ] {
        let (status, body) = call(&app, "api.test", origin).await;
        assert_eq!(status, 404, "{origin:?}: {body}");
        assert!(
            !body.contains("central"),
            "{origin:?} reached the central app"
        );
    }
}

/// `Origin` and `Host` naming different tenants is refused, unless the group allows it. A
/// `Host` that names the same tenant, or none, is fine.
#[laravel::test(app = subdomain_app)]
async fn origin_and_host_must_agree(app: Application) {
    assert_eq!(
        call(
            &app,
            "globex.example.test",
            Some("https://acme.example.test")
        )
        .await
        .0,
        403
    );
    // An unknown tenant's host still names a key: refused, not resolved as the Origin's.
    assert_eq!(
        call(
            &app,
            "initech.example.test",
            Some("https://acme.example.test")
        )
        .await
        .0,
        403
    );
    assert_eq!(
        call(&app, "acme.example.test", Some("https://acme.example.test")).await,
        (200, "acme".to_owned())
    );
    assert_eq!(
        call(&app, "example.test", Some("https://acme.example.test")).await,
        (200, "acme".to_owned())
    );
}

#[laravel::test(app = lenient_app)]
async fn a_group_may_allow_origin_and_host_to_differ(app: Application) {
    assert_eq!(
        call(
            &app,
            "globex.example.test",
            Some("https://acme.example.test")
        )
        .await,
        (200, "acme".to_owned())
    );
}

/// With a domain lookup: custom domains identify, and a central domain never reaches the
/// lookup.
#[laravel::test(app = domain_app)]
async fn domain_lookups_identify_custom_domains(app: Application) {
    assert_eq!(
        call(&app, "api.test", Some("https://acme.com")).await,
        (200, "acme".to_owned())
    );
    assert_eq!(
        call(&app, "api.test", Some("https://example.test")).await.0,
        404
    );
    assert_eq!(
        call(&app, "globex.com", Some("https://acme.com")).await.0,
        403
    );
}

fn database_app() -> Application {
    support::database_builder(&support::url_or_unreachable(), |tenancy| {
        tenancy.central_domains = vec!["example.test".into(), "api.test".into()];
    })
    .with_routing(|routing, _config| {
        routing.routes(|route: &mut Router| {
            let teams = find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) });
            route
                .middleware(InitializeTenancyFromOrigin::new(
                    SubdomainResolver::new(),
                    teams,
                ))
                .group(|route| {
                    route.get("/whoami", || async {
                        // The tenant's own database, not the central one.
                        Ok::<_, laravel::Error>(format!(
                            "{} {}",
                            tenancy::require_key()?,
                            support::current_database().await
                        ))
                    });
                });
        });
    })
    .create()
}

/// Database per tenant, on every driver: the tenant's own database, and a tenant that isn't
/// ready is refused.
#[laravel::test(app = database_app)]
async fn origin_in_database_mode(app: Application) {
    let Some(url) = support::database_url("origin_in_database_mode") else {
        return;
    };
    support::with_tenants(&url, &["orown"], |teams| async move {
        let own = teams[0].0.clone();
        let (status, body) = call(
            &app,
            "api.test",
            Some(&format!("https://{own}.example.test")),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert!(body.starts_with(&format!("{own} ")), "{body}");
        let config = laravel::config();
        let expected = support::database_name(config.section::<TenancyConfig>(), &own);
        assert!(body.contains(&expected), "{body} is not on {expected}");

        let unready = support::unique_key("ornone");
        assert_eq!(
            call(
                &app,
                "api.test",
                Some(&format!("https://{unready}.example.test"))
            )
            .await
            .0,
            503
        );
    })
    .await;
}
