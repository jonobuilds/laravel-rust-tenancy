//! Laravel Rust 0.6's two-factor authentication and password confirmation, with tenants: signing
//! in, enabling, recovery codes and disabling through [`TenantUsers`], what a session of one
//! tenant can do on another, whose attempts are counted, and what an impersonation or a login
//! handoff does about a user's second factor. In both modes, on the driver `TENANCY_TEST_DRIVER`
//! selects.
//!
//! Both tenants have a user with the same email address and a password of their own. Per tenant
//! database both are user 1; in a single database they're users 1 and 2.

#![allow(
    clippy::large_futures,
    clippy::struct_excessive_bools,
    clippy::too_many_lines,
    missing_docs
)]

mod support;

use std::sync::Mutex;

use laravel::Application;
use laravel::auth::{
    self, Auth, Authenticatable, Authenticate, RememberToken, RequirePassword, TwoFactor,
    TwoFactorAuthenticatable as _, TwoFactorCredentials,
};
use laravel::config::{Env, cache, session};
use laravel::crypt::Encrypted;
use laravel::hash::{Password, PasswordHash};
use laravel::http::{Json, Redirect, Request};
use laravel::model::{self, create, model};
use laravel::routing::{Params, Router};
use laravel::session::Session;
use laravel::testing::{MakesConsoleRequests as _, MakesHttpRequests as _, TestResponse};
use laravel::time::{Timestamp, ToSpan as _};
use laravel_rust_tenancy::auth::{EnsureUserBelongsToTenant, TenantUser, TenantUsers};
use laravel_rust_tenancy::handoff::{self, Handoff};
use laravel_rust_tenancy::impersonation::{self, Impersonation};
use laravel_rust_tenancy::middleware::{BindSessionToTenant, InitializeTenancy};
use laravel_rust_tenancy::models::TenantModel as _;
use laravel_rust_tenancy::resolvers::{HeaderResolver, find_with};
use laravel_rust_tenancy::{Mode, TenantKey, Tenants, belongs_to_tenant, tenancy};
use serde_json::{Value, json};
use support::{
    PREFIX, Team, database_builder_on, database_url, process_key, url_or_unreachable,
    with_database, with_database_name, with_keys,
};

const APP_KEY: &str = "base64:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
const EMAIL: &str = "user@example.test";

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
    #[serde(skip)]
    pub two_factor: Option<Encrypted<TwoFactorCredentials>>,
}

belongs_to_tenant!(User, tenant_id);

impl TenantUser for User {
    fn user_tenant_key(&self) -> Option<&str> {
        Some(&self.tenant_id)
    }
}

/// The application's choices.
#[derive(Clone, Copy)]
struct Setup {
    label: &'static str,
    mode: Mode,
    /// `BindSessionToTenant`.
    bind: bool,
    /// `TenantUsers` around `model::Users`, as single-database mode needs.
    scoped: bool,
    /// The opt-out: a default cache store that doesn't keep tenants apart.
    shared_cache: bool,
    /// The framework's default session driver, instead of one server-side store for every tenant.
    cookie_sessions: bool,
}

const fn setup(label: &'static str, mode: Mode) -> Setup {
    Setup {
        label,
        mode,
        bind: true,
        scoped: true,
        shared_cache: false,
        cookie_sessions: false,
    }
}

async fn find_user(id: String) -> laravel::Result<Option<User>> {
    let Ok(id) = id.parse::<i64>() else {
        return Ok(None);
    };
    User::for_tenant()?.filter(User::id.eq(id)).first().await
}

#[auth::page(two_factor_challenge)]
async fn show_challenge(two_factor: TwoFactor<User>) -> laravel::Result<String> {
    let user = two_factor.challenged_user().await?;
    Ok(user.map_or("nobody".to_owned(), |user| {
        format!("a code for {}", user.tenant_id)
    }))
}

async fn me(auth: Auth<User>, session: Session) -> laravel::Result<String> {
    let user = auth.user().await?;
    let who = user.map_or("guest".to_owned(), |user| {
        format!("{} of {}", user.id, user.tenant_id)
    });
    Ok(match impersonation::current(&session) {
        Some(by) => format!("{who}, impersonated by {}", by.started_by),
        None => who,
    })
}

async fn home() -> &'static str {
    "home"
}

async fn login(auth: Auth<User>, Json(form): Json<Value>) -> laravel::Result<&'static str> {
    let password = Password::from(form["password"].as_str().unwrap_or_default().to_owned());
    auth.attempt(EMAIL, &password)
        .remember(form["remember"] == true)
        .await?;
    Ok("signed in")
}

fn code_of(form: &Value) -> Password {
    Password::from(form["code"].as_str().unwrap_or_default().to_owned())
}

fn password_of(form: &Value) -> Password {
    Password::from(form["password"].as_str().unwrap_or_default().to_owned())
}

fn tenant_routes(route: &mut Router) {
    route.get("/me", me);
    route.get("/home", home);
    route.post("/login", login);
    route.post(
        "/logout",
        |auth: Auth<User>| async move { auth.logout().await },
    );
    route.get("/two-factor-challenge", show_challenge);
    route.post(
        "/two-factor-challenge",
        |two_factor: TwoFactor<User>, Json(form): Json<Value>| async move {
            two_factor.challenge(&code_of(&form)).await?;
            Ok::<_, laravel::Error>(Redirect::intended(home, ()))
        },
    );
    route.get(
        "/handoff/{token}",
        |Params(token): Params<String>, request: Request| async move {
            handoff::consume::<User, _, _>(request, &token, find_user).await
        },
    );
    route.get(
        "/impersonate/{token}",
        |Params(token): Params<String>, request: Request| async move {
            impersonation::consume::<User, _, _>(request, &token, find_user).await
        },
    );
    // Verifies a code for a user of the tenant in the path: as a token endpoint does, for the
    // wrong tenant's user.
    route.post(
        "/verify/{tenant}",
        |two_factor: TwoFactor<User>, Params(tenant): Params<String>, Json(form): Json<Value>| async move {
            let user = tenancy::run(&Team(tenant), async {
                User::for_tenant()?.first().await
            })
            .await??
            .expect("a seeded user");
            two_factor.verify(&user, &code_of(&form)).await?;
            Ok::<_, laravel::Error>("verified")
        },
    );
    route.post("/verify-stale", verify_stale);
    route.middleware(Authenticate).group(|route| {
        route.post(
            "/confirm-password",
            |auth: Auth<User>, Json(form): Json<Value>| async move {
                auth.confirm_password(&password_of(&form)).await?;
                Ok::<_, laravel::Error>("confirmed")
            },
        );
        route.post(
            "/logout-others",
            |auth: Auth<User>, Json(form): Json<Value>| async move {
                auth.logout_other_devices(&password_of(&form)).await?;
                Ok::<_, laravel::Error>("signed out elsewhere")
            },
        );
        // Two-factor settings, open to a signed-in user, and behind the user's password.
        route.group(two_factor_settings);
        route
            .prefix("/guarded")
            .middleware(RequirePassword::default())
            .group(|route| {
                route.get("/secret", || async { "secret" });
                two_factor_settings(route);
            });
    });
}

fn two_factor_settings(route: &mut Router) {
    route.post("/two-factor", |two_factor: TwoFactor<User>| async move {
        two_factor.enable().await?;
        Ok::<_, laravel::Error>("scan the code")
    });
    route.post(
        "/two-factor/confirm",
        |two_factor: TwoFactor<User>, Json(form): Json<Value>| async move {
            two_factor.confirm(&code_of(&form)).await?;
            Ok::<_, laravel::Error>("enabled")
        },
    );
    route.post(
        "/two-factor/recovery-codes",
        |two_factor: TwoFactor<User>| async move {
            two_factor.regenerate_recovery_codes().await?;
            Ok::<_, laravel::Error>("regenerated")
        },
    );
    route.delete("/two-factor", |two_factor: TwoFactor<User>| async move {
        two_factor.disable().await?;
        Ok::<_, laravel::Error>("disabled")
    });
}

fn central(label: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("tf_{label}")))
}

fn app(setup: Setup) -> Application {
    let url = url_or_unreachable();
    let teams = || find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) });
    database_builder_on(
        &url,
        &with_database_name(&url, &central(setup.label)),
        move |config| {
            config.mode = setup.mode;
            config.allow_shared_default_cache = setup.shared_cache;
        },
    )
    .with_config(move |config, _env| {
        config.session.driver = if setup.cookie_sessions {
            session::Driver::Cookie
        } else {
            session::Driver::Memory
        };
        if setup.shared_cache {
            config.cache.add_store("plain", cache::StoreConfig::Memory);
            config.cache.default = "plain".into();
        }
    })
    .replace_env(Env::from_iter([
        ("APP_ENV", "testing"),
        ("APP_KEY", APP_KEY),
    ]))
    .with_migrations(impersonation::migrations())
    .with_auth(move |auth, _config| {
        if setup.scoped {
            auth.session::<TenantUsers<model::Users<User>>>()
                .discover(env!("CARGO_CRATE_NAME"));
        } else {
            auth.session::<model::Users<User>>()
                .discover(env!("CARGO_CRATE_NAME"));
        }
    })
    .with_services(move |app| {
        app.instance(Tenants::new(teams()));
    })
    .with_routing(move |routing, _config| {
        routing.web(move |route| {
            let tenant = route.middleware(InitializeTenancy::new(HeaderResolver::new(), teams()));
            let tenant = if setup.bind {
                tenant.middleware(BindSessionToTenant)
            } else {
                tenant
            };
            tenant
                .middleware(EnsureUserBelongsToTenant::<User>::new())
                .group(tenant_routes);
        });
    })
    .create()
}

async fn create_users_table() -> laravel::Result<()> {
    laravel::db::default_connection()?
        .schema()
        .create("users", |table| {
            table.id();
            table.string("tenant_id");
            table.string("email");
            table.string("password");
            table.remember_token();
            table.text("two_factor").nullable();
        })
        .await
}

fn password(tenant: &str) -> String {
    format!("right-{tenant}")
}

async fn seed(tenant: &str) {
    create!(User {
        tenant_id: tenant,
        email: EMAIL,
        password: password(tenant),
    })
    .await
    .unwrap();
}

/// Runs `body` with an application and its two tenants, seeded.
async fn with_app(setup: Setup, body: impl AsyncFnOnce(&Application, [&str; 2])) {
    let Some(url) = database_url(setup.label) else {
        return;
    };
    let app = &app(setup);
    app.travel_to("2026-12-27T09:00:00Z".parse::<Timestamp>().unwrap());
    let keys = [
        process_key(&format!("tf_{}_a", setup.label)),
        process_key(&format!("tf_{}_b", setup.label)),
    ];
    app.scope(async || {
        with_database(&url, &central(setup.label), async {
            app.command("migrate").await.assert_successful();
            if setup.mode == Mode::SingleDatabase {
                create_users_table().await.unwrap();
                for key in &keys {
                    tenancy::run(&Team(key.clone()), seed(key)).await.unwrap();
                }
                Box::pin(body(app, [&keys[0], &keys[1]])).await;
                return;
            }
            with_keys(&url, keys.to_vec(), |teams| async move {
                for team in &teams {
                    tenancy::run(team, async {
                        create_users_table().await.unwrap();
                        seed(&team.0).await;
                    })
                    .await
                    .unwrap();
                }
                Box::pin(body(app, [&teams[0].0, &teams[1].0])).await;
            })
            .await;
        })
        .await;
    })
    .await;
}

/// A browser on one tenant's site, sending the cookies of the last response that set any.
struct Browser<'a> {
    app: &'a Application,
    tenant: &'a str,
    cookies: Option<TestResponse>,
}

impl<'a> Browser<'a> {
    const fn new(app: &'a Application, tenant: &'a str) -> Self {
        Self {
            app,
            tenant,
            cookies: None,
        }
    }

    /// Take this browser's cookies to `tenant`'s site.
    fn at(self, tenant: &'a str) -> Self {
        Self { tenant, ..self }
    }

    async fn send(&mut self, method: &str, path: &str, body: Value) -> (u16, String) {
        let mut request = match method {
            "GET" => self.app.get(path),
            "DELETE" => self.app.delete(path),
            _ => self.app.post(path).json(body),
        }
        .header("accept", "application/json")
        .header("x-tenant", self.tenant);
        if let Some(cookies) = &self.cookies {
            request = request.with_cookies_from(cookies);
        }
        let response = request.await;
        let answer = (response.status().as_u16(), response.text());
        if response.headers().contains_key("set-cookie") {
            self.cookies = Some(response);
        }
        answer
    }

    async fn get(&mut self, path: &str) -> (u16, String) {
        self.send("GET", path, Value::Null).await
    }

    async fn post(&mut self, path: &str, body: Value) -> (u16, String) {
        self.send("POST", path, body).await
    }

    async fn me(&mut self) -> String {
        let (status, me) = self.get("/me").await;
        assert_eq!(status, 200, "{me}");
        me
    }

    async fn login(&mut self) -> (u16, String) {
        let password = password(self.tenant);
        self.post("/login", json!({ "password": password })).await
    }

    /// Enter `code` on the challenge page: 200 and where it leads, or why not.
    async fn enter(&mut self, code: &str) -> (u16, String) {
        let (status, body) = self
            .post("/two-factor-challenge", json!({ "code": code }))
            .await;
        if status != 302 {
            assert_ne!(status, 200);
            return (status, body);
        }
        let signed_in = self.cookies.as_ref().expect("a new session");
        let to = signed_in.header("location").expect("a redirect");
        (200, to.to_owned())
    }

    /// Sign in and turn two-factor authentication on.
    async fn enable(&mut self) {
        assert_eq!(self.login().await.0, 200);
        assert_eq!(self.post("/two-factor", json!({})).await.0, 200);
        let code = self.cookies.as_ref().expect("a session").two_factor_code();
        let (status, body) = self
            .post("/two-factor/confirm", json!({ "code": code }))
            .await;
        assert_eq!(status, 200, "{body}");
        // A code works once: the next needs the authenticator's next one.
        self.app.travel(60.seconds());
    }
}

/// `tenant`'s user, as stored.
async fn stored(tenant: &str) -> User {
    tenancy::run(&Team(tenant.to_owned()), async {
        User::for_tenant()?.first().await
    })
    .await
    .unwrap()
    .unwrap()
    .expect("a seeded user")
}

/// The code `tenant`'s user's authenticator shows now.
async fn code(tenant: &str) -> String {
    let user = stored(tenant).await;
    user.two_factor
        .as_ref()
        .expect("two-factor is on")
        .current_code()
}

async fn recovery_codes(tenant: &str) -> Vec<String> {
    let user = stored(tenant).await;
    let credentials = user.two_factor.as_ref().expect("two-factor is on");
    credentials.recovery_codes().to_vec()
}

const CHALLENGED: &str = r#"{"two_factor":true}"#;

/// Enabling, signing in with a code and a recovery code, and disabling, on tenant `a`. Tenant
/// `b`'s user, with the same address and per tenant database the same ID, is left as it was.
async fn the_whole_cycle(app: &Application, [a, b]: [&str; 2]) {
    let before = stored(b).await;
    let mut browser = Browser::new(app, a);
    browser.enable().await;
    let user = stored(a).await;
    let who = format!("{} of {a}", user.id);
    assert_eq!(browser.me().await, who);
    assert!(user.has_two_factor());

    // The password alone no longer signs in; a code does, once.
    let mut browser = Browser::new(app, a);
    assert_eq!(browser.login().await, (200, CHALLENGED.to_owned()));
    assert_eq!(browser.me().await, "guest");
    assert_eq!(browser.enter("000000").await.0, 422);
    let entered = code(a).await;
    assert_eq!(browser.enter(&entered).await.0, 200);
    assert_eq!(browser.me().await, who);
    let mut second = Browser::new(app, a);
    assert_eq!(second.login().await, (200, CHALLENGED.to_owned()));
    assert_eq!(second.enter(&entered).await.0, 422, "a code used twice");

    // Recovery codes: new ones replace the old, and each works once.
    let old = recovery_codes(a).await;
    let (status, body) = browser.post("/two-factor/recovery-codes", json!({})).await;
    assert_eq!(status, 200, "{body}");
    let new = recovery_codes(a).await;
    assert_eq!(new.len(), old.len());
    assert_ne!(new, old);
    assert_eq!(second.enter(&old[0]).await.0, 422, "a replaced code");
    assert_eq!(second.enter(&new[0]).await.0, 200);
    assert_eq!(second.me().await, who);
    assert_eq!(recovery_codes(a).await, new[1..]);

    // Disabling signs the other browser out, and a password is enough again.
    let (status, body) = browser.send("DELETE", "/two-factor", Value::Null).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(browser.me().await, who);
    assert_eq!(second.me().await, "guest");
    assert!(!stored(a).await.has_two_factor());
    let mut browser = Browser::new(app, a);
    assert_eq!(browser.login().await, (200, "signed in".to_owned()));

    let after = stored(b).await;
    assert_eq!(after.password, before.password);
    assert!(after.remember_token.is_none());
    assert!(!after.has_two_factor());
}

#[tokio::test]
async fn two_factor_works_through_tenant_users_single_database() {
    with_app(setup("cycle_s", Mode::SingleDatabase), async |app, keys| {
        the_whole_cycle(app, keys).await;
    })
    .await;
}

#[tokio::test]
async fn two_factor_works_through_tenant_users_per_tenant_database() {
    with_app(setup("cycle_d", Mode::Database), async |app, keys| {
        the_whole_cycle(app, keys).await;
    })
    .await;
}

/// `model::Users` as it is, which is all database-per-tenant mode needs.
#[tokio::test]
async fn two_factor_works_through_the_frameworks_users_per_tenant_database() {
    let setup = Setup {
        scoped: false,
        ..setup("cycle_p", Mode::Database)
    };
    with_app(setup, async |app, keys| the_whole_cycle(app, keys).await).await;
}

/// Tenant `a`'s code never uses up, or changes, a code of tenant `b`'s user.
async fn a_write_never_reaches_another_tenants_user(app: &Application, [a, b]: [&str; 2]) {
    Browser::new(app, b).enable().await;
    let codes = recovery_codes(b).await;
    let mut browser = Browser::new(app, a);
    for good in [codes[0].clone(), code(b).await] {
        let (status, body) = browser
            .post(&format!("/verify/{b}"), json!({ "code": good }))
            .await;
        assert_ne!(status, 200, "{body}");
    }
    assert_eq!(recovery_codes(b).await, codes);
    // The same request on the user's own tenant.
    let (status, body) = Browser::new(app, b)
        .post(&format!("/verify/{b}"), json!({ "code": codes[0] }))
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(recovery_codes(b).await, codes[1..]);
}

#[tokio::test]
async fn a_two_factor_write_never_reaches_another_tenants_user_single_database() {
    with_app(setup("write_s", Mode::SingleDatabase), async |app, keys| {
        a_write_never_reaches_another_tenants_user(app, keys).await;
    })
    .await;
}

#[tokio::test]
async fn a_two_factor_write_never_reaches_another_tenants_user_per_tenant_database() {
    with_app(setup("write_d", Mode::Database), async |app, keys| {
        a_write_never_reaches_another_tenants_user(app, keys).await;
    })
    .await;
}

/// A user loaded before another request changed their credentials: see `/verify-stale`.
static STALE: Mutex<Option<User>> = Mutex::new(None);

/// Uses a recovery code of the [`STALE`] user, then updates their row with no tenant check.
/// Whether each was refused.
async fn verify_stale(two_factor: TwoFactor<User>) -> String {
    let stale = STALE.lock().unwrap().take().expect("a stale user");
    let old = stale.two_factor.as_ref().unwrap().recovery_codes()[0].clone();
    let verified = two_factor.verify(&stale, &Password::from(old)).await;
    let bare = laravel::db::table("users")
        .filter(laravel::db::col("id").eq(stale.id))
        .update(laravel::db::values! { email: "bare@example.test" })
        .await;
    format!("{} {}", verified.is_err(), bare.is_err())
}

/// The compare-and-write rule survives the wrapper: a user loaded before another request changed
/// their credentials can't write over the change. And the vouching for one write is spent, or
/// taken back, when it's over: a bare update after it is still refused.
#[tokio::test]
async fn a_two_factor_write_from_a_stale_user_changes_nothing() {
    with_app(setup("stale", Mode::SingleDatabase), async |app, [a, _]| {
        let mut browser = Browser::new(app, a);
        browser.enable().await;
        *STALE.lock().unwrap() = Some(stored(a).await);
        let (status, _) = browser.post("/two-factor/recovery-codes", json!({})).await;
        assert_eq!(status, 200);
        let codes = recovery_codes(a).await;
        let answer = browser.post("/verify-stale", json!({})).await;
        assert_eq!(answer, (200, "true true".to_owned()));
        assert_eq!(recovery_codes(a).await, codes);
    })
    .await;
}

/// Copies tenant `a`'s user's password hash and second factor to tenant `b`'s, as a database
/// made from another's backup has them.
async fn copy_credentials([a, b]: [&str; 2]) {
    let read = async |column: &str| {
        let sql = format!("SELECT {column} FROM users");
        tenancy::run(&Team(a.to_owned()), support::scalar(&sql)).await
    };
    let (password, factor) = (
        read("password").await.unwrap(),
        read("two_factor").await.unwrap(),
    );
    tenancy::run(&Team(b.to_owned()), async {
        support::query("UPDATE users SET password = $1, two_factor = $2")
            .bind(password)
            .bind(factor)
            .statement()
            .await
            .unwrap();
    })
    .await
    .unwrap();
}

/// A challenge started on `a`, taken to `b`: the status of entering a right code there, and who
/// is signed in on `b` afterwards.
async fn a_challenge_carried_over(app: &Application, [a, b]: [&str; 2]) -> (u16, String) {
    let mut browser = Browser::new(app, a);
    assert_eq!(browser.login().await, (200, CHALLENGED.to_owned()));
    let mut browser = browser.at(b);
    let (mut status, body) = browser.enter(&code(b).await).await;
    if status != 200 {
        // Neither does `a`'s own code.
        let own = code(a).await;
        status = browser.enter(&own).await.0;
    }
    assert!(status != 200 || body.ends_with("/home"), "{status} {body}");
    let mut me = browser.get("/me").await.1;
    if me != "guest" && !me.contains(" of ") {
        // Refused, and the session ended: a guest on the next request.
        me = browser.me().await;
    }
    (status, me)
}

#[tokio::test]
async fn a_challenge_started_on_one_tenant_isnt_finished_on_another_single_database() {
    for (label, bind) in [("chal_sb", true), ("chal_su", false)] {
        let setup = Setup {
            bind,
            ..setup(label, Mode::SingleDatabase)
        };
        with_app(setup, async |app, [a, b]| {
            Browser::new(app, a).enable().await;
            Browser::new(app, b).enable().await;
            let (status, me) = a_challenge_carried_over(app, [a, b]).await;
            assert_ne!(status, 200, "bound: {bind}");
            assert_eq!(me, "guest", "bound: {bind}");
        })
        .await;
    }
}

/// The same user ID is another person on tenant `b`. The challenge holds a fingerprint of the
/// password and second factor beside the ID, so it isn't theirs, bound session or not.
#[tokio::test]
async fn a_challenge_started_on_one_tenant_isnt_finished_on_another_per_tenant_database() {
    for (label, bind) in [("chal_db", true), ("chal_du", false)] {
        let setup = Setup {
            bind,
            scoped: false,
            ..setup(label, Mode::Database)
        };
        with_app(setup, async |app, [a, b]| {
            Browser::new(app, a).enable().await;
            Browser::new(app, b).enable().await;
            assert_eq!(stored(a).await.id, stored(b).await.id);
            let (status, me) = a_challenge_carried_over(app, [a, b]).await;
            assert_ne!(status, 200, "bound: {bind}");
            assert_eq!(me, "guest", "bound: {bind}");
        })
        .await;
    }
}

/// In a tenant database copied from another, the fingerprint matches too: only
/// `BindSessionToTenant` tells the tenants apart.
#[tokio::test]
async fn a_challenge_carried_into_a_copied_database_needs_the_session_binding() {
    for (label, bind) in [("chal_cb", true), ("chal_cu", false)] {
        let setup = Setup {
            bind,
            scoped: false,
            ..setup(label, Mode::Database)
        };
        with_app(setup, async |app, [a, b]| {
            Browser::new(app, a).enable().await;
            copy_credentials([a, b]).await;
            let (status, me) = a_challenge_carried_over(app, [a, b]).await;
            if bind {
                assert_ne!(status, 200);
                assert_eq!(me, "guest");
            } else {
                assert_eq!((status, me), (200, format!("1 of {b}")));
            }
        })
        .await;
    }
}

/// Whether using up the attempts at `a`'s user's code locks out `b`'s user, and whether `b`'s
/// user signing in gives `a`'s fresh attempts.
async fn attempts_shared(app: &Application, [a, b]: [&str; 2]) -> (bool, bool) {
    Browser::new(app, a).enable().await;
    Browser::new(app, b).enable().await;
    let mut on_a = Browser::new(app, a);
    assert_eq!(on_a.login().await, (200, CHALLENGED.to_owned()));
    for _ in 0..5 {
        assert_eq!(on_a.enter("000000").await.0, 422);
    }
    assert_eq!(on_a.enter("000000").await.0, 429);
    // A new login doesn't give the user more attempts.
    let mut again = Browser::new(app, a);
    assert_eq!(again.login().await, (200, CHALLENGED.to_owned()));
    assert_eq!(again.enter("000000").await.0, 429);

    let mut on_b = Browser::new(app, b);
    assert_eq!(on_b.login().await, (200, CHALLENGED.to_owned()));
    let locked_out = on_b.enter(&code(b).await).await.0 == 429;

    // A minute later, four wrong codes on `a`, then a login on `b`, then two more on `a`.
    app.travel(61.seconds());
    for _ in 0..4 {
        assert_eq!(on_a.enter("000000").await.0, 422);
    }
    let mut on_b = Browser::new(app, b);
    assert_eq!(on_b.login().await, (200, CHALLENGED.to_owned()));
    assert_eq!(on_b.enter(&code(b).await).await.0, 200);
    assert_eq!(on_a.enter("000000").await.0, 422);
    let cleared = on_a.enter("000000").await.0 != 429;
    (locked_out, cleared)
}

#[tokio::test]
async fn code_attempts_are_counted_per_tenant() {
    for (label, mode) in [("lim_s", Mode::SingleDatabase), ("lim_d", Mode::Database)] {
        with_app(setup(label, mode), async |app, keys| {
            assert_eq!(attempts_shared(app, keys).await, (false, false), "{mode:?}");
        })
        .await;
    }
}

/// The opt-out: the count's key is the user type and ID, and user 1 of every tenant database is
/// the same key. In a single database, IDs are unique, so nothing is shared.
#[tokio::test]
async fn known_limit_code_attempts_are_shared_with_a_plain_store_per_tenant_database() {
    for (label, mode, shared) in [
        ("lim_sp", Mode::SingleDatabase, false),
        ("lim_dp", Mode::Database, true),
    ] {
        let setup = Setup {
            shared_cache: true,
            ..setup(label, mode)
        };
        with_app(setup, async |app, keys| {
            assert_eq!(
                attempts_shared(app, keys).await,
                (shared, shared),
                "{mode:?}"
            );
        })
        .await;
    }
}

/// `path`'s token, redeemed on `tenant` by `browser`.
async fn redeem(browser: &mut Browser<'_>, path: &str) -> (u16, String) {
    browser.get(path).await
}

async fn impersonation_path(tenant: &str) -> String {
    let id = stored(tenant).await.id;
    let token = Impersonation::new::<User>(&Team(tenant.to_owned()), id)
        .started_by("support:7")
        .redirect_to("/me")
        .unwrap()
        .create()
        .await
        .unwrap();
    format!("/impersonate/{}", token.secret())
}

fn handoff_to(tenant: &str, id: i64) -> Handoff {
    Handoff::new::<User>(&Team(tenant.to_owned()), id)
        .redirect_to("/me")
        .unwrap()
}

async fn handoff_path(handoff: Handoff) -> String {
    format!("/handoff/{}", handoff.create().await.unwrap().secret())
}

const MODES: [(&str, Mode); 2] = [("s", Mode::SingleDatabase), ("d", Mode::Database)];

/// Support can't have the user's authenticator, so an impersonation asks for no code. It doesn't
/// count as the user's password either: a page behind `RequirePassword` stays shut, whatever
/// this browser confirmed before, and with it the user's two-factor settings.
#[tokio::test]
async fn an_impersonation_asks_for_no_code_and_confirms_no_password() {
    for (label, mode) in [("imp_s", MODES[0].1), ("imp_d", MODES[1].1)] {
        with_app(setup(label, mode), async |app, [a, _]| {
            let mut owner = Browser::new(app, a);
            owner.enable().await;
            let id = stored(a).await.id;
            // The same browser confirmed a password a moment ago.
            let (status, body) = owner
                .post("/confirm-password", json!({ "password": password(a) }))
                .await;
            assert_eq!(status, 200, "{body}");
            assert_eq!(owner.get("/guarded/secret").await.0, 200);

            for mut browser in [Browser::new(app, a), owner] {
                let path = impersonation_path(a).await;
                assert_eq!(redeem(&mut browser, &path).await.0, 302);
                assert_eq!(
                    browser.me().await,
                    format!("{id} of {a}, impersonated by support:7")
                );
                for (method, path) in [
                    ("GET", "/guarded/secret"),
                    ("POST", "/guarded/two-factor"),
                    ("POST", "/guarded/two-factor/recovery-codes"),
                    ("DELETE", "/guarded/two-factor"),
                ] {
                    let (status, body) = browser.send(method, path, json!({})).await;
                    assert_eq!(status, 423, "{method} {path}: {body}");
                }
                let (status, _) = browser
                    .post("/confirm-password", json!({ "password": "a guess" }))
                    .await;
                assert_eq!(status, 422);
                let (status, _) = browser
                    .post("/logout-others", json!({ "password": "a guess" }))
                    .await;
                assert_eq!(status, 422);
                assert_eq!(browser.get("/guarded/secret").await.0, 423);
            }
            assert!(stored(a).await.has_two_factor());
        })
        .await;
    }
}

/// A handoff signs a user in as themselves, so it asks for their code, as their password would,
/// unless the central application says it already did.
#[tokio::test]
async fn a_handoff_asks_a_two_factor_user_for_a_code() {
    for (label, mode) in [("hand_s", MODES[0].1), ("hand_d", MODES[1].1)] {
        with_app(setup(label, mode), async |app, [a, b]| {
            let id = stored(a).await.id;
            // Without two-factor, a handoff signs in at once.
            let mut browser = Browser::new(app, a);
            let path = handoff_path(handoff_to(a, id)).await;
            assert_eq!(redeem(&mut browser, &path).await.0, 302);
            assert_eq!(browser.me().await, format!("{id} of {a}"));

            Browser::new(app, a).enable().await;
            let mut browser = Browser::new(app, a);
            let path = handoff_path(handoff_to(a, id)).await;
            assert_eq!(
                redeem(&mut browser, &path).await,
                (200, CHALLENGED.to_owned())
            );
            assert_eq!(browser.me().await, "guest");
            assert_eq!(
                browser.get("/two-factor-challenge").await.1,
                format!("a code for {a}")
            );
            assert_eq!(browser.enter("000000").await.0, 422);
            // Then on to the handoff's own page, not the one a login leads to.
            let (status, to) = browser.enter(&code(a).await).await;
            assert_eq!((status, to.as_str()), (200, "/me"));
            assert_eq!(browser.me().await, format!("{id} of {a}"));
            // The token was used up by asking.
            let (status, body) = redeem(&mut Browser::new(app, a), &path).await;
            assert_eq!(status, 403, "{body}");

            // Asked centrally already.
            let mut browser = Browser::new(app, a);
            let handoff = handoff_to(a, id).two_factor_confirmed();
            let path = handoff_path(handoff).await;
            assert_eq!(redeem(&mut browser, &path).await.0, 302);
            assert_eq!(browser.me().await, format!("{id} of {a}"));
            // That's of this token, and of this user only.
            let other = stored(b).await.id;
            let path = handoff_path(handoff_to(b, other).two_factor_confirmed()).await;
            let (status, _) = redeem(&mut Browser::new(app, a), &path).await;
            assert_eq!(status, 403);
        })
        .await;
    }
}

/// A handoff into a session that's impersonated: while the code is asked for, nobody is signed
/// in, and the user who enters it isn't taken for impersonated.
#[tokio::test]
async fn a_handoff_that_asks_for_a_code_ends_an_impersonation() {
    with_app(setup("hand_i", Mode::Database), async |app, [a, _]| {
        Browser::new(app, a).enable().await;
        let id = stored(a).await.id;
        let mut browser = Browser::new(app, a);
        let path = impersonation_path(a).await;
        assert_eq!(redeem(&mut browser, &path).await.0, 302);
        assert!(browser.me().await.contains("impersonated"));

        let path = handoff_path(handoff_to(a, id)).await;
        assert_eq!(redeem(&mut browser, &path).await.1, CHALLENGED);
        assert_eq!(browser.me().await, "guest");
        assert_eq!(browser.enter(&code(a).await).await.0, 200);
        assert_eq!(browser.me().await, format!("{id} of {a}"));
    })
    .await;
}

/// A confirmed password counts on the tenant it was confirmed on, and signing out other devices
/// changes the user's own row only. Whether tenant `b`'s user is still signed in after it.
async fn passwords_are_confirmed_per_tenant(app: &Application, [a, b]: [&str; 2]) -> bool {
    let mut on_a = Browser::new(app, a);
    let mut phone = Browser::new(app, a);
    let mut on_b = Browser::new(app, b);
    for browser in [&mut on_a, &mut phone, &mut on_b] {
        assert_eq!(browser.login().await.0, 200);
        assert_eq!(browser.get("/guarded/secret").await.0, 423);
    }
    // The other tenant's password isn't this user's.
    let (status, _) = on_a
        .post("/confirm-password", json!({ "password": password(b) }))
        .await;
    assert_eq!(status, 422);
    let (status, _) = on_a
        .post("/confirm-password", json!({ "password": password(a) }))
        .await;
    assert_eq!(status, 200);
    assert_eq!(on_a.get("/guarded/secret").await.0, 200);
    assert_eq!(on_b.get("/guarded/secret").await.0, 423);

    let before = stored(b).await;
    let (status, _) = on_a
        .post("/logout-others", json!({ "password": password(b) }))
        .await;
    assert_eq!(status, 422);
    assert_ne!(phone.me().await, "guest");
    let (status, body) = on_a
        .post("/logout-others", json!({ "password": password(a) }))
        .await;
    assert_eq!(status, 200, "{body}");
    let id = stored(a).await.id;
    assert_eq!(on_a.me().await, format!("{id} of {a}"));
    assert_eq!(phone.me().await, "guest");
    let other = stored(b).await;
    assert_eq!(other.password, before.password);
    let still_signed_in = on_b.me().await == format!("{} of {b}", other.id);

    // The confirmation doesn't travel: `b` ends the session it's brought in.
    let mut carried = on_a.at(b);
    let (status, body) = carried.get("/guarded/secret").await;
    assert_ne!(status, 200, "{body}");
    still_signed_in
}

#[tokio::test]
async fn passwords_are_confirmed_per_tenant_in_both_modes() {
    for (label, mode, cookie_sessions) in [
        ("conf_s", Mode::SingleDatabase, false),
        ("conf_sc", Mode::SingleDatabase, true),
        ("conf_dc", Mode::Database, true),
    ] {
        let setup = Setup {
            cookie_sessions,
            ..setup(label, mode)
        };
        with_app(setup, async |app, keys| {
            assert!(
                passwords_are_confirmed_per_tenant(app, keys).await,
                "{label}: signing out other devices reached the other tenant's user"
            );
        })
        .await;
    }
}

/// The `database` and `memory` session drivers delete a user's other sessions by the user's ID,
/// and one store serves every tenant: per tenant database, user 1 changing their password (or
/// signing out their other devices, or turning two-factor on or off) signs out user 1 of every
/// tenant. Nothing is readable across tenants. The framework gives the store the ID and nothing
/// else.
#[tokio::test]
async fn known_limit_signing_out_other_devices_reaches_the_same_id_on_every_tenant() {
    with_app(setup("conf_d", Mode::Database), async |app, keys| {
        assert!(!passwords_are_confirmed_per_tenant(app, keys).await);
    })
    .await;
}

/// Without the binding, a session's confirmation and its user are still refused on a tenant
/// where the ID is another person: the guard's fingerprint is of their password.
#[tokio::test]
async fn a_confirmed_password_is_no_use_on_another_tenant_unbound() {
    let setup = Setup {
        bind: false,
        scoped: false,
        ..setup("conf_u", Mode::Database)
    };
    with_app(setup, async |app, [a, b]| {
        let mut browser = Browser::new(app, a);
        assert_eq!(browser.login().await.0, 200);
        let (status, _) = browser
            .post("/confirm-password", json!({ "password": password(a) }))
            .await;
        assert_eq!(status, 200);
        let mut browser = browser.at(b);
        assert_eq!(browser.get("/guarded/secret").await.0, 401);
        assert_eq!(browser.me().await, "guest");
    })
    .await;
}
