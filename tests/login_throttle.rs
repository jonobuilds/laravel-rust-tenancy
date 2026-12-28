//! Laravel's login throttling, `auth.attempt(..).throttle(limit)`, with tenants, and
//! `auth.validate(..)` on a route without a session. Since 0.6 the framework limits both without
//! being told to, to five attempts a minute.
//!
//! The framework counts attempts under the login and the client's address (an IPv6 client's `/64`
//! network, since 0.5) through `laravel::rate_limit`, which uses the default cache store. With a `TenantStore` default, that key is in the tenant's
//! segment, so each tenant counts its own attempts. With a plain default store (allowed in
//! single-database mode, and in database-per-tenant mode with `allow_shared_default_cache`), two
//! tenants' users with the same login share one count: failures on one tenant lock the other
//! tenant's user out, and a successful login on one tenant clears the other's count. The plain
//! store's tests pin that known limit.
//!
//! Each tenant has a user with the same two email addresses, and its own passwords.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::large_futures,
    missing_docs
)]

mod support;

use laravel::Application;
use laravel::auth::{Auth, Authenticatable, RememberToken};

use laravel::config::{Env, cache};
use laravel::hash::{Password, PasswordHash};
use laravel::http::middleware::Throttle;
use laravel::model::{self, model};
use laravel::rate_limit::Limit;
use laravel::routing::{Params, Router};
use laravel::testing::MakesHttpRequests;
use laravel::time::Timestamp;
use laravel_rust_tenancy::auth::{TenantUser, TenantUsers};
use laravel_rust_tenancy::middleware::InitializeTenancy;
use laravel_rust_tenancy::resolvers::{HeaderResolver, find_with};
use laravel_rust_tenancy::{Mode, TenantKey, belongs_to_tenant, tenancy};
use support::{
    PREFIX, Team, database_builder_on, database_url, execute, process_key, url_or_unreachable,
    with_database, with_database_name, with_keys,
};

const TEST_APP_KEY: &str = "base64:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
const THROTTLED: &str = "Too many login attempts";

#[model(hooks)]
#[derive(Authenticatable)]
pub struct User {
    pub id: i64,
    pub tenant_id: String,
    pub email: String,
    #[serde(skip)]
    pub password: PasswordHash,
    #[serde(skip)]
    pub remember_token: Option<RememberToken>,
}

belongs_to_tenant!(User, tenant_id);

impl TenantUser for User {
    fn user_tenant_key(&self) -> Option<&str> {
        Some(&self.tenant_id)
    }
}

/// The default cache store the application uses.
#[derive(Clone, Copy)]
enum Store {
    /// `tenancy-memory`: a `TenantStore`.
    Tenant,
    /// Laravel's in-memory store, which doesn't keep tenants apart.
    Plain,
}

fn routes(route: &mut Router) {
    let teams = find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) });
    route
        .middleware(InitializeTenancy::new(HeaderResolver::new(), teams))
        .group(|route| {
            // A login form's handler, throttled to two attempts a minute.
            route.get(
                "/attempt/{email}/{password}",
                |auth: Auth<User>, Params((email, password)): Params<(String, String)>| async move {
                    let user = auth
                        .attempt(&email, &Password::from(password))
                        .throttle(Limit::per_minute(2))
                        .await?;
                    Ok::<_, laravel::Error>(format!("{} of {}", user.email, user.tenant_id))
                },
            );
            // The same, with the framework's own limit.
            route.get(
                "/default/{email}/{password}",
                |auth: Auth<User>, Params((email, password)): Params<(String, String)>| async move {
                    let user = auth.attempt(&email, &Password::from(password)).await?;
                    Ok::<_, laravel::Error>(format!("{} of {}", user.email, user.tenant_id))
                },
            );
            // The HTTP limiter counts by the client's network too.
            route
                .get("/limited", async || "ok")
                .middleware(Throttle::per_minute(2));
        });
}

/// Routes without a session, as an API's login endpoint is.
fn stateless_routes(route: &mut Router) {
    let teams = find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) });
    route
        .middleware(InitializeTenancy::new(HeaderResolver::new(), teams))
        .group(|route| {
            route.get(
                "/validate/{email}/{password}",
                |auth: Auth<User>, Params((email, password)): Params<(String, String)>| async move {
                    let user = auth.validate(&email, &Password::from(password)).await?;
                    Ok::<_, laravel::Error>(user.map_or("nobody".to_owned(), |user| {
                        format!("{} of {}", user.email, user.tenant_id)
                    }))
                },
            );
        });
    route.get(
        "/central-validate/{email}/{password}",
        |auth: Auth<User>, Params((email, password)): Params<(String, String)>| async move {
            let user = auth.validate(&email, &Password::from(password)).await?;
            Ok::<_, laravel::Error>(user.map_or("nobody".to_owned(), |user| user.email))
        },
    );
}

fn central(test: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("throttle_{test}")))
}

fn keys(test: &str) -> [String; 2] {
    [
        process_key(&format!("throttle_{test}_a")),
        process_key(&format!("throttle_{test}_b")),
    ]
}

fn app(test: &str, mode: Mode, store: Store) -> Application {
    let url = url_or_unreachable();
    database_builder_on(
        &url,
        &with_database_name(&url, &central(test)),
        move |config| {
            config.mode = mode;
            config.allow_shared_default_cache = matches!(store, Store::Plain);
        },
    )
    .with_config(move |config, _env| {
        if matches!(store, Store::Plain) {
            config.cache.add_store("plain", cache::StoreConfig::Memory);
            config.cache.default = "plain".into();
        }
    })
    .replace_env(Env::from_iter([
        ("APP_ENV", "testing"),
        ("APP_KEY", TEST_APP_KEY),
    ]))
    .with_auth(|auth, _config| {
        auth.session::<TenantUsers<model::Users<User>>>();
    })
    .with_routing(|routing, _config| {
        routing.web(routes);
        routing.routes(stateless_routes);
    })
    .create()
}

async fn create_users_table() {
    execute(
        "CREATE TABLE users (id BIGSERIAL PRIMARY KEY, tenant_id TEXT NOT NULL, email TEXT NOT NULL, \
         password TEXT NOT NULL, remember_token TEXT)",
    )
    .await;
}

async fn insert_user(id: i64, tenant: &str, email: &str, password: &str) {
    let hash = laravel::hash::make(password).await.unwrap();
    laravel::db::default_connection()
        .unwrap()
        .query(support::q(
            "INSERT INTO users (id, tenant_id, email, password) VALUES ($1, $2, $3, $4)",
        ))
        .bind(id)
        .bind(tenant)
        .bind(email)
        .bind(hash.0)
        .statement()
        .await
        .unwrap();
}

/// Seeds `tenant`'s users, with ids starting at `first`: `lockout@example.test` and
/// `clear@example.test`, both with the password `right-{tenant}`.
async fn seed_tenant(tenant: &str, first: i64) {
    let password = format!("right-{tenant}");
    insert_user(first, tenant, "lockout@example.test", &password).await;
    insert_user(first + 1, tenant, "clear@example.test", &password).await;
}

/// Runs `body` with both tenants' users seeded, in `mode`, and the tenants' keys.
async fn with_users<F, Fut>(test: &str, mode: Mode, body: F)
where
    F: FnOnce([String; 2]) -> Fut,
    Fut: Future<Output = ()>,
{
    let Some(url) = database_url(test) else {
        return;
    };
    with_database(&url, &central(test), async {
        let keys = keys(test);
        if mode == Mode::SingleDatabase {
            create_users_table().await;
            seed_tenant(&keys[0], 1).await;
            seed_tenant(&keys[1], 3).await;
            Box::pin(body(keys)).await;
        } else {
            with_keys(&url, keys.to_vec(), |teams| async move {
                for team in &teams {
                    tenancy::run(team, async {
                        create_users_table().await;
                        seed_tenant(&team.0, 1).await;
                    })
                    .await
                    .unwrap();
                }
                Box::pin(body(keys)).await;
            })
            .await;
        }
    })
    .await;
}

/// One login attempt on `tenant`: its body, whatever the status.
async fn attempt(app: &Application, tenant: &str, email: &str, password: &str) -> String {
    app.get(format!("/attempt/{email}/{password}"))
        .header("x-tenant", tenant)
        // A JSON client gets the validation errors in the body, rather than a redirect back.
        .header("accept", "application/json")
        .await
        .text()
}

/// What two tenants' throttles did: whether failures on `a` locked out `b`'s user, and whether a
/// successful login on `b` cleared `a`'s count.
struct Shared {
    lockout: bool,
    cleared: bool,
}

async fn shared(app: &Application, [a, b]: &[String; 2]) -> Shared {
    // Two failures on `a` use up the address's two attempts there.
    for _ in 0..2 {
        let failed = attempt(app, a, "lockout@example.test", "wrong").await;
        assert!(!failed.contains(THROTTLED), "{failed}");
    }
    let third = attempt(app, a, "lockout@example.test", "wrong").await;
    assert!(third.contains(THROTTLED), "{third}");
    let on_b = attempt(app, b, "lockout@example.test", &format!("right-{b}")).await;
    let lockout = on_b.contains(THROTTLED);
    if !lockout {
        assert_eq!(on_b, format!("lockout@example.test of {b}"));
    }

    // One failure on `a`, then a successful login on `b`, then another failure on `a`. Only if
    // `b`'s login cleared `a`'s count is a third attempt on `a` let through.
    let failed = attempt(app, a, "clear@example.test", "wrong").await;
    assert!(!failed.contains(THROTTLED), "{failed}");
    let on_b = attempt(app, b, "clear@example.test", &format!("right-{b}")).await;
    assert_eq!(on_b, format!("clear@example.test of {b}"));
    let failed = attempt(app, a, "clear@example.test", "wrong").await;
    assert!(!failed.contains(THROTTLED), "{failed}");
    let third = attempt(app, a, "clear@example.test", "wrong").await;
    let cleared = !third.contains(THROTTLED);

    Shared { lockout, cleared }
}

// --- A `TenantStore` default: each tenant counts its own attempts. ---

fn db_tenant_app() -> Application {
    app("dt", Mode::Database, Store::Tenant)
}

#[laravel::test(app = db_tenant_app)]
async fn throttled_logins_count_per_tenant_with_a_tenant_store_per_tenant_database(
    app: Application,
) {
    with_users("dt", Mode::Database, |keys| async move {
        let shared = shared(&app, &keys).await;
        assert!(
            !shared.lockout,
            "failures on one tenant locked out the other"
        );
        assert!(
            !shared.cleared,
            "a login on one tenant cleared the other's count"
        );
    })
    .await;
}

fn single_tenant_app() -> Application {
    app("st", Mode::SingleDatabase, Store::Tenant)
}

#[laravel::test(app = single_tenant_app)]
async fn throttled_logins_count_per_tenant_with_a_tenant_store_single_database(app: Application) {
    with_users("st", Mode::SingleDatabase, |keys| async move {
        let shared = shared(&app, &keys).await;
        assert!(
            !shared.lockout,
            "failures on one tenant locked out the other"
        );
        assert!(
            !shared.cleared,
            "a login on one tenant cleared the other's count"
        );
    })
    .await;
}

// --- A plain default store: the known limit. ---

fn db_plain_app() -> Application {
    app("dp", Mode::Database, Store::Plain)
}

#[laravel::test(app = db_plain_app)]
async fn known_limit_throttled_logins_are_shared_with_a_plain_store_per_tenant_database(
    app: Application,
) {
    with_users("dp", Mode::Database, |keys| async move {
        let shared = shared(&app, &keys).await;
        assert!(shared.lockout);
        assert!(shared.cleared);
    })
    .await;
}

fn single_plain_app() -> Application {
    app("sp", Mode::SingleDatabase, Store::Plain)
}

#[laravel::test(app = single_plain_app)]
async fn known_limit_throttled_logins_are_shared_with_a_plain_store_single_database(
    app: Application,
) {
    with_users("sp", Mode::SingleDatabase, |keys| async move {
        let shared = shared(&app, &keys).await;
        assert!(shared.lockout);
        assert!(shared.cleared);
    })
    .await;
}

// --- The framework's own limit, five attempts a minute, on `attempt` and `validate`. ---

/// Whether five failures on `a` through `route` lock out `b`'s user, and whether `b`'s login
/// clears `a`'s count.
async fn shared_by_default(app: &Application, [a, b]: &[String; 2], route: &str) -> Shared {
    let attempt = async |tenant: &str, email: &str, password: &str| {
        let response = app
            .get(format!("/{route}/{email}/{password}"))
            .header("x-tenant", tenant)
            .header("accept", "application/json")
            .await;
        (response.status().as_u16(), response.text())
    };
    let right = format!("right-{b}");
    for _ in 0..5 {
        let (status, body) = attempt(a, "lockout@example.test", "wrong").await;
        assert_ne!(status, 429, "{body}");
    }
    let (status, _) = attempt(a, "lockout@example.test", &format!("right-{a}")).await;
    assert_eq!(status, 429);
    let (status, body) = attempt(b, "lockout@example.test", &right).await;
    let lockout = status == 429;
    assert!(
        lockout || body == format!("lockout@example.test of {b}"),
        "{body}"
    );

    for _ in 0..4 {
        attempt(a, "clear@example.test", "wrong").await;
    }
    let (status, body) = attempt(b, "clear@example.test", &right).await;
    assert_eq!(status, 200, "{body}");
    attempt(a, "clear@example.test", "wrong").await;
    let (status, _) = attempt(a, "clear@example.test", "wrong").await;
    let cleared = status != 429;
    Shared { lockout, cleared }
}

/// Each tenant has its own count with a `TenantStore`, and with the shared-store opt-out they
/// share one.
async fn the_frameworks_own_limit(route: &str, mode: Mode) {
    for (store, own) in [(Store::Tenant, true), (Store::Plain, false)] {
        let letter = if mode == Mode::Database { "d" } else { "s" };
        let test = format!("own_{}{letter}{}", &route[..1], u8::from(own));
        let app = &app(&test, mode, store);
        // The limit gives an attempt back every 12 seconds, and hashing is slow in a debug build.
        app.travel_to("2026-12-27T09:00:00Z".parse::<Timestamp>().unwrap());
        let shared = app
            .scope(async || {
                let mut found = None;
                with_users(&test, mode, |keys| {
                    let found = &mut found;
                    async move { *found = Some(shared_by_default(app, &keys, route).await) }
                })
                .await;
                found
            })
            .await;
        // `None` when the test has no database.
        if let Some(shared) = shared {
            assert_eq!(shared.lockout, !own, "{test}");
            assert_eq!(shared.cleared, !own, "{test}");
        }
    }
}

#[tokio::test]
async fn attempts_are_limited_per_tenant_by_default_per_tenant_database() {
    the_frameworks_own_limit("default", Mode::Database).await;
}

#[tokio::test]
async fn attempts_are_limited_per_tenant_by_default_single_database() {
    the_frameworks_own_limit("default", Mode::SingleDatabase).await;
}

#[tokio::test]
async fn validations_are_limited_per_tenant_by_default_per_tenant_database() {
    the_frameworks_own_limit("validate", Mode::Database).await;
}

#[tokio::test]
async fn validations_are_limited_per_tenant_by_default_single_database() {
    the_frameworks_own_limit("validate", Mode::SingleDatabase).await;
}

// --- IPv6 clients are counted by their `/64` network, in each tenant's own count. ---

/// Two addresses of one network, and one of another.
const NEIGHBOURS: [&str; 2] = ["2001:db8:1:1::1", "2001:db8:1:1:ffff::2"];
const ELSEWHERE: &str = "2001:db8:1:2::1";

async fn ipv6_networks_are_counted_per_tenant(app: &Application, [a, b]: &[String; 2]) {
    let limited = async |tenant: &str, ip: &str| {
        app.get("/limited")
            .header("x-tenant", tenant)
            .with_ip(ip.parse::<std::net::IpAddr>().unwrap())
            .await
            .status()
            .as_u16()
    };
    // One network's addresses share a tenant's count.
    assert_eq!(limited(a, NEIGHBOURS[0]).await, 200);
    assert_eq!(limited(a, NEIGHBOURS[1]).await, 200);
    assert_eq!(limited(a, NEIGHBOURS[0]).await, 429);
    assert_eq!(limited(a, NEIGHBOURS[1]).await, 429);
    assert_eq!(limited(a, ELSEWHERE).await, 200);
    // The same addresses have a count of their own in another tenant.
    assert_eq!(limited(b, NEIGHBOURS[0]).await, 200);
    assert_eq!(limited(b, NEIGHBOURS[1]).await, 200);
    assert_eq!(limited(b, NEIGHBOURS[0]).await, 429);

    // So with login attempts.
    let attempt = async |tenant: &str, ip: &str, password: &str| {
        app.get(format!("/attempt/lockout@example.test/{password}"))
            .header("x-tenant", tenant)
            .header("accept", "application/json")
            .with_ip(ip.parse::<std::net::IpAddr>().unwrap())
            .await
            .text()
    };
    for ip in NEIGHBOURS {
        let failed = attempt(a, ip, "wrong").await;
        assert!(!failed.contains(THROTTLED), "{failed}");
    }
    let right = attempt(a, NEIGHBOURS[0], &format!("right-{a}")).await;
    assert!(right.contains(THROTTLED), "{right}");
    let right = attempt(b, NEIGHBOURS[0], &format!("right-{b}")).await;
    assert_eq!(right, format!("lockout@example.test of {b}"));
}

fn db_ipv6_app() -> Application {
    app("d6", Mode::Database, Store::Tenant)
}

#[laravel::test(app = db_ipv6_app)]
async fn ipv6_networks_are_counted_per_tenant_per_tenant_database(app: Application) {
    with_users("d6", Mode::Database, |keys| async move {
        ipv6_networks_are_counted_per_tenant(&app, &keys).await;
    })
    .await;
}

fn single_ipv6_app() -> Application {
    app("s6", Mode::SingleDatabase, Store::Tenant)
}

#[laravel::test(app = single_ipv6_app)]
async fn ipv6_networks_are_counted_per_tenant_single_database(app: Application) {
    with_users("s6", Mode::SingleDatabase, |keys| async move {
        ipv6_networks_are_counted_per_tenant(&app, &keys).await;
    })
    .await;
}

// --- `Auth::validate` without a session: the user is looked up in the tenant. ---

async fn validate_finds_the_tenants_user(app: &Application, [a, b]: &[String; 2]) {
    let validate = async |tenant: &str, password: &str| {
        let response = app
            .get(format!("/validate/clear@example.test/{password}"))
            .header("x-tenant", tenant)
            .await;
        assert!(
            response.headers().get("set-cookie").is_none(),
            "a route without a session"
        );
        response.assert_ok().text()
    };
    for (tenant, other) in [(a, b), (b, a)] {
        assert_eq!(
            validate(tenant, &format!("right-{tenant}")).await,
            format!("clear@example.test of {tenant}")
        );
        // The same address with the other tenant's password is that tenant's user, not this one's.
        assert_eq!(validate(tenant, &format!("right-{other}")).await, "nobody");
    }
    // Outside a tenant there's no user to find, whoever's password it is.
    for tenant in [a, b] {
        let found = app
            .get(format!(
                "/central-validate/clear@example.test/right-{tenant}"
            ))
            .await;
        assert_eq!(found.assert_ok().text(), "nobody");
    }
}

fn db_validate_app() -> Application {
    app("dv", Mode::Database, Store::Tenant)
}

#[laravel::test(app = db_validate_app)]
async fn validate_without_a_session_finds_the_tenants_user_per_tenant_database(app: Application) {
    with_users("dv", Mode::Database, |keys| async move {
        validate_finds_the_tenants_user(&app, &keys).await;
    })
    .await;
}

fn single_validate_app() -> Application {
    app("sv", Mode::SingleDatabase, Store::Tenant)
}

#[laravel::test(app = single_validate_app)]
async fn validate_without_a_session_finds_the_tenants_user_single_database(app: Application) {
    with_users("sv", Mode::SingleDatabase, |keys| async move {
        validate_finds_the_tenants_user(&app, &keys).await;
    })
    .await;
}
