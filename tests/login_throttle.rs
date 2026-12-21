//! Laravel Rust 0.4's login throttling, `auth.attempt(..).throttle(limit)`, with tenants.
//!
//! The framework counts attempts under `login:{login}|{ip}` through `laravel::rate_limit`, which
//! uses the default cache store. With a `TenantStore` default, that key is in the tenant's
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
use laravel::model::{self, model};
use laravel::rate_limit::Limit;
use laravel::routing::{Params, Router};
use laravel::testing::MakesHttpRequests;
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
        });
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
