//! F1 follow-up: replaying authentication across tenants, with Laravel's real session guard.
//!
//! - Database per tenant: user 1 exists in both tenants, with different passwords and remember
//!   tokens.
//! - Single database: one `users` table with a `tenant_id` column. Tenant A's user is 1, and
//!   tenant B's is 2.
//!
//! Tests marked `#[ignore = "F1 follow-up: .."]` assert the safe behaviour and fail today. They
//! are reported in `REVIEW.md` before being fixed.

// Tests stay async so `#[laravel::test]` runs them inside the application's context. Their
// futures hold the framework's query futures, which are large; boxing them would only add noise.
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use laravel::Application;
use laravel::auth::{Auth, Authenticatable, RememberToken, RequestGuard};
use laravel::config::Env;
use laravel::hash::{Password, PasswordHash};
use laravel::http::Request;
use laravel::model::{self, model};
use laravel::routing::Router;
use laravel::testing::MakesHttpRequests;
use laravel_tenancy::middleware::{BindSessionToTenant, InitializeTenancy};
use laravel_tenancy::resolvers::{HeaderResolver, find_with};
use laravel_tenancy::{Mode, TenantKey, tenancy};
use support::{
    PREFIX, Team, database_builder_on, database_url, execute, process_key, url_or_unreachable,
    with_database, with_database_name, with_keys,
};

const TEST_APP_KEY: &str = "base64:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";

#[model]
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

/// An application's API-token guard: `Authorization: Bearer <token>` looked up in `api_tokens`.
/// Laravel Rust has no token guard of its own, so this stands in for the typical one.
#[derive(Debug, Clone, Copy)]
struct TokenGuard;

impl RequestGuard for TokenGuard {
    type User = User;

    async fn user(&self, request: &Request) -> laravel::Result<Option<User>> {
        let Some(token) = request
            .header("authorization")
            .and_then(|value| value.strip_prefix("Bearer "))
        else {
            return Ok(None);
        };
        let user_id = laravel::db::default_connection()?
            .query("SELECT user_id FROM api_tokens WHERE token = $1")
            .bind(token)
            .scalar::<i64>()
            .await?;
        match user_id {
            Some(id) => User::find(id).await,
            None => Ok(None),
        }
    }
}

fn describe(user: Option<User>) -> String {
    user.map_or_else(
        || "guest".to_owned(),
        |user| format!("{} of {}", user.email, user.tenant_id),
    )
}

fn routes(bind: bool) -> impl FnOnce(&mut Router) + 'static {
    move |route: &mut Router| {
        let teams = find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) });
        let group = |route: &mut Router| {
            // Logs in the user with this email, remembered.
            route.get("/login/{email}", |auth: Auth<User>, laravel::routing::Params(email): laravel::routing::Params<String>| async move {
                let user = User::query().filter(User::email.eq(email)).first().await?.expect("a seeded user");
                auth.login(&user).remember(true).await?;
                Ok::<_, laravel::Error>("logged in")
            });
            // Logs in with a password, as a login form would.
            route.get(
                "/attempt/{email}/{password}",
                |auth: Auth<User>,
                 laravel::routing::Params((email, password)): laravel::routing::Params<(
                    String,
                    String,
                )>| async move {
                    let user = auth.attempt(&email, &Password::from(password)).await?;
                    Ok::<_, laravel::Error>(describe(Some(user)))
                },
            );
            route.get("/me", |auth: Auth<User>| async move {
                Ok::<_, laravel::Error>(describe(auth.user().await?))
            });
            route.get("/api/me", |request: Request| async move {
                Ok::<_, laravel::Error>(describe(TokenGuard.user(&request).await?))
            });
        };
        if bind {
            route
                .middleware(InitializeTenancy::new(HeaderResolver::new(), teams))
                .middleware(BindSessionToTenant)
                .group(group);
        } else {
            route
                .middleware(InitializeTenancy::new(HeaderResolver::new(), teams))
                .group(group);
        }
    }
}

fn app(central: &str, mode: Mode, bind: bool) -> Application {
    let url = url_or_unreachable();
    database_builder_on(&url, &with_database_name(&url, central), move |config| {
        config.mode = mode;
    })
    .replace_env(Env::from_iter([
        ("APP_ENV", "testing"),
        ("APP_KEY", TEST_APP_KEY),
    ]))
    .with_auth(|auth, _config| {
        auth.session::<model::Users<User>>();
    })
    .with_routing(move |routing, _config| {
        routing.web(routes(bind));
    })
    .create()
}

async fn create_users_table() {
    execute(
        "CREATE TABLE users (id BIGSERIAL PRIMARY KEY, tenant_id TEXT NOT NULL, email TEXT NOT NULL, \
         password TEXT NOT NULL, remember_token TEXT)",
    )
    .await;
    execute("CREATE TABLE api_tokens (token TEXT PRIMARY KEY, user_id BIGINT NOT NULL)").await;
}

async fn insert_user(id: i64, tenant: &str, email: &str, password: &str) {
    let hash = laravel::hash::make(password).await.unwrap();
    laravel::db::default_connection()
        .unwrap()
        .query("INSERT INTO users (id, tenant_id, email, password) VALUES ($1, $2, $3, $4)")
        .bind(id)
        .bind(tenant)
        .bind(email)
        .bind(hash.0)
        .statement()
        .await
        .unwrap();
}

async fn insert_token(token: &str, user_id: i64) {
    laravel::db::default_connection()
        .unwrap()
        .query("INSERT INTO api_tokens (token, user_id) VALUES ($1, $2)")
        .bind(token)
        .bind(user_id)
        .statement()
        .await
        .unwrap();
}

// ---------------------------------------------------------------------------------------------
// Single database: one users table.
// ---------------------------------------------------------------------------------------------

const A: &str = "acme";
const B: &str = "globex";

fn single_central(test: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("auth_s_{test}")))
}

fn single_app(test: &str) -> Application {
    app(&single_central(test), Mode::SingleDatabase, true)
}

async fn with_single_users<Fut: Future<Output = ()>>(test: &str, body: Fut) {
    let Some(url) = database_url(test) else {
        return;
    };
    with_database(&url, &single_central(test), async {
        create_users_table().await;
        insert_user(1, A, "a@acme.test", "secret-a").await;
        insert_user(2, B, "b@globex.test", "secret-b").await;
        insert_token("token-a", 1).await;
        Box::pin(body).await;
    })
    .await;
}

fn single_app_sess() -> Application {
    single_app("sess")
}

#[laravel::test(app = single_app_sess)]
async fn single_db_session_replay_is_rejected_by_session_binding(app: Application) {
    with_single_users("sess", async {
        let login = app.get("/login/a@acme.test").header("x-tenant", A).await;
        login.assert_status(200);
        app.get("/me")
            .header("x-tenant", A)
            .with_cookies_from(&login)
            .await
            .assert_see("a@acme.test of acme");

        app.get("/me")
            .header("x-tenant", B)
            .with_cookies_from(&login)
            .await
            .assert_status(403);
    })
    .await;
}

fn single_app_rem() -> Application {
    single_app("rem")
}

#[laravel::test(app = single_app_rem)]
#[ignore = "F1 follow-up: a remember-me cookie from tenant A logs in on tenant B (single database)"]
async fn single_db_remember_cookie_replay_is_rejected(app: Application) {
    with_single_users("rem", async {
        let login = app.get("/login/a@acme.test").header("x-tenant", A).await;
        let remember = login.cookie("remember_web").expect("a remember cookie");

        // Only the remember cookie: tenant B starts a fresh session, bound to B, and the guard
        // logs in from the cookie.
        let replay = app
            .get("/me")
            .header("x-tenant", B)
            .cookie("remember_web", &remember)
            .await;

        // Safe behaviour: a guest. Today: tenant A's user, on tenant B.
        replay.assert_status(200).assert_see("guest");
    })
    .await;
}

fn single_app_login() -> Application {
    single_app("login")
}

#[laravel::test(app = single_app_login)]
#[ignore = "F1 follow-up: tenant A's user can log in with a password on tenant B (single database)"]
async fn single_db_a_user_from_tenant_a_cannot_log_in_on_tenant_b(app: Application) {
    with_single_users("login", async {
        let attempt = app
            .get("/attempt/a@acme.test/secret-a")
            .header("x-tenant", B)
            .await;

        // Safe behaviour: refused. Today: logged in as tenant A's user on tenant B's host.
        assert_ne!(attempt.status(), 200, "logged in as: {}", attempt.text());
    })
    .await;
}

fn single_app_tok() -> Application {
    single_app("tok")
}

#[laravel::test(app = single_app_tok)]
#[ignore = "F1 follow-up: tenant A's API token authenticates on tenant B (single database)"]
async fn single_db_api_token_replay_is_rejected(app: Application) {
    with_single_users("tok", async {
        app.get("/api/me")
            .header("x-tenant", A)
            .header("authorization", "Bearer token-a")
            .await
            .assert_see("a@acme.test of acme");

        let replay = app
            .get("/api/me")
            .header("x-tenant", B)
            .header("authorization", "Bearer token-a")
            .await;

        // Safe behaviour: a guest. Today: tenant A's user, on tenant B.
        replay.assert_status(200).assert_see("guest");
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// Database per tenant: user 1 in each tenant, different passwords and remember tokens.
// ---------------------------------------------------------------------------------------------

fn per_tenant_central(test: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("auth_d_{test}")))
}

fn per_tenant_keys(test: &str) -> Vec<String> {
    vec![
        process_key(&format!("auth_{test}_a")),
        process_key(&format!("auth_{test}_b")),
    ]
}

/// Without `BindSessionToTenant`, to see what the guard alone does.
fn per_tenant_unbound_app(test: &str) -> Application {
    app(&per_tenant_central(test), Mode::Database, false)
}

async fn with_per_tenant_users<F, Fut>(test: &str, body: F)
where
    F: FnOnce(Vec<Team>) -> Fut,
    Fut: Future<Output = ()>,
{
    let Some(url) = database_url(test) else {
        return;
    };
    with_database(&url, &per_tenant_central(test), async {
        with_keys(&url, per_tenant_keys(test), |teams| async move {
            for (team, email, password) in [
                (&teams[0], "a@acme.test", "secret-a"),
                (&teams[1], "b@globex.test", "secret-b"),
            ] {
                tenancy::run(team, async {
                    create_users_table().await;
                    insert_user(1, &team.0, email, password).await;
                    insert_token("token-1", 1).await;
                })
                .await
                .unwrap();
            }
            Box::pin(body(teams)).await;
        })
        .await;
    })
    .await;
}

fn per_tenant_app_psess() -> Application {
    per_tenant_unbound_app("psess")
}

#[laravel::test(app = per_tenant_app_psess)]
async fn per_tenant_session_replay_fails_the_guards_fingerprint_even_unbound(app: Application) {
    with_per_tenant_users("psess", |teams| async move {
        let (a, b) = (&teams[0].0, &teams[1].0);
        let login = app.get("/login/a@acme.test").header("x-tenant", a).await;
        login.assert_status(200);

        // Same user ID in tenant B, but a different password hash, so the session's fingerprint
        // doesn't match and the guard treats the request as a guest.
        app.get("/me")
            .header("x-tenant", b)
            .with_cookies_from(&login)
            .await
            .assert_see("guest");
    })
    .await;
}

fn per_tenant_app_prem() -> Application {
    per_tenant_unbound_app("prem")
}

#[laravel::test(app = per_tenant_app_prem)]
async fn per_tenant_remember_cookie_replay_fails_the_token_check(app: Application) {
    with_per_tenant_users("prem", |teams| async move {
        let (a, b) = (&teams[0].0, &teams[1].0);
        let login = app.get("/login/a@acme.test").header("x-tenant", a).await;
        let remember = login.cookie("remember_web").expect("a remember cookie");

        app.get("/me")
            .header("x-tenant", b)
            .cookie("remember_web", &remember)
            .await
            .assert_see("guest");
    })
    .await;
}

fn per_tenant_app_ptok() -> Application {
    per_tenant_unbound_app("ptok")
}

#[laravel::test(app = per_tenant_app_ptok)]
async fn per_tenant_api_tokens_resolve_in_the_tenants_own_database(app: Application) {
    with_per_tenant_users("ptok", |teams| async move {
        // Each tenant has its own `token-1` for its own user 1: the guard reads the tenant's
        // database, so the same token string means a different user per tenant.
        let b = &teams[1].0;
        app.get("/api/me")
            .header("x-tenant", b)
            .header("authorization", "Bearer token-1")
            .await
            .assert_see(&format!("b@globex.test of {b}"));
    })
    .await;
}
