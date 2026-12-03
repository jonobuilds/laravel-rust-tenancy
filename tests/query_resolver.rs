//! `QueryResolver`: the tenant from a query parameter, through the application's HTTP stack, on
//! the driver `TENANCY_TEST_DRIVER` selects. The database test skips without
//! `TENANCY_TEST_DATABASE_URL`; the rest need no server.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use std::sync::Arc;

use laravel::Application;
use laravel::routing::Router;
use laravel::testing::MakesHttpRequests;
use laravel_rust_tenancy::middleware::InitializeTenancy;
use laravel_rust_tenancy::resolvers::{QueryResolver, find_with};
use laravel_rust_tenancy::{Mode, TenancyConfig, TenantKey, Unresolved, tenancy};
use support::{
    PREFIX, Team, database_builder, database_builder_on, database_url, process_key,
    url_or_unreachable, with_database_name, with_keys,
};

/// Responds with the current tenant key, or `central`.
async fn whoami() -> String {
    tenancy::current_key().unwrap_or_else(|| "central".into())
}

/// Responds with the database the default connection is on.
async fn database() -> String {
    support::current_database().await
}

fn routes(
    resolver: QueryResolver,
    known: Vec<String>,
    unresolved: Option<Unresolved>,
) -> impl FnOnce(&mut Router) + 'static {
    let known = Arc::new(known);
    move |route: &mut Router| {
        let finder = find_with(move |key: TenantKey| {
            let known = Arc::clone(&known);
            async move { Ok(known.contains(&key.to_string()).then(|| Team(key.into()))) }
        });
        let mut middleware = InitializeTenancy::new(resolver, finder);
        if let Some(unresolved) = unresolved {
            middleware = middleware.unresolved(unresolved);
        }
        route.middleware(middleware).group(|route| {
            route.get("/whoami", whoami);
            route.get("/database", database);
        });
    }
}

fn single_app(resolver: QueryResolver, unresolved: Option<Unresolved>) -> Application {
    let url = url_or_unreachable();
    database_builder_on(
        &url,
        &with_database_name(&url, &format!("{PREFIX}{}", process_key("query_single"))),
        |config| config.mode = Mode::SingleDatabase,
    )
    .with_routing(move |routing, _config| {
        routing.routes(routes(
            resolver,
            vec!["acme".into(), "globex".into()],
            unresolved,
        ));
    })
    .create()
}

fn default_app() -> Application {
    single_app(QueryResolver::new(), None)
}

#[laravel::test(app = default_app)]
async fn resolves_the_tenant_parameter_among_others(app: Application) {
    app.get("/whoami?tenant=acme")
        .await
        .assert_status(200)
        .assert_see("acme");
    app.get("/whoami?page=2&tenant=globex&sort=name")
        .await
        .assert_status(200)
        .assert_see("globex");
}

#[laravel::test(app = default_app)]
async fn missing_empty_unknown_invalid_or_encoded_values_are_unresolved(app: Application) {
    for path in [
        "/whoami",
        "/whoami?page=2",
        "/whoami?tenant=",
        "/whoami?tenant",
        "/whoami?tenant=initech",
        "/whoami?tenant=ACME",
        "/whoami?tenant=ac+me",
        // Not percent-decoded: `%61cme` isn't read as `acme`.
        "/whoami?tenant=%61cme",
        // The name must match exactly.
        "/whoami?Tenant=acme",
        "/whoami?tenant%3Dacme",
        "/whoami?tenant[]=acme",
        "/whoami?xtenant=acme",
    ] {
        app.get(path).await.assert_status(404);
    }
}

#[laravel::test(app = default_app)]
async fn a_repeated_parameter_is_refused_not_chosen(app: Application) {
    for path in [
        "/whoami?tenant=acme&tenant=globex",
        "/whoami?tenant=acme&tenant=acme",
        "/whoami?tenant=&tenant=acme",
        "/whoami?tenant&tenant=acme",
    ] {
        app.get(path)
            .await
            .assert_status(400)
            .assert_dont_see("acme")
            .assert_dont_see("globex");
    }
}

fn central_fallback_app() -> Application {
    single_app(QueryResolver::new(), Some(Unresolved::Central))
}

#[laravel::test(app = central_fallback_app)]
async fn a_repeated_parameter_fails_even_where_unresolved_requests_are_central(app: Application) {
    app.get("/whoami")
        .await
        .assert_status(200)
        .assert_see("central");
    app.get("/whoami?tenant=acme&tenant=globex")
        .await
        .assert_status(400)
        .assert_dont_see("central");
}

fn named_app() -> Application {
    single_app(QueryResolver::named("team"), None)
}

#[laravel::test(app = named_app)]
async fn reads_a_named_parameter_only(app: Application) {
    app.get("/whoami?team=globex")
        .await
        .assert_status(200)
        .assert_see("globex");
    app.get("/whoami?tenant=globex").await.assert_status(404);
}

// Database per tenant, against a server: each request's queries reach its tenant's database.

fn database_keys() -> Vec<String> {
    ["query_a", "query_b"].map(process_key).to_vec()
}

fn database_app() -> Application {
    database_builder(&url_or_unreachable(), |_| {})
        .with_routing(|routing, _config| {
            routing.routes(routes(QueryResolver::new(), database_keys(), None));
        })
        .create()
}

#[laravel::test(app = database_app)]
async fn database_per_tenant_queries_the_named_tenants_database(app: Application) {
    let Some(url) = database_url("database_per_tenant_queries_the_named_tenants_database") else {
        return;
    };
    with_keys(&url, database_keys(), |teams| async move {
        for team in &teams {
            let name =
                support::database_name(laravel::config().section::<TenancyConfig>(), &team.0);
            let stem = name
                .rsplit('/')
                .next()
                .unwrap()
                .trim_end_matches(".sqlite")
                .to_owned();
            app.get(format!("/database?tenant={}", team.0))
                .await
                .assert_status(200)
                .assert_see(&stem);
        }
        app.get(format!(
            "/database?tenant={}&tenant={}",
            teams[0].0, teams[1].0
        ))
        .await
        .assert_status(400);
    })
    .await;
}
