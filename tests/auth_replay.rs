//! F1 follow-up: replaying authentication across tenants, with Laravel's real session guard.
//!
//! - Database per tenant: user 1 exists in both tenants, with different passwords and remember
//!   tokens.
//! - Single database: one `users` table with a `tenant_id` column. Tenant A's user is 1, and
//!   tenant B's is 2.
//!
//! F1b (these single-database replays) is fixed by `TenantUsers` and `EnsureUserBelongsToTenant`.

// Tests stay async so `#[laravel::test]` runs them inside the application's context. Their
// futures hold the framework's query futures, which are large; boxing them would only add noise.
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use laravel::Application;
use laravel::auth::{Auth, Authenticatable, Authenticate, RememberToken, RequestGuard};
use laravel::config::Env;
use laravel::hash::{Password, PasswordHash};
use laravel::http::Request;
use laravel::model::{self, model};
use laravel::routing::{Params, Router};
use laravel::testing::MakesHttpRequests;
use laravel_rust_tenancy::auth::{EnsureUserBelongsToTenant, TenantUser, TenantUsers};
use laravel_rust_tenancy::middleware::{BindSessionToTenant, InitializeTenancy};
use laravel_rust_tenancy::resolvers::{HeaderResolver, find_with};
use laravel_rust_tenancy::{Mode, TenantKey, belongs_to_tenant, tenancy};
use support::{
    PREFIX, Team, database_builder_on, database_url, execute, process_key, url_or_unreachable,
    with_database, with_database_name, with_keys,
};

const TEST_APP_KEY: &str = "base64:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";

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

/// An application's API-token guard: `Authorization: Bearer <token>` looked up in `api_tokens`.
/// A guard the package doesn't know, unlike the framework's own tokens in `tests/api_auth.rs`.
#[derive(Debug, Clone, Copy)]
struct TokenGuard;

impl RequestGuard for TokenGuard {
    type User = User;

    async fn user(&self, request: &mut Request) -> laravel::Result<Option<User>> {
        let Some(token) = request
            .header("authorization")
            .and_then(|value| value.strip_prefix("Bearer "))
        else {
            return Ok(None);
        };
        let user_id = laravel::db::default_connection()?
            .query(support::q(
                "SELECT user_id FROM api_tokens WHERE token = $1",
            ))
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

/// Which tenancy layers an application uses.
#[derive(Clone, Copy)]
struct Layers {
    /// `BindSessionToTenant`.
    bind_session: bool,
    /// `TenantUsers` around the session guard's provider.
    scoped_provider: bool,
    /// `EnsureUserBelongsToTenant`.
    ensure_user: bool,
}

const ALL_LAYERS: Layers = Layers {
    bind_session: true,
    scoped_provider: true,
    ensure_user: true,
};

fn session_routes(route: &mut Router) {
    // Logs in the user with this email, remembered.
    route.get(
        "/login/{email}",
        |auth: Auth<User>, Params(email): Params<String>| async move {
            let user = User::query()
                .filter(User::email.eq(email))
                .first()
                .await?
                .expect("a seeded user");
            auth.login(&user).remember(true).await?;
            Ok::<_, laravel::Error>("logged in")
        },
    );
    // Logs in with a password, as a login form would.
    route.get(
        "/attempt/{email}/{password}",
        |auth: Auth<User>, Params((email, password)): Params<(String, String)>| async move {
            let user = auth.attempt(&email, &Password::from(password)).await?;
            Ok::<_, laravel::Error>(describe(Some(user)))
        },
    );
    route.get("/me", |auth: Auth<User>| async move {
        Ok::<_, laravel::Error>(describe(auth.user().await?))
    });
}

fn token_routes(route: &mut Router) {
    route.get("/api/me", |request: Request| async move {
        Ok::<_, laravel::Error>(describe(request.user::<User>().await?))
    });
}

fn routes(layers: Layers) -> impl FnOnce(&mut Router) + 'static {
    move |route: &mut Router| {
        let teams = find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) });
        // Central sign-in, for the middleware-only test: in single-database mode an unscoped
        // provider can't write a remember token inside a tenant scope.
        route.get(
            "/central-login/{email}",
            |auth: Auth<User>, Params(email): Params<String>| async move {
                let user = User::query()
                    .filter(User::email.eq(email))
                    .first()
                    .await?
                    .expect("a seeded user");
                auth.login(&user).remember(true).await?;
                Ok::<_, laravel::Error>("logged in centrally")
            },
        );
        let tenant = route.middleware(InitializeTenancy::new(HeaderResolver::new(), teams));
        let tenant = if layers.bind_session {
            tenant.middleware(BindSessionToTenant)
        } else {
            tenant
        };
        tenant.group(move |route| {
            // Session guard: auth runs inside the handler, and the check after it.
            if layers.ensure_user {
                route
                    .middleware(EnsureUserBelongsToTenant::<User>::new())
                    .group(session_routes);
            } else {
                session_routes(route);
            }
            // Token guard: Authenticate::via, then the check.
            let api = route.middleware(Authenticate::via::<TokenGuard>());
            if layers.ensure_user {
                api.middleware(EnsureUserBelongsToTenant::<User>::new())
                    .group(token_routes);
            } else {
                api.group(token_routes);
            }
        });
    }
}

fn app(central: &str, mode: Mode, layers: Layers) -> Application {
    let url = url_or_unreachable();
    database_builder_on(&url, &with_database_name(&url, central), move |config| {
        config.mode = mode;
    })
    .replace_env(Env::from_iter([
        ("APP_ENV", "testing"),
        ("APP_KEY", TEST_APP_KEY),
    ]))
    .with_auth(move |auth, _config| {
        if layers.scoped_provider {
            auth.session::<TenantUsers<model::Users<User>>>();
        } else {
            auth.session::<model::Users<User>>();
        }
    })
    .with_services(|app| {
        app.instance(TokenGuard);
    })
    .with_routing(move |routing, _config| {
        routing.web(routes(layers));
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

async fn insert_token(token: &str, user_id: i64) {
    laravel::db::default_connection()
        .unwrap()
        .query(support::q(
            "INSERT INTO api_tokens (token, user_id) VALUES ($1, $2)",
        ))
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
    app(&single_central(test), Mode::SingleDatabase, ALL_LAYERS)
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

        // The package's 403, not a CSRF failure: Laravel Rust 0.3 marks only its own token
        // mismatch with `X-CSRF-Error`.
        app.get("/me")
            .header("x-tenant", B)
            .with_cookies_from(&login)
            .await
            .assert_status(403)
            .assert_header_missing("x-csrf-error");
    })
    .await;
}

fn single_app_rem() -> Application {
    single_app("rem")
}

#[laravel::test(app = single_app_rem)]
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

        // TenantUsers only resolves tenant B's users on B, so the cookie logs no one in.
        replay.assert_status(200).assert_see("guest");
    })
    .await;
}

fn single_app_login() -> Application {
    single_app("login")
}

#[laravel::test(app = single_app_login)]
async fn single_db_a_user_from_tenant_a_cannot_log_in_on_tenant_b(app: Application) {
    with_single_users("login", async {
        let attempt = app
            .get("/attempt/a@acme.test/secret-a")
            .header("x-tenant", B)
            .await;

        // TenantUsers only finds tenant B's users on B.
        assert_ne!(attempt.status(), 200, "logged in as: {}", attempt.text());
    })
    .await;
}

fn single_app_tok() -> Application {
    single_app("tok")
}

#[laravel::test(app = single_app_tok)]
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

        // Rejected by EnsureUserBelongsToTenant: the token's user belongs to tenant A.
        replay.assert_status(403);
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
    // `EnsureUserBelongsToTenant` stays on: it must do nothing in this mode.
    app(
        &per_tenant_central(test),
        Mode::Database,
        Layers {
            bind_session: false,
            scoped_provider: false,
            ensure_user: true,
        },
    )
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

// ---------------------------------------------------------------------------------------------
// Each layer on its own, and the same email in two tenants.
// ---------------------------------------------------------------------------------------------

fn same_email_app() -> Application {
    single_app("same")
}

#[laravel::test(app = same_email_app)]
async fn the_same_email_in_two_tenants_logs_each_user_into_their_own_tenant_only(app: Application) {
    let Some(url) = database_url("same_email") else {
        return;
    };
    with_database(&url, &single_central("same"), async {
        create_users_table().await;
        insert_user(1, A, "same@example.test", "password-acme").await;
        insert_user(2, B, "same@example.test", "password-globex").await;

        app.get("/attempt/same@example.test/password-acme")
            .header("x-tenant", A)
            .await
            .assert_status(200)
            .assert_see("same@example.test of acme");
        app.get("/attempt/same@example.test/password-globex")
            .header("x-tenant", B)
            .await
            .assert_status(200)
            .assert_see("same@example.test of globex");

        // Each password only works on its own tenant.
        let crossed = app
            .get("/attempt/same@example.test/password-acme")
            .header("x-tenant", B)
            .await;
        assert_ne!(crossed.status(), 200, "{}", crossed.text());
        let crossed = app
            .get("/attempt/same@example.test/password-globex")
            .header("x-tenant", A)
            .await;
        assert_ne!(crossed.status(), 200, "{}", crossed.text());
    })
    .await;
}

/// The middleware without the scoped provider: it alone must catch a replayed remember-me
/// cookie.
fn middleware_only_app() -> Application {
    app(
        &single_central("mw"),
        Mode::SingleDatabase,
        Layers {
            bind_session: true,
            scoped_provider: false,
            ensure_user: true,
        },
    )
}

#[laravel::test(app = middleware_only_app)]
async fn the_middleware_alone_rejects_a_remember_cookie_replay(app: Application) {
    with_single_users("mw", async {
        let login = app.get("/central-login/a@acme.test").await;
        login.assert_status(200);
        let remember = login.cookie("remember_web").expect("a remember cookie");

        let replay = app
            .get("/me")
            .header("x-tenant", B)
            .cookie("remember_web", &remember)
            .await;
        replay.assert_status(403);

        // The user was logged out: the cookie no longer works anywhere.
        app.get("/me")
            .header("x-tenant", A)
            .cookie("remember_web", &remember)
            .await
            .assert_status(200)
            .assert_see("guest");
    })
    .await;
}
