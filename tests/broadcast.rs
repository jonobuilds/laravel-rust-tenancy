//! Tenant-scoped broadcasting: channel names, events dispatched in a tenant scope, and the
//! authorisation route's refusal of another tenant's channels, in both modes.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(clippy::unused_async)]

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};

use laravel::Application;
use laravel::broadcast::{self as framework, Broadcast, Channel, Channels};
use laravel::config::Env;
use laravel::config::broadcasting::Reverb;
use laravel::event::Event;
use laravel::routing::{Params, Router};
use laravel::testing::MakesHttpRequests;
use laravel_rust_tenancy::broadcast::{self, AuthorizeTenantChannels};
use laravel_rust_tenancy::middleware::InitializeTenancy;
use laravel_rust_tenancy::resolvers::{SubdomainResolver, find_with};
use laravel_rust_tenancy::{
    Mode, TenancyConfig, TenancyError, TenancyServiceProvider, Tenant, TenantKey, tenancy,
};

#[derive(Clone, Debug)]
struct Team(String);

impl Tenant for Team {
    fn tenant_key(&self) -> String {
        self.0.clone()
    }
}

/// An event broadcast on the current tenant's channels.
#[derive(Event)]
#[event(broadcast)]
pub struct OrderShipped {
    /// The order, in the channel name.
    pub order_id: i64,
}

impl Broadcast for OrderShipped {
    fn broadcast_on(&self) -> laravel::Result<Vec<Channel>> {
        Ok(vec![
            broadcast::private(&format!("orders.{}", self.order_id))?,
            broadcast::presence("room")?,
        ])
    }
}

/// How many times an authorisation handler ran: it must never run for a refused channel.
static HANDLED: AtomicUsize = AtomicUsize::new(0);

fn tenant_routes(known: &'static [&'static str]) -> impl FnOnce(&mut Router) + 'static {
    move |route: &mut Router| {
        let teams = find_with(move |key: TenantKey| {
            let found = known.contains(&key.as_str()).then(|| Team(key.into()));
            async move { Ok(found) }
        });
        route
            .middleware(InitializeTenancy::new(SubdomainResolver::new(), teams))
            .middleware(AuthorizeTenantChannels)
            .group(|route| {
                let mut channels = Channels::default();
                channels.private(
                    &broadcast::pattern("orders.{order}"),
                    |Params((tenant, order)): Params<(String, i64)>| async move {
                        HANDLED.fetch_add(1, Ordering::SeqCst);
                        // The tenant segment reached the handler only after the middleware.
                        Ok(tenancy::current_key().as_deref() == Some(tenant.as_str()) && order > 0)
                    },
                );
                // A pattern that isn't a tenant one: unreachable through this route.
                channels.private("orders.{order}", || async {
                    HANDLED.fetch_add(1, Ordering::SeqCst);
                    true
                });
                route.post("/broadcasting/auth", channels);
            });
    }
}

fn reverb(config: &mut laravel::config::Config) {
    config.broadcasting.default = "reverb".into();
    config
        .broadcasting
        .add_connection("reverb", Reverb::new("app", "key", "secret"));
}

fn single_app() -> Application {
    Application::configure()
        .with_config(|config, _env| support::tenant_cache_store(config))
        .replace_env(Env::from_iter([("APP_ENV", "testing")]))
        .with_providers(|providers| {
            providers.add(TenancyServiceProvider);
        })
        .with_config(|config, _env| {
            reverb(config);
            let tenancy = config.section_mut::<TenancyConfig>();
            tenancy.mode = Mode::SingleDatabase;
            tenancy.central_domains = vec!["example.test".into()];
        })
        .with_routing(|routing, _config| {
            routing.routes(tenant_routes(&["acme", "globex"]));
        })
        .create()
}

async fn subscribe(app: &Application, host: &str, channel: Option<&str>) -> u16 {
    let mut form = vec![("socket_id", "1234.5678")];
    if let Some(channel) = channel {
        form.push(("channel_name", channel));
    }
    app.post(format!("http://{host}/broadcasting/auth"))
        .form(form)
        .await
        .status()
        .as_u16()
}

/// The helper builds names from the validated key, and only inside a tenant scope.
#[laravel::test(app = single_app)]
async fn channel_names_come_from_the_current_tenant(_app: Application) {
    let outside = broadcast::channel_name("orders.42").unwrap_err();
    assert!(matches!(
        outside.downcast_ref(),
        Some(TenancyError::NoTenant)
    ));
    assert!(broadcast::private("orders.42").is_err());

    tenancy::run(&Team("acme".into()), async {
        assert_eq!(
            broadcast::channel_name("orders.42").unwrap(),
            "tenant.acme.orders.42"
        );
        assert_eq!(
            broadcast::private("orders.42").unwrap().name(),
            "tenant.acme.orders.42"
        );
        for bad in ["", ".x", "x.", "a..b", "a b", "a/b", "ü"] {
            assert!(broadcast::channel_name(bad).is_err(), "{bad:?}");
        }
        // Central code inside the tenant's request has no tenant channels.
        let central = tenancy::central(async { broadcast::channel_name("x") }).await;
        assert!(central.is_err());
    })
    .await
    .unwrap();
}

/// An event dispatched in a tenant scope goes to that tenant's channels only; outside a scope
/// its `broadcast_on` fails, so nothing is broadcast.
#[laravel::test(app = single_app)]
async fn events_go_to_the_dispatching_tenants_channels(_app: Application) {
    let broadcasts = framework::fake();
    for key in ["acme", "globex"] {
        Box::pin(tenancy::run(&Team(key.into()), async {
            OrderShipped { order_id: 7 }.dispatch().await
        }))
        .await
        .unwrap()
        .unwrap();
    }
    let sent = broadcasts.broadcasted::<OrderShipped>();
    assert_eq!(sent.len(), 2);
    assert_eq!(
        sent[0].channels,
        ["private-tenant.acme.orders.7", "presence-tenant.acme.room"]
    );
    assert_eq!(
        sent[1].channels,
        [
            "private-tenant.globex.orders.7",
            "presence-tenant.globex.room"
        ]
    );

    assert!(OrderShipped { order_id: 8 }.dispatch().await.is_err());
    assert_eq!(broadcasts.broadcasted::<OrderShipped>().len(), 2);
}

/// The authorisation route grants the tenant's own channel, and refuses (before any handler)
/// another tenant's, a central one, a public one, and a request with no channel.
#[laravel::test(app = single_app)]
async fn authorisation_refuses_another_tenants_channels(app: Application) {
    authorisation_checks(&app, "acme", "globex").await;
}

async fn authorisation_checks(app: &Application, own: &str, other: &str) {
    let host = format!("{own}.example.test");
    let before = HANDLED.load(Ordering::SeqCst);
    assert_eq!(
        subscribe(app, &host, Some(&format!("private-tenant.{own}.orders.42"))).await,
        200
    );
    assert_eq!(HANDLED.load(Ordering::SeqCst), before + 1);

    for refused in [
        format!("private-tenant.{other}.orders.42"),
        format!("presence-tenant.{other}.orders.42"),
        "private-orders.42".to_owned(),
        format!("tenant.{own}.orders.42"),
        format!("private-tenant.{own}"),
        format!("private-tenant.{}.orders.42", own.to_uppercase()),
        format!("private-encrypted-tenant.{own}.orders.42"),
        format!("private-tenant.{own}x.orders.42"),
    ] {
        assert_eq!(
            subscribe(app, &host, Some(&refused)).await,
            403,
            "{refused}"
        );
    }
    assert_eq!(subscribe(app, &host, None).await, 403);
    assert_eq!(
        HANDLED.load(Ordering::SeqCst),
        before + 1,
        "a refused channel reached a handler"
    );

    // No tenant: the tenant route isn't there for an unknown host or a central domain.
    assert_eq!(
        subscribe(
            app,
            "initech.example.test",
            Some("private-tenant.initech.orders.1")
        )
        .await,
        404
    );
    assert_eq!(
        subscribe(
            app,
            "example.test",
            Some(&format!("private-tenant.{own}.orders.1"))
        )
        .await,
        404
    );
}

fn database_mode_app() -> Application {
    support::database_builder(&support::url_or_unreachable(), |tenancy| {
        tenancy.central_domains = vec!["example.test".into()];
    })
    .with_config(|config, _env| reverb(config))
    .with_routing(|routing, _config| {
        // The tenants `with_tenants` makes: a finder that knows every `tenancy_test` key.
        routing.routes(|route: &mut Router| {
            let teams = find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) });
            route
                .middleware(InitializeTenancy::new(SubdomainResolver::new(), teams))
                .middleware(AuthorizeTenantChannels)
                .group(|route| {
                    let mut channels = Channels::default();
                    channels.private(
                        &broadcast::pattern("orders.{order}"),
                        |Params((_tenant, order)): Params<(String, i64)>| async move {
                            HANDLED.fetch_add(1, Ordering::SeqCst);
                            Ok(order > 0)
                        },
                    );
                    route.post("/broadcasting/auth", channels);
                });
        });
    })
    .create()
}

/// Database per tenant, on every driver: the same refusals, and a tenant that isn't ready is
/// refused before the channel is looked at.
#[laravel::test(app = database_mode_app)]
async fn authorisation_in_database_mode(app: Application) {
    let Some(url) = support::database_url("broadcast_authorisation_in_database_mode") else {
        return;
    };
    support::with_tenants(&url, &["bcown", "bcother"], |teams| async move {
        let (own, other) = (teams[0].0.clone(), teams[1].0.clone());
        let host = format!("{own}.example.test");
        let before = HANDLED.load(Ordering::SeqCst);
        assert_eq!(
            subscribe(
                &app,
                &host,
                Some(&format!("private-tenant.{own}.orders.42"))
            )
            .await,
            200
        );
        assert_eq!(
            subscribe(
                &app,
                &host,
                Some(&format!("private-tenant.{other}.orders.42"))
            )
            .await,
            403
        );
        assert_eq!(HANDLED.load(Ordering::SeqCst), before + 1);

        // A tenant with no database yet: not ready, refused before any channel check.
        let unready = support::unique_key("bcnone");
        assert_eq!(
            subscribe(
                &app,
                &format!("{unready}.example.test"),
                Some(&format!("private-tenant.{unready}.orders.1"))
            )
            .await,
            503
        );
        assert_eq!(HANDLED.load(Ordering::SeqCst), before + 1);
    })
    .await;
}
