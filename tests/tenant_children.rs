//! Nested routes whose child has no tenant column, below a `TenantBound` parent.
//!
//! The framework scopes a plain child through its own lookup of the parent, which finds any
//! tenant's. Each test's shared database is `tenancy_test_tc_<test>_<pid>`: Globex's order 1 and
//! Acme's order 2 share the number `1001`, and their rows share every other key.

#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use laravel::Application;
use laravel::http::Request;
use laravel::model::{BelongsTo, BelongsToMany, HasMany, model};
use laravel::routing::{Bound, Router};
use laravel::testing::MakesHttpRequests;
use laravel_rust_tenancy::middleware::InitializeTenancy;
use laravel_rust_tenancy::models::TenantBound;
use laravel_rust_tenancy::resolvers::{HeaderResolver, find_with};
use laravel_rust_tenancy::{Mode, TenantKey, belongs_to_tenant, tenant_child};
use support::{
    PREFIX, Team, database_builder_on, database_url, execute, process_key, url_or_unreachable,
    with_database, with_database_name,
};

#[model(hooks)]
pub struct Order {
    pub id: i64,
    pub tenant_id: String,
    pub number: String,
    #[has_many]
    pub lines: HasMany<Line>,
    #[belongs_to_many]
    pub badges: BelongsToMany<Badge>,
    #[has_many]
    pub shipments: HasMany<Shipment>,
}

belongs_to_tenant!(Order, tenant_id);

/// Owned through its order.
#[model]
pub struct Line {
    pub id: i64,
    pub order_id: i64,
    pub sku: String,
    pub price: String,
    #[has_many]
    pub remarks: HasMany<Remark>,
}

tenant_child!(Line);

/// Two levels below the order.
#[model]
pub struct Remark {
    pub id: i64,
    pub line_id: i64,
    pub slug: String,
}

tenant_child!(Remark);

/// Has no relationship to any other model.
#[model]
pub struct Stray {
    pub id: i64,
    pub slug: String,
}

tenant_child!(Stray);

/// Every tenant's, attached to their orders.
#[model]
pub struct Badge {
    pub id: i64,
    pub slug: String,
}

tenant_child!(Badge);

#[model(hooks)]
pub struct Shipment {
    pub id: i64,
    pub tenant_id: String,
    pub order_id: i64,
    pub code: String,
}

belongs_to_tenant!(Shipment, tenant_id);

/// Owned through its order, and the parent of a tenant model.
#[model]
pub struct Stage {
    pub id: i64,
    pub slug: String,
    pub order_id: i64,
    #[belongs_to]
    pub order: BelongsTo<Order>,
}

tenant_child!(Stage);

#[model(hooks)]
pub struct Step {
    pub id: i64,
    pub tenant_id: String,
    pub stage_id: i64,
    pub slug: String,
    #[belongs_to]
    pub stage: BelongsTo<Stage>,
}

belongs_to_tenant!(Step, tenant_id);

/// Routes whose handlers take the child as a plain model.
fn plain_routes(route: &mut Router) {
    route.get(
        "/orders/{order:number}/lines/{line:sku}",
        |_: TenantBound<Order>, line: Line| async move { line.price },
    );
    route.get(
        "/first/{order:number}/lines/{line:sku}",
        |line: Line, _: TenantBound<Order>| async move { line.price },
    );
    route.get(
        "/bound/{order:number}/lines/{line:sku}",
        |_: TenantBound<Order>, Bound(line): Bound<Line>| async move { line.price },
    );
    route.get(
        "/results/{order:number}/lines/{line:sku}",
        |_: TenantBound<Order>, line: laravel::Result<Line>| async move {
            line.map(|line| line.price)
        },
    );
    route.get(
        "/orders/{order:number}/badges/{badge:slug}",
        |_: TenantBound<Order>, badge: Badge| async move { badge.slug },
    );
    route.get(
        "/orders/{order:number}/stages/{stage:slug}/steps/{step:slug}",
        |stage: Stage, TenantBound(step): TenantBound<Step>| async move {
            format!("stage {}, step {}", stage.id, step.id)
        },
    );
    // By the primary key, which no other tenant's order has: the framework finds the same order.
    route
        .get(
            "/by-id/{order}/lines/{line:sku}",
            |_: TenantBound<Order>, line: Line| async move { line.price },
        )
        .scope_bindings();
}

/// Routes whose handlers take every model as a `TenantBound`.
fn bound_routes(route: &mut Router) {
    route.get(
        "/orders/{order:number}/lines/{line:sku}",
        |TenantBound(order): TenantBound<Order>, TenantBound(line): TenantBound<Line>| async move {
            format!("order {}, {}", order.id, line.price)
        },
    );
    route.get(
        "/orders/{order:number}/lines/{line:sku}/remarks/{remark:slug}",
        |TenantBound(remark): TenantBound<Remark>| async move { format!("remark {}", remark.id) },
    );
    route.get(
        "/orders/{order:number}/badges/{badge:slug}",
        |TenantBound(badge): TenantBound<Badge>| async move { badge.slug },
    );
    route.get(
        "/orders/{order:number}/shipments/{shipment:code}",
        |_: TenantBound<Order>, TenantBound(shipment): TenantBound<Shipment>| async move {
            format!("shipment {}", shipment.id)
        },
    );
    route.get(
        "/orders/{order:number}/stages/{stage:slug}/steps/{step:slug}",
        |TenantBound(stage): TenantBound<Stage>, TenantBound(step): TenantBound<Step>| async move {
            format!("stage {}, step {}", stage.id, step.id)
        },
    );
    route
        .get(
            "/by-id/{order}/lines/{line}",
            |TenantBound(line): TenantBound<Line>| async move { line.price },
        )
        .scope_bindings();
    // As a form's `authorize` and `rules` load it.
    route.get(
        "/loaded/{order:number}/lines/{line:sku}",
        |request: Request| async move {
            let line = TenantBound::<Line>::load(&request).await?;
            let same = TenantBound::<Line>::load_as(&request, "line").await?;
            laravel::Result::<String>::Ok(format!("{} {}", line.price, same.id))
        },
    );
    // Nothing in the route says whose line it is.
    route.get(
        "/lines/{line:sku}",
        |TenantBound(line): TenantBound<Line>| async move { line.price },
    );
    // Laravel only scopes a binding by default when the route names its key.
    route.get(
        "/unscoped/{order:number}/lines/{line}",
        |_: TenantBound<Order>, TenantBound(line): TenantBound<Line>| async move { line.price },
    );
    route.get(
        "/orders/{order:number}/strays/{stray:slug}",
        |_: TenantBound<Order>, TenantBound(stray): TenantBound<Stray>| async move { stray.slug },
    );
    // A central model that nothing scopes to the tenant's is taken as it is.
    route.get(
        "/unscoped/{order:number}/badges/{badge}",
        |_: TenantBound<Order>, badge: Badge| async move { badge.slug },
    );
}

fn shared(test: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("tc_{test}")))
}

fn app_for(test: &str, routes: fn(&mut Router)) -> Application {
    let url = url_or_unreachable();
    database_builder_on(&url, &with_database_name(&url, &shared(test)), |config| {
        config.mode = Mode::SingleDatabase;
    })
    .with_config(|config, _env| config.app.debug = true)
    .with_routing(move |routing, _config| {
        routing.routes(move |route: &mut Router| {
            let teams = find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) });
            route
                .middleware(InitializeTenancy::new(HeaderResolver::new(), teams))
                .group(routes);
        });
    })
    .create()
}

/// Whose rows are inserted first, which the databases tend to find first.
#[derive(Clone, Copy)]
enum First {
    Globex,
    Acme,
}

async fn with_orders<Fut: Future<Output = ()>>(test: &str, first: First, body: Fut) {
    let Some(url) = database_url(test) else {
        return;
    };
    Box::pin(with_database(&url, &shared(test), async {
        for sql in [
            "CREATE TABLE orders (id BIGINT PRIMARY KEY, tenant_id TEXT NOT NULL, \
             number TEXT NOT NULL)",
            "CREATE TABLE \"lines\" (id BIGINT PRIMARY KEY, order_id BIGINT NOT NULL, \
             sku TEXT NOT NULL, price TEXT NOT NULL)",
            "CREATE TABLE badges (id BIGINT PRIMARY KEY, slug TEXT NOT NULL)",
            "CREATE TABLE badge_order (badge_id BIGINT NOT NULL, order_id BIGINT NOT NULL)",
            "CREATE TABLE shipments (id BIGINT PRIMARY KEY, tenant_id TEXT NOT NULL, \
             order_id BIGINT NOT NULL, code TEXT NOT NULL)",
            "CREATE TABLE stages (id BIGINT PRIMARY KEY, slug TEXT NOT NULL, \
             order_id BIGINT NOT NULL)",
            "CREATE TABLE steps (id BIGINT PRIMARY KEY, tenant_id TEXT NOT NULL, \
             stage_id BIGINT NOT NULL, slug TEXT NOT NULL)",
            "CREATE TABLE remarks (id BIGINT PRIMARY KEY, line_id BIGINT NOT NULL, \
             slug TEXT NOT NULL)",
            "CREATE TABLE strays (id BIGINT PRIMARY KEY, slug TEXT NOT NULL)",
            "INSERT INTO badges VALUES (1, 'overdue'), (2, 'vip')",
            "INSERT INTO strays VALUES (1, 'cat')",
        ] {
            execute(sql).await;
        }
        let globex = [
            "INSERT INTO orders VALUES (1, 'globex', '1001')",
            "INSERT INTO \"lines\" VALUES (10, 1, 'A1', 'globex price'), (11, 1, 'B2', 'globex only')",
            "INSERT INTO remarks VALUES (1, 10, 'late'), (3, 10, 'theirs')",
            "INSERT INTO badge_order VALUES (1, 1)",
            // These two name Acme's order.
            "INSERT INTO shipments VALUES (1, 'globex', 2, 'S1'), (3, 'globex', 2, 'S2')",
            "INSERT INTO stages VALUES (1, 'pack', 1)",
            "INSERT INTO steps VALUES (1, 'globex', 1, 'tape')",
        ];
        let acme = [
            "INSERT INTO orders VALUES (2, 'acme', '1001')",
            "INSERT INTO \"lines\" VALUES (20, 2, 'A1', 'acme price')",
            "INSERT INTO remarks VALUES (2, 20, 'late')",
            "INSERT INTO badge_order VALUES (2, 2)",
            "INSERT INTO shipments VALUES (2, 'acme', 2, 'S1')",
            "INSERT INTO stages VALUES (2, 'pack', 2)",
            "INSERT INTO steps VALUES (2, 'acme', 2, 'tape')",
        ];
        let (before, after) = match first {
            First::Globex => (globex, acme),
            First::Acme => (acme, globex),
        };
        for sql in before.into_iter().chain(after) {
            execute(sql).await;
        }
        body.await;
    }))
    .await;
}

/// The response's status, and its body or the message of its error.
async fn get(app: &Application, tenant: &str, path: &str) -> (u16, String) {
    let response = app
        .get(path)
        .header("x-tenant", tenant)
        .header("accept", "application/json")
        .await;
    let status = response.status().as_u16();
    let body = if status == 200 {
        response.text()
    } else {
        response.json()["message"].as_str().unwrap().to_owned()
    };
    (status, body)
}

fn plain_app() -> Application {
    app_for("plain", plain_routes)
}

/// The framework would find Globex's order for each of these, and answer with its rows.
#[laravel::test(app = plain_app)]
async fn a_plain_child_of_a_tenant_model_is_refused(app: Application) {
    with_orders("plain", First::Globex, async {
        for path in [
            "/orders/1001/lines/A1",
            "/orders/1001/lines/B2",
            "/first/1001/lines/A1",
            "/bound/1001/lines/A1",
            "/results/1001/lines/A1",
            "/orders/1001/badges/overdue",
            "/orders/1001/badges/vip",
            "/orders/1001/stages/pack/steps/tape",
        ] {
            let (status, message) = get(&app, "acme", path).await;
            assert_eq!(status, 500, "{path}: {message}");
            assert!(message.contains("tenant_child!"), "{path}: {message}");
        }
        assert_eq!(
            get(&app, "acme", "/by-id/2/lines/A1").await,
            (200, "acme price".into())
        );
        assert_eq!(get(&app, "acme", "/by-id/2/lines/B2").await.0, 404);
        assert_eq!(get(&app, "acme", "/by-id/1/lines/A1").await.0, 404);
    })
    .await;
}

/// Each path, with what it responds to Acme: a body, or the status of its error.
const BOUND: [(&str, Result<&str, u16>); 15] = [
    ("/orders/1001/lines/A1", Ok("order 2, acme price")),
    ("/orders/1001/lines/B2", Err(404)),
    ("/orders/1001/lines/A1/remarks/late", Ok("remark 2")),
    ("/orders/1001/lines/A1/remarks/theirs", Err(404)),
    ("/orders/1001/badges/vip", Ok("vip")),
    ("/orders/1001/badges/overdue", Err(404)),
    ("/orders/1001/shipments/S1", Ok("shipment 2")),
    ("/orders/1001/shipments/S2", Err(404)),
    ("/orders/1001/stages/pack/steps/tape", Ok("stage 2, step 2")),
    ("/by-id/2/lines/20", Ok("acme price")),
    ("/by-id/2/lines/10", Err(404)),
    ("/by-id/1/lines/10", Err(404)),
    ("/loaded/1001/lines/A1", Ok("acme price 20")),
    ("/loaded/1001/lines/B2", Err(404)),
    ("/unscoped/1001/badges/1", Ok("overdue")),
];

async fn finds_the_tenants_children(app: &Application) {
    for (path, expected) in BOUND {
        let (status, body) = get(app, "acme", path).await;
        match expected {
            Ok(expected) => assert_eq!((status, &*body), (200, expected), "{path}"),
            Err(expected) => assert_eq!(status, expected, "{path}: {body}"),
        }
    }
    assert_eq!(
        get(app, "globex", "/orders/1001/lines/A1").await,
        (200, "order 1, globex price".into())
    );
}

fn globex_first_app() -> Application {
    app_for("globex_first", bound_routes)
}

#[laravel::test(app = globex_first_app)]
async fn a_tenant_child_is_found_when_the_other_tenants_were_inserted_first(app: Application) {
    with_orders(
        "globex_first",
        First::Globex,
        finds_the_tenants_children(&app),
    )
    .await;
}

fn acme_first_app() -> Application {
    app_for("acme_first", bound_routes)
}

#[laravel::test(app = acme_first_app)]
async fn a_tenant_child_is_found_when_they_were_inserted_first(app: Application) {
    with_orders("acme_first", First::Acme, finds_the_tenants_children(&app)).await;
}

fn unowned_app() -> Application {
    app_for("unowned", bound_routes)
}

/// Rather than a line of whichever tenant.
#[laravel::test(app = unowned_app)]
async fn a_tenant_child_with_no_tenant_parent_is_refused(app: Application) {
    with_orders("unowned", First::Globex, async {
        for (path, expected) in [
            ("/lines/A1", "no tenant column"),
            ("/unscoped/1001/lines/10", "no tenant column"),
            // A parent the handler binds, and no relationship to it: the framework's own error.
            (
                "/orders/1001/strays/cat",
                "no relationship connects `Stray` to `Order`",
            ),
        ] {
            let (status, message) = get(&app, "acme", path).await;
            assert_eq!(status, 500, "{path}: {message}");
            assert!(message.contains(expected), "{path}: {message}");
        }
    })
    .await;
}
