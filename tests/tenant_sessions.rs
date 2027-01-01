//! `sessions_in_tenant_database`: each tenant's sessions are rows in its own database, and central
//! ones in the central database. On the driver `TENANCY_TEST_DRIVER` selects.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::large_futures,
    missing_docs
)]

mod support;

use laravel::Application;
use laravel::config::session;
use laravel::session::Session;
use laravel::testing::MakesHttpRequests as _;
use laravel_rust_tenancy::middleware::{BindSessionToTenant, InitializeTenancy};
use laravel_rust_tenancy::resolvers::{HeaderResolver, find_with};
use laravel_rust_tenancy::{TenancyError, TenantKey, Unresolved, tenancy};

use support::{PREFIX, Team, process_key, url_or_unreachable, with_database, with_database_name};

fn central(label: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("sess_{label}")))
}

/// An application whose tenant is known before the session starts, or, with `late`, after it.
fn app_with(label: &'static str, late: bool) -> Application {
    let url = url_or_unreachable();
    let central_url = if support::database_url("tenant_sessions").is_some() {
        with_database_name(&url, &central(label))
    } else {
        url.clone()
    };
    let tenancy = || {
        InitializeTenancy::new(
            HeaderResolver::new(),
            find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) }),
        )
        .unresolved(Unresolved::Central)
    };
    support::database_builder_on(&url, &central_url, |tenancy| {
        tenancy.sessions_in_tenant_database = true;
    })
    .with_config(|config, _| {
        config.session.driver = session::Driver::Database;
        config.session.connection = None;
    })
    .replace_env(laravel::config::Env::from_iter([
        ("APP_ENV", "testing"),
        (
            "APP_KEY",
            "base64:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=",
        ),
    ]))
    .with_middleware(move |middleware, _| {
        if !late {
            middleware.web(|web| {
                web.prepend(tenancy());
            });
        }
    })
    .with_routing(move |routing, _| {
        routing.web(move |route| {
            let routes = |route: &mut laravel::routing::Router| {
                route.get("/put", |session: Session| async move {
                    session.put(
                        "who",
                        tenancy::current_key().unwrap_or_else(|| "central".into()),
                    );
                    "put"
                });
                route.get("/who", |session: Session| async move {
                    session
                        .get::<String>("who")
                        .unwrap_or_else(|| "nobody".into())
                });
            };
            if late {
                route.middleware(tenancy()).group(routes);
            } else {
                route.middleware(BindSessionToTenant).group(routes);
            }
        });
    })
    .create()
}

fn app() -> Application {
    app_with("ok", false)
}

fn late_app() -> Application {
    app_with("late", true)
}

const SESSIONS: &str = "CREATE TABLE sessions (id VARCHAR(255) PRIMARY KEY, user_id BIGINT, \
                        ip_address VARCHAR(45), user_agent TEXT, payload TEXT NOT NULL, \
                        last_activity BIGINT NOT NULL)";

async fn count() -> String {
    support::scalar("SELECT CAST(count(*) AS CHAR(9)) FROM sessions")
        .await
        .trim()
        .to_owned()
}

#[laravel::test(app = app)]
async fn each_tenants_sessions_are_in_its_own_database(app: Application) {
    let Some(url) = support::database_url("tenant_sessions") else {
        return;
    };
    with_database(&url, &central("ok"), async {
        // As the framework's own migration makes it on each driver.
        support::execute(&ddl()).await;
        let keys = vec![process_key("sess_a"), process_key("sess_b")];
        support::with_keys(&url, keys, |teams| async move {
            for team in &teams {
                Box::pin(tenancy::run(team, support::execute(&ddl())))
                    .await
                    .unwrap();
            }
            let (a, b) = (&teams[0], &teams[1]);
            let put = app.get("/put").header("X-Tenant", &a.0).await;
            put.assert_ok();
            app.get("/who")
                .header("X-Tenant", &a.0)
                .with_cookies_from(&put)
                .await
                .assert_see(&a.0);
            assert_eq!(count().await, "0", "nothing central");
            assert_eq!(Box::pin(tenancy::run(a, count())).await.unwrap(), "1");

            // The other tenant's database, and the central one, have no such session.
            for other in [Some(&b.0), None] {
                let mut request = app.get("/who").with_cookies_from(&put);
                if let Some(key) = other {
                    request = request.header("X-Tenant", key);
                }
                request.await.assert_ok().assert_see("nobody");
            }
            let central = app.get("/put").await;
            app.get("/who")
                .with_cookies_from(&central)
                .await
                .assert_see("central");
            assert_eq!(Box::pin(tenancy::run(a, count())).await.unwrap(), "1");
        })
        .await;
    })
    .await;
}

fn ddl() -> String {
    if support::driver() == support::TestDriver::Postgres {
        SESSIONS.replace("last_activity BIGINT", "last_activity TIMESTAMPTZ")
    } else {
        SESSIONS.to_owned()
    }
}

/// A session read before the tenant was known is another database's: the request fails.
#[laravel::test(app = late_app)]
async fn a_session_that_started_first_is_refused(app: Application) {
    let Some(url) = support::database_url("tenant_sessions_late") else {
        return;
    };
    with_database(&url, &central("late"), async {
        support::execute(&ddl()).await;
        support::with_keys(&url, vec![process_key("sess_lt")], |teams| async move {
            let refused = app.get("/put").header("X-Tenant", &teams[0].0).await;
            refused.assert_status(500);
            app.get("/put").await.assert_ok();
        })
        .await;
    })
    .await;
}

/// A pinned session connection would keep every session there, so the two don't go together.
#[test]
fn a_pinned_session_connection_is_refused_at_boot() {
    let app = support::database_builder(&support::unreachable_url(), |tenancy| {
        tenancy.sessions_in_tenant_database = true;
    })
    .with_config(|config, _| {
        config.session.driver = session::Driver::Database;
        config.session.connection = Some(support::CENTRAL.into());
    })
    .create();
    let error = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(app.boot())
        .unwrap_err();
    assert!(
        matches!(
            error.downcast_ref::<TenancyError>(),
            Some(TenancyError::TenantSessions { .. })
        ),
        "{error}"
    );
}
