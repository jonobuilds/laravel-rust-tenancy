//! Laravel Rust 0.4's request guard fallbacks (`Authenticate::via::<G>().or::<G2>()`,
//! `.or_session()`, `.optional()`), the optional extractor `Option<Authenticated<User>>`, and the
//! new authentication events, with the package's tenant guard: `TenantUsers` as the session
//! guard's provider, `BindSessionToTenant`, and `EnsureUserBelongsToTenant` after `Authenticate`.
//!
//! - Single database: the fallback guard's user goes through `EnsureUserBelongsToTenant` like the
//!   first guard's, so another tenant's API token is refused (`403`), with `.optional()` too.
//! - Database per tenant: each tenant's tokens are in its own database, so another tenant's
//!   token finds no one there.
//! - Event listeners run inline, inside the tenant's scope.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::large_futures,
    missing_docs
)]

mod support;

use std::sync::Mutex;

use laravel::Application;
use laravel::auth::{
    Auth, Authenticatable, Authenticate, Authenticated, RememberToken, RequestGuard,
};
use laravel::config::Env;
use laravel::event::Event;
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

/// Authenticates no one, so the fallback decides.
#[derive(Debug, Clone, Copy)]
struct NoGuard;

impl RequestGuard for NoGuard {
    type User = User;

    async fn user(&self, _request: &mut Request) -> laravel::Result<Option<User>> {
        Ok(None)
    }
}

/// `Authorization: Bearer <token>`, looked up in `api_tokens` on the default connection.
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

/// What the authentication events' listeners saw: `(event, scope, user's tenant)`.
static HEARD: Mutex<Vec<(String, String, String)>> = Mutex::new(Vec::new());

fn hear(event: &str, user: &User) {
    let scope = tenancy::checked_key()
        .ok()
        .flatten()
        .unwrap_or_else(|| "central".to_owned());
    HEARD
        .lock()
        .unwrap()
        .push((event.to_owned(), scope, user.tenant_id.clone()));
}

/// The events heard for `tenant`'s users.
fn heard(tenant: &str) -> Vec<(String, String)> {
    HEARD
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, _, user)| user == tenant)
        .map(|(event, scope, _)| (event.clone(), scope.clone()))
        .collect()
}

async fn me(user: Option<Authenticated<User>>) -> String {
    user.map_or_else(
        || "guest".to_owned(),
        |user| format!("{} of {}", user.email, user.tenant_id),
    )
}

fn routes(route: &mut Router) {
    let teams = find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) });
    route
        .middleware(InitializeTenancy::new(HeaderResolver::new(), teams))
        .middleware(BindSessionToTenant)
        .group(|route| {
            route
                .middleware(EnsureUserBelongsToTenant::<User>::new())
                .group(|route| {
                    route.get(
                        "/login/{email}",
                        |auth: Auth<User>, Params(email): Params<String>| async move {
                            let user = User::query()
                                .filter(User::email.eq(email))
                                .first()
                                .await?
                                .expect("a seeded user");
                            auth.login(&user).await?;
                            Ok::<_, laravel::Error>("logged in")
                        },
                    );
                    route.get(
                        "/attempt/{email}/{password}",
                        |auth: Auth<User>,
                         Params((email, password)): Params<(String, String)>| async move {
                            let user = auth.attempt(&email, &Password::from(password)).await?;
                            Ok::<_, laravel::Error>(format!("{} of {}", user.email, user.tenant_id))
                        },
                    );
                });
            route
                .middleware(Authenticate::via::<NoGuard>().or::<TokenGuard>())
                .middleware(EnsureUserBelongsToTenant::<User>::new())
                .group(|route| {
                    route.get("/or/me", me);
                });
            route
                .middleware(Authenticate::via::<TokenGuard>().optional())
                .middleware(EnsureUserBelongsToTenant::<User>::new())
                .group(|route| {
                    route.get("/optional/me", me);
                });
            route
                .middleware(Authenticate::via::<TokenGuard>().or_session())
                .middleware(EnsureUserBelongsToTenant::<User>::new())
                .group(|route| {
                    route.get("/or-session/me", me);
                });
        });
}

fn central(test: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("guard_{test}")))
}

fn keys(test: &str) -> [String; 2] {
    [
        process_key(&format!("guard_{test}_a")),
        process_key(&format!("guard_{test}_b")),
    ]
}

fn app(test: &str, mode: Mode) -> Application {
    let url = url_or_unreachable();
    database_builder_on(
        &url,
        &with_database_name(&url, &central(test)),
        move |config| {
            config.mode = mode;
        },
    )
    .replace_env(Env::from_iter([
        ("APP_ENV", "testing"),
        ("APP_KEY", TEST_APP_KEY),
    ]))
    .with_auth(|auth, _config| {
        auth.session::<TenantUsers<model::Users<User>>>();
    })
    .with_events(|events, _config| {
        use laravel::auth::events::{LoggedIn, LoginFailed, UserAuthenticated};
        events.listen(async |event: Event<LoggedIn<User>>| hear("logged in", &event.user));
        events.listen(async |event: Event<UserAuthenticated<User>>| {
            hear("authenticated", &event.user);
        });
        events.listen(async |event: Event<LoginFailed<User>>| {
            if let Some(user) = &event.user {
                hear("failed", user);
            }
        });
    })
    .with_services(|app| {
        app.instance(NoGuard);
        app.instance(TokenGuard);
    })
    .with_routing(|routing, _config| {
        routing.web(routes);
    })
    .create()
}

async fn create_tables() {
    execute(
        "CREATE TABLE users (id BIGSERIAL PRIMARY KEY, tenant_id TEXT NOT NULL, email TEXT NOT NULL, \
         password TEXT NOT NULL, remember_token TEXT)",
    )
    .await;
    execute("CREATE TABLE api_tokens (token TEXT PRIMARY KEY, user_id BIGINT NOT NULL)").await;
}

async fn insert_user(id: i64, tenant: &str, token: &str) {
    let hash = laravel::hash::make(&format!("right-{tenant}"))
        .await
        .unwrap();
    let connection = laravel::db::default_connection().unwrap();
    connection
        .query(support::q(
            "INSERT INTO users (id, tenant_id, email, password) VALUES ($1, $2, $3, $4)",
        ))
        .bind(id)
        .bind(tenant)
        .bind(format!("user@{tenant}.test"))
        .bind(hash.0)
        .statement()
        .await
        .unwrap();
    connection
        .query(support::q(
            "INSERT INTO api_tokens (token, user_id) VALUES ($1, $2)",
        ))
        .bind(token)
        .bind(id)
        .statement()
        .await
        .unwrap();
}

/// Runs `body` with each tenant's user seeded, with the API tokens `token-a` and `token-b`.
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
            create_tables().await;
            insert_user(1, &keys[0], "token-a").await;
            insert_user(2, &keys[1], "token-b").await;
            Box::pin(body(keys)).await;
        } else {
            with_keys(&url, keys.to_vec(), |teams| async move {
                for (team, token) in teams.iter().zip(["token-a", "token-b"]) {
                    tenancy::run(team, async {
                        create_tables().await;
                        insert_user(1, &team.0, token).await;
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

async fn get(app: &Application, path: &str, tenant: &str, token: Option<&str>) -> (u16, String) {
    let mut request = app.get(path).header("x-tenant", tenant);
    if let Some(token) = token {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    let response = request.await;
    (response.status().as_u16(), response.text())
}

/// What a tenant's own token, and the other tenant's token, get on each guarded route.
async fn tokens(app: &Application, [a, b]: &[String; 2], foreign: u16) {
    let own = format!("user@{a}.test of {a}");
    for path in ["/or/me", "/optional/me", "/or-session/me"] {
        assert_eq!(
            get(app, path, a, Some("token-a")).await,
            (200, own.clone()),
            "{path}"
        );
        let (status, body) = get(app, path, b, Some("token-a")).await;
        assert!(!body.contains(a.as_str()), "{path}: {body}");
        // `.optional()` lets a token that finds no one through as a guest.
        let expected = if path == "/optional/me" && foreign == 401 {
            200
        } else {
            foreign
        };
        assert_eq!(status, expected, "{path}: {body}");
    }
    assert_eq!(
        get(app, "/optional/me", b, None).await,
        (200, "guest".to_owned())
    );
    assert_eq!(get(app, "/or/me", b, None).await.0, 401);
}

/// A session from tenant `a`, sent to `b` on the `or_session` route, isn't `a`'s user there.
async fn sessions(app: &Application, [a, b]: &[String; 2]) {
    let login = app
        .get(format!("/login/user@{a}.test"))
        .header("x-tenant", a)
        .await;
    login.assert_status(200);
    app.get("/or-session/me")
        .header("x-tenant", a)
        .with_cookies_from(&login)
        .await
        .assert_status(200)
        .assert_see(&format!("user@{a}.test of {a}"));
    let replay = app
        .get("/or-session/me")
        .header("x-tenant", b)
        .with_cookies_from(&login)
        .await;
    assert_ne!(replay.status(), 200, "{}", replay.text());
}

/// Each event's listener ran in the scope of the tenant whose user it was.
async fn events(app: &Application, [a, _b]: &[String; 2]) {
    let failed = app
        .get(format!("/attempt/user@{a}.test/wrong"))
        .header("x-tenant", a)
        .header("accept", "application/json")
        .await;
    assert_ne!(failed.status(), 200);
    let heard = heard(a);
    for event in ["logged in", "authenticated", "failed"] {
        assert!(
            heard.iter().any(|(heard, _)| heard == event),
            "{event} wasn't heard: {heard:?}"
        );
    }
    assert!(
        heard.iter().all(|(_, scope)| scope == a),
        "a listener ran outside the tenant: {heard:?}"
    );
}

fn single_app() -> Application {
    app("single", Mode::SingleDatabase)
}

#[laravel::test(app = single_app)]
async fn guard_fallbacks_and_auth_events_stay_in_the_tenant_single_database(app: Application) {
    with_users("single", Mode::SingleDatabase, |keys| async move {
        tokens(&app, &keys, 403).await;
        sessions(&app, &keys).await;
        events(&app, &keys).await;
    })
    .await;
}

fn per_tenant_app() -> Application {
    app("db", Mode::Database)
}

#[laravel::test(app = per_tenant_app)]
async fn guard_fallbacks_and_auth_events_stay_in_the_tenant_per_tenant_database(app: Application) {
    with_users("db", Mode::Database, |keys| async move {
        tokens(&app, &keys, 401).await;
        sessions(&app, &keys).await;
        events(&app, &keys).await;
    })
    .await;
}
