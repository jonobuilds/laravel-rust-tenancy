//! `RedirectToPrimaryDomain`: a tenant's `GET` and `HEAD` requests on any other host go to its
//! primary domain; other methods, excepted paths, a tenant without one, and a primary domain the
//! package refuses pass through; outside a tenant scope it fails closed. In both modes, on the
//! driver `TENANCY_TEST_DRIVER` selects.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use laravel::Application;
use laravel::config::Env;
use laravel::http::Method;
use laravel::routing::Router;
use laravel::testing::{MakesConsoleRequests as _, MakesHttpRequests as _, TestResponse};
use laravel_rust_tenancy::middleware::{InitializeTenancy, RedirectToPrimaryDomain};
use laravel_rust_tenancy::resolvers::{DomainResolver, find_with};
use laravel_rust_tenancy::{Mode, Tenant, TenantKey, Tenants, tenancy};
use support::{
    PREFIX, Team, database_builder_on, database_url, process_key, url_or_unreachable,
    with_database, with_database_name,
};

/// A tenant whose primary domain follows from its key: `www.acme.test` for the `acme` tenant,
/// the central domain itself for the `bad` one (which the package refuses), none for the rest.
#[derive(Debug, Clone)]
struct Shop(String);

impl Tenant for Shop {
    fn tenant_key(&self) -> String {
        self.0.clone()
    }

    fn primary_domain(&self) -> Option<String> {
        if self.0 == key("acme") {
            Some("www.acme.test".into())
        } else if self.0 == key("bad") {
            Some("saas.test".into())
        } else {
            None
        }
    }
}

/// This process's key for `label`: the same in every call, so the resolver and the tenants agree.
fn key(label: &str) -> String {
    format!("rp{label}_{}", std::process::id())
}

/// `www.acme.test` and `www.globex.test` are the acme tenant's; `{key}.saas.test` is `key`'s.
async fn lookup(host: String) -> laravel::Result<Option<String>> {
    Ok(match host.as_str() {
        "www.acme.test" | "www.globex.test" => Some(key("acme")),
        _ => host.strip_suffix(".saas.test").map(str::to_owned),
    })
}

async fn page() -> laravel::Result<String> {
    Ok(format!("page of {}", tenancy::current::<Shop>()?.0))
}

fn routes(route: &mut Router) {
    let shops = || find_with(|key: TenantKey| async move { Ok(Some(Shop(key.into()))) });
    route
        .middleware(InitializeTenancy::new(DomainResolver::new(lookup), shops()))
        .middleware(RedirectToPrimaryDomain::<Shop>::new().except("/.well-known/"))
        .group(|route| {
            route.get("/page", page);
            route.post("/page", page);
            route.get("/.well-known/challenge", page);
        });
    route
        .middleware(InitializeTenancy::new(DomainResolver::new(lookup), shops()))
        .middleware(RedirectToPrimaryDomain::<Shop>::new().permanent())
        .group(|route| {
            route.get("/moved", page);
        });
    // Misconfigured on purpose: a tenant of another type, and no tenant at all.
    route
        .middleware(InitializeTenancy::new(DomainResolver::new(lookup), shops()))
        .middleware(RedirectToPrimaryDomain::<Team>::new())
        .group(|route| {
            route.get("/wrong-type", page);
        });
    route
        .middleware(RedirectToPrimaryDomain::<Shop>::new())
        .group(|route| {
            route.get("/no-tenant", || async { "served outside a tenant" });
        });
}

fn central(label: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("redirect_{label}")))
}

fn app(mode: Mode, label: &'static str) -> Application {
    let url = url_or_unreachable();
    database_builder_on(
        &url,
        &with_database_name(&url, &central(label)),
        move |config| {
            config.mode = mode;
            config.central_domains = vec!["saas.test".into()];
        },
    )
    .replace_env(Env::from_iter([
        ("APP_ENV", "testing"),
        ("APP_URL", "http://saas.test"),
    ]))
    .with_services(|app| {
        app.instance(Tenants::new(find_with(|key: TenantKey| async move {
            Ok(Some(Shop(key.into())))
        })));
    })
    .with_routing(|routing, _config| {
        // No middleware group: no session or CSRF check stands between a POST and the route.
        routing.routes(routes);
    })
    .create()
}

fn database_app() -> Application {
    app(Mode::Database, "db")
}

fn single_app() -> Application {
    app(Mode::SingleDatabase, "single")
}

async fn send(app: &Application, method: Method, host: &str, path: &str) -> TestResponse {
    app.request(method, format!("http://{host}{path}")).await
}

async fn redirects_to_the_primary_domain(app: &Application) {
    let acme = key("acme");
    let (bare, bad) = (key("bare"), key("bad"));

    // Another of the tenant's hosts, or its subdomain: same path and query, on the primary
    // domain, with 302 unless told otherwise.
    for host in ["www.globex.test".to_owned(), format!("{acme}.saas.test")] {
        send(app, Method::GET, &host, "/page?tab=billing&x=1")
            .await
            .assert_status(302)
            .assert_redirect_to("http://www.acme.test/page?tab=billing&x=1");
        send(app, Method::HEAD, &host, "/page")
            .await
            .assert_status(302)
            .assert_redirect_to("http://www.acme.test/page");
        send(app, Method::GET, &host, "/moved")
            .await
            .assert_status(301)
            .assert_redirect_to("http://www.acme.test/moved");
    }

    // On the primary domain, in any case and with a trailing dot or a port: served.
    for host in ["www.acme.test", "WWW.Acme.Test.", "www.acme.test:8080"] {
        send(app, Method::GET, host, "/page")
            .await
            .assert_status(200)
            .assert_see(&format!("page of {acme}"));
    }

    // A form's body is never lost to a redirect, and an excepted path is served on any host.
    send(app, Method::POST, "www.globex.test", "/page")
        .await
        .assert_status(200)
        .assert_see(&format!("page of {acme}"));
    send(
        app,
        Method::GET,
        "www.globex.test",
        "/.well-known/challenge",
    )
    .await
    .assert_status(200);

    // No primary domain: served where it is.
    send(app, Method::GET, &format!("{bare}.saas.test"), "/page")
        .await
        .assert_status(200)
        .assert_see(&format!("page of {bare}"));

    // A primary domain the package refuses (here the central domain) never redirects anywhere:
    // the request is served on the host that resolved the tenant.
    let response = send(app, Method::GET, &format!("{bad}.saas.test"), "/page").await;
    response
        .assert_status(200)
        .assert_see(&format!("page of {bad}"));
    assert_eq!(response.header("location"), None);

    // Fails closed: with no tenant, or one of another type, nothing is served or redirected.
    for path in ["/no-tenant", "/wrong-type"] {
        let response = send(app, Method::GET, &format!("{acme}.saas.test"), path).await;
        response.assert_status(500);
        assert_eq!(response.header("location"), None, "{path}");
    }
    send(app, Method::GET, "saas.test", "/no-tenant")
        .await
        .assert_status(500)
        .assert_dont_see("served outside a tenant");
}

#[laravel::test(app = database_app)]
async fn redirects_to_the_primary_domain_in_database_per_tenant_mode(app: Application) {
    let Some(url) = database_url("redirects_to_the_primary_domain_in_database_per_tenant_mode")
    else {
        return;
    };
    with_database(&url, &central("db"), async {
        app.command("migrate").await.assert_successful();
        let keys = vec![key("acme"), key("bare"), key("bad")];
        support::with_keys(&url, keys, |_| async {
            redirects_to_the_primary_domain(&app).await;
        })
        .await;
    })
    .await;
}

#[laravel::test(app = single_app)]
async fn redirects_to_the_primary_domain_in_single_database_mode(app: Application) {
    let Some(url) = database_url("redirects_to_the_primary_domain_in_single_database_mode") else {
        return;
    };
    with_database(&url, &central("single"), async {
        app.command("migrate").await.assert_successful();
        redirects_to_the_primary_domain(&app).await;
    })
    .await;
}
