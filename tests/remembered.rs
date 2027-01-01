//! `resolvers::remember`: requests load their tenant once for a while, and nothing else does.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use laravel::Application;
use laravel::testing::MakesHttpRequests as _;
use laravel_rust_tenancy::middleware::InitializeTenancy;
use laravel_rust_tenancy::resolvers::{HeaderResolver, find_with, forget, remember};
use laravel_rust_tenancy::{Mode, TenantKey, Tenants, tenancy};
use support::{Team, database_builder, unreachable_url};

/// How often the finder was asked for each application's tenant, and whether it exists.
struct Row {
    loads: AtomicUsize,
    exists: AtomicBool,
}

impl Row {
    const fn new() -> Self {
        Self {
            loads: AtomicUsize::new(0),
            exists: AtomicBool::new(true),
        }
    }

    fn loads(&self) -> usize {
        self.loads.load(Ordering::SeqCst)
    }
}

fn app(row: &'static Row, lifetime: Duration) -> Application {
    let finder = remember(
        find_with(move |key: TenantKey| async move {
            row.loads.fetch_add(1, Ordering::SeqCst);
            Ok(row.exists.load(Ordering::SeqCst).then(|| Team(key.into())))
        }),
        lifetime,
    );
    let directory = finder.clone();
    database_builder(&unreachable_url(), |config| {
        config.mode = Mode::SingleDatabase;
    })
    .with_services(move |app| {
        app.instance(Tenants::new(directory));
    })
    .with_routing(move |routing, _config| {
        routing.routes(move |route| {
            route
                .middleware(InitializeTenancy::new(HeaderResolver::new(), finder))
                .group(|route| {
                    route.get("/", || async { tenancy::require_key() });
                });
        });
    })
    .create()
}

async fn status(app: &Application, key: &str) -> u16 {
    app.get("/").header("x-tenant", key).await.status().as_u16()
}

static KEPT: Row = Row::new();

fn kept_app() -> Application {
    app(&KEPT, Duration::from_secs(600))
}

#[laravel::test(app = kept_app)]
async fn requests_load_a_tenant_once_until_its_forgotten(app: Application) {
    let acme = TenantKey::parse("acme").unwrap();
    for _ in 0..3 {
        assert_eq!(status(&app, "acme").await, 200);
    }
    assert_eq!(KEPT.loads(), 1);
    // Another tenant is loaded for itself.
    app.get("/")
        .header("x-tenant", "globex")
        .await
        .assert_see("globex");
    assert_eq!(KEPT.loads(), 2);

    // The directory always loads.
    let tenants = laravel::resolve::<Tenants>().await.unwrap();
    KEPT.exists.store(false, Ordering::SeqCst);
    assert!(tenants.find(&acme).await.unwrap().is_none());

    assert_eq!(status(&app, "acme").await, 200);
    forget(&acme);
    assert_eq!(status(&app, "acme").await, 404);

    // A missing tenant isn't remembered: it's found as soon as it exists.
    KEPT.exists.store(true, Ordering::SeqCst);
    assert_eq!(status(&app, "acme").await, 200);
}

static BRIEF: Row = Row::new();

fn brief_app() -> Application {
    app(&BRIEF, Duration::from_millis(50))
}

#[laravel::test(app = brief_app)]
async fn a_tenant_is_loaded_again_once_its_time_is_over(app: Application) {
    assert_eq!(status(&app, "acme").await, 200);
    BRIEF.exists.store(false, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(status(&app, "acme").await, 404);
}
