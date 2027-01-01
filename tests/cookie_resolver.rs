//! `CookieResolver`: the tenant from a cookie, through the application's HTTP stack.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use laravel::Application;
use laravel::testing::MakesHttpRequests as _;
use laravel_rust_tenancy::middleware::InitializeTenancy;
use laravel_rust_tenancy::resolvers::{CookieResolver, find_with};
use laravel_rust_tenancy::{Mode, TenantKey, tenancy};
use support::Team;

fn app() -> Application {
    support::database_builder(&support::unreachable_url(), |config| {
        config.mode = Mode::SingleDatabase;
    })
    .with_routing(|routing, _| {
        routing.routes(|route| {
            let finder = find_with(|key: TenantKey| async move {
                Ok((key.as_str() == "acme").then(|| Team(key.into())))
            });
            route
                .middleware(InitializeTenancy::new(CookieResolver::new(), finder))
                .group(|route| {
                    route.get("/whoami", || async {
                        tenancy::current_key().unwrap_or_default()
                    });
                });
        });
    })
    .create()
}

#[laravel::test(app = app)]
async fn the_cookie_names_the_tenant_once(app: Application) {
    for cookies in ["tenant=acme", "theme=dark; tenant=acme"] {
        app.get("/whoami")
            .header("cookie", cookies)
            .await
            .assert_ok()
            .assert_see("acme");
    }
    for cookies in [
        "theme=dark",
        "tenant=",
        "tenant=globex",
        "xtenant=acme",
        "tenant=%61cme",
    ] {
        app.get("/whoami")
            .header("cookie", cookies)
            .await
            .assert_status(404);
    }
    app.get("/whoami")
        .header("cookie", "tenant=acme; tenant=globex")
        .await
        .assert_status(400);
}
