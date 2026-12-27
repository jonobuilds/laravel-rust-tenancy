//! Signing in to `api` routes, with tenants: Laravel Rust 0.6's `stateful_api()`, which starts a
//! browser's session there, and personal access tokens. In both modes, on the driver
//! `TENANCY_TEST_DRIVER` selects.
//!
//! One session store serves every tenant. Per tenant database, each tenant's user is user 1, and
//! their first token is token 1. In a single database they're users 1 and 2.

#![allow(clippy::large_futures, clippy::too_many_lines, missing_docs)]

mod support;

use std::collections::BTreeMap;

use laravel::Application;
use laravel::auth::{Auth, Authenticatable, Authenticate, PersonalAccessToken, RememberToken};
use laravel::config::{Env, session};
use laravel::cookie::EncryptCookies;
use laravel::hash::PasswordHash;
use laravel::model::{self, create, model};
use laravel::routing::{Params, Router};
use laravel::session::{Session, StartSession};
use laravel::testing::{MakesConsoleRequests as _, MakesHttpRequests as _};
use laravel::time::{Timestamp, ToSpan as _};
use laravel_rust_tenancy::auth::{TenantUser, TenantUsers, login_origin};
use laravel_rust_tenancy::impersonation::{self, Impersonation};
use laravel_rust_tenancy::middleware::{
    BindSessionToTenant, EnsureCentral, InitializeTenancy, ScopeSessionCookies,
};
use laravel_rust_tenancy::models::TenantModel as _;
use laravel_rust_tenancy::resolvers::{HeaderResolver, find_with};
use laravel_rust_tenancy::{Mode, TenancyError, TenantKey, Tenants, belongs_to_tenant, tenancy};
use support::{
    PREFIX, Team, database_builder_on, database_url, process_key, url_or_unreachable,
    with_database, with_database_name, with_keys,
};

const APP_KEY: &str = "base64:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";

#[model(hooks)]
#[derive(Authenticatable)]
pub struct User {
    pub id: i64,
    pub tenant_id: String,
    /// `None` for a user who signs in through another service.
    #[serde(skip)]
    pub password: Option<PasswordHash>,
    #[serde(skip)]
    pub remember_token: Option<RememberToken>,
}

belongs_to_tenant!(User, tenant_id);

impl TenantUser for User {
    fn user_tenant_key(&self) -> Option<&str> {
        Some(&self.tenant_id)
    }
}

/// The framework's token table, as a tenant migration file has it.
mod tokens {
    laravel::auth::tokens_table!();
}

/// Where the application put `ScopeSessionCookies`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Scoped {
    No,
    /// In the `web` group, as before `stateful_api()`.
    Web,
    /// First of all.
    Global,
}

/// The application's choices.
#[derive(Clone, Copy)]
struct Setup {
    label: &'static str,
    mode: Mode,
    /// `BindSessionToTenant` on the API's routes. The `web` ones always have it.
    bind: bool,
    allow_unbound: bool,
    scoped: Scoped,
}

const fn setup(label: &'static str, mode: Mode) -> Setup {
    Setup {
        label,
        mode,
        bind: true,
        allow_unbound: false,
        scoped: Scoped::No,
    }
}

async fn whoami(auth: Auth<User>) -> laravel::Result<String> {
    let user = auth.user().await?;
    let who = user.map_or("guest".to_owned(), |user| {
        format!("{} of {}", user.id, user.tenant_id)
    });
    let by = if login_origin().is_impersonation() {
        ", impersonated"
    } else {
        ""
    };
    Ok(format!("{who}{by}"))
}

async fn login(auth: Auth<User>) -> laravel::Result<&'static str> {
    let user = User::for_tenant()?.first().await?.expect("a seeded user");
    auth.login(&user).remember(true).await?;
    Ok("signed in")
}

async fn find_user(id: String) -> laravel::Result<Option<User>> {
    let Ok(id) = id.parse::<i64>() else {
        return Ok(None);
    };
    User::for_tenant()?.filter(User::id.eq(id)).first().await
}

/// Counts a session's visits.
async fn visit(session: Session) -> String {
    let visits = session.get::<u32>("visits").unwrap_or_default() + 1;
    session.put("visits", visits);
    format!("visit {visits}")
}

fn web_routes(route: &mut Router) {
    route.get("/me", whoami);
    route.get("/login", login);
    route.get(
        "/impersonate/{token}",
        |Params(token): Params<String>, request: laravel::http::Request| async move {
            impersonation::consume::<User, _, _>(request, &token, find_user).await
        },
    );
}

fn api_routes(route: &mut Router) {
    route.get("/me", whoami);
    route.get("/user", whoami).middleware(Authenticate);
}

fn central(label: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("api_{label}")))
}

fn app(setup: Setup) -> Application {
    let url = url_or_unreachable();
    let teams = || {
        find_with(|key: TenantKey| async move {
            Ok((!key.as_str().starts_with("no-")).then(|| Team(key.into())))
        })
    };
    database_builder_on(
        &url,
        &with_database_name(&url, &central(setup.label)),
        move |config| {
            config.mode = setup.mode;
            config.allow_unbound_stateful_api = setup.allow_unbound;
            config.central_domains = vec!["central.test".into()];
        },
    )
    .with_config(move |config, _env| {
        config.session.driver = session::Driver::Memory;
        if setup.label.starts_with("nm") {
            // A name the framework percent-encodes.
            config.session.cookie = "my app:session".into();
        }
    })
    .replace_env(Env::from_iter([
        ("APP_ENV", "testing"),
        ("APP_KEY", APP_KEY),
    ]))
    .with_migrations(impersonation::migrations())
    .with_auth(move |auth, _config| {
        auth.session::<TenantUsers<model::Users<User>>>().tokens();
    })
    .with_services(move |app| {
        app.instance(Tenants::new(teams()));
    })
    .with_middleware(move |middleware, _config| {
        middleware.stateful_api();
        let scope =
            || ScopeSessionCookies::new(HeaderResolver::new(), teams()).also("remember_web");
        match setup.scoped {
            Scoped::No => {}
            Scoped::Web => {
                middleware.web(|web| {
                    web.prepend(scope());
                });
            }
            Scoped::Global => {
                middleware.prepend(scope());
            }
        }
    })
    .with_routing(move |routing, _config| {
        let tenant = move || InitializeTenancy::new(HeaderResolver::new(), teams());
        routing.web(move |route| {
            route
                .middleware(EnsureCentral)
                .middleware(BindSessionToTenant)
                .group(|route| {
                    route.get("/central/visit", visit);
                });
            route
                .middleware(tenant())
                .middleware(BindSessionToTenant)
                .group(web_routes);
        });
        routing.api(move |route| {
            let central = route.middleware(EnsureCentral);
            let central = if setup.bind {
                central.middleware(BindSessionToTenant)
            } else {
                central
            };
            central.group(|route| {
                route.get("/central/me", whoami);
            });
            let tenant = route.middleware(tenant());
            let tenant = if setup.bind {
                tenant.middleware(BindSessionToTenant)
            } else {
                tenant
            };
            tenant.group(api_routes);
        });
        // Outside both groups, with a session of its own started too late.
        routing.routes(move |route| {
            route
                .middleware(tenant())
                .middleware(BindSessionToTenant)
                .middleware(EncryptCookies::default())
                .middleware(StartSession)
                .group(|route| {
                    route.get("/late/me", whoami);
                    route.get("/late/recorded", recorded);
                });
        });
    })
    .create()
}

async fn create_tables() -> laravel::Result<()> {
    let connection = laravel::db::default_connection()?;
    connection
        .schema()
        .create("users", |table| {
            table.id();
            table.string("tenant_id");
            table.string("password").nullable();
            table.remember_token();
        })
        .await?;
    connection
        .transaction(async |tx| tokens::migrate(tx).await)
        .await
}

async fn seed(tenant: &str, password: Option<&str>) {
    let password = match password {
        Some(password) => Some(laravel::hash::make(password).await.unwrap()),
        None => None,
    };
    create!(User {
        tenant_id: tenant,
        password,
    })
    .await
    .unwrap();
}

/// Runs `body` with an application and its two tenants, whose users have `password`.
async fn with_app(
    setup: Setup,
    password: Option<&'static str>,
    body: impl AsyncFnOnce(&Application, [&str; 2]),
) {
    let Some(url) = database_url(setup.label) else {
        return;
    };
    let app = &app(setup);
    app.travel_to("2026-12-27T09:00:00Z".parse::<Timestamp>().unwrap());
    let keys = [
        process_key(&format!("api_{}_a", setup.label)),
        process_key(&format!("api_{}_b", setup.label)),
    ];
    app.scope(async || {
        with_database(&url, &central(setup.label), async {
            app.command("migrate").await.assert_successful();
            if setup.mode == Mode::SingleDatabase {
                create_tables().await.unwrap();
                for key in &keys {
                    tenancy::run(&Team(key.clone()), seed(key, password))
                        .await
                        .unwrap();
                }
                Box::pin(body(app, [&keys[0], &keys[1]])).await;
                return;
            }
            with_keys(&url, keys.to_vec(), |teams| async move {
                for team in &teams {
                    tenancy::run(team, async {
                        create_tables().await.unwrap();
                        seed(&team.0, password).await;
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

/// A browser, or another client, and the cookies and token it has.
#[derive(Clone)]
struct Client<'a> {
    app: &'a Application,
    cookies: BTreeMap<String, String>,
    bearer: Option<String>,
}

impl<'a> Client<'a> {
    const fn new(app: &'a Application) -> Self {
        Self {
            app,
            cookies: BTreeMap::new(),
            bearer: None,
        }
    }

    fn with_token(app: &'a Application, token: &str) -> Self {
        Self {
            bearer: Some(token.to_owned()),
            ..Self::new(app)
        }
    }

    /// The same client with only the cookies whose name starts with `name`.
    fn only(&self, name: &str) -> Self {
        let mut client = self.clone();
        client.cookies.retain(|cookie, _| cookie.starts_with(name));
        assert!(
            !client.cookies.is_empty(),
            "no {name} in {:?}",
            self.cookies
        );
        client
    }

    /// `GET path` on `tenant`'s site, or the central one for `""`.
    async fn get(&mut self, tenant: &str, path: &str) -> (u16, String) {
        let mut request = self.app.get(path).header("accept", "application/json");
        request = if tenant.is_empty() {
            request.header("host", "central.test")
        } else {
            request.header("x-tenant", tenant)
        };
        if let Some(token) = &self.bearer {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        if !self.cookies.is_empty() {
            let cookies: Vec<String> = self
                .cookies
                .iter()
                .map(|(name, value)| format!("{name}={value}"))
                .collect();
            request = request.header("cookie", cookies.join("; "));
        }
        let response = request.await;
        for cookie in response.headers().get_all("set-cookie") {
            let cookie = cookie.to_str().unwrap();
            let (name, value) = cookie.split(';').next().unwrap().split_once('=').unwrap();
            if value.is_empty() {
                self.cookies.remove(name);
            } else {
                self.cookies.insert(name.to_owned(), value.to_owned());
            }
        }
        (response.status().as_u16(), response.text())
    }

    async fn ok(&mut self, tenant: &str, path: &str) -> String {
        let (status, body) = self.get(tenant, path).await;
        assert_eq!(status, 200, "{path}: {body}");
        body
    }

    /// Sign in on `tenant`'s site, with a remember-me cookie.
    async fn signed_in(app: &'a Application, tenant: &str) -> Self {
        let mut client = Self::new(app);
        assert_eq!(client.ok(tenant, "/login").await, "signed in");
        client
    }
}

fn session_cookie() -> String {
    laravel::config().session.cookie.clone()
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

/// Runs `sql` in `tenant`'s scope, and gives its first value.
async fn value(tenant: &str, sql: &str) -> String {
    tenancy::run(&Team(tenant.to_owned()), support::scalar(sql))
        .await
        .unwrap()
}

/// Makes tenant `b`'s user and first token exact copies of tenant `a`'s, as copying the database
/// does.
async fn copy_the_user_and_token(a: &str, b: &str) {
    const USER: [&str; 2] = ["password", "remember_token"];
    for (table, columns) in [("users", &USER[..]), ("personal_access_tokens", &["token"])] {
        for column in columns {
            let copied = value(a, &format!("SELECT {column} FROM {table} WHERE id = 1")).await;
            tenancy::run(
                &Team(b.to_owned()),
                support::execute(&format!(
                    "UPDATE {table} SET {column} = '{copied}' WHERE id = 1"
                )),
            )
            .await
            .unwrap();
        }
    }
}

/// A new token of `tenant`'s user.
async fn new_token(tenant: &str) -> String {
    let user = stored(tenant).await;
    tenancy::run(&Team(tenant.to_owned()), async {
        let token = PersonalAccessToken::create(&user, "a script").await?;
        Ok::<_, laravel::Error>(token.plain_text().to_owned())
    })
    .await
    .unwrap()
    .unwrap()
}

const MODES: [(&str, Mode); 2] = [("s", Mode::SingleDatabase), ("d", Mode::Database)];

// ---- stateful_api()

/// An API route that would take any tenant's session never starts to serve.
#[tokio::test]
async fn an_api_that_doesnt_bind_its_sessions_is_refused_at_boot() {
    for (label, mode) in [("refused_s", MODES[0].1), ("refused_d", MODES[1].1)] {
        let setup = Setup {
            bind: false,
            ..setup(label, mode)
        };
        let error = app(setup).boot().await.unwrap_err();
        let Some(TenancyError::UnboundStatefulApi { routes }) = error.downcast_ref() else {
            panic!("{error}");
        };
        assert_eq!(
            routes,
            &["GET /api/central/me", "GET /api/me", "GET /api/user"],
            "only the API's routes"
        );
        assert!(error.to_string().contains("`BindSessionToTenant`"));
    }
}

/// What the check is for. Per tenant database, tenant `a`'s session cookie on tenant `b`'s API
/// finds the user with the same ID. The framework compares a fingerprint of the password hash,
/// which is the same for every user without a password, and for a copied one.
#[tokio::test]
async fn an_unbound_session_signs_in_as_the_other_tenants_user_per_tenant_database() {
    let unbound = |label| Setup {
        bind: false,
        allow_unbound: true,
        ..setup(label, Mode::Database)
    };
    with_app(unbound("sso_d"), None, async |app, [a, b]| {
        let mut browser = Client::signed_in(app, a).await;
        assert_eq!(browser.ok(a, "/api/me").await, format!("1 of {a}"));
        let mut session = browser.only(&session_cookie());
        assert_eq!(session.ok(b, "/api/me").await, format!("1 of {b}"));
        // The remember-me cookie holds a token of the user's own.
        let mut remembered = browser.only("remember_web");
        assert_eq!(remembered.ok(b, "/api/me").await, "guest");
    })
    .await;
    with_app(unbound("pass_d"), Some("secret"), async |app, [a, b]| {
        // Two users with the same password have different hashes.
        let mut browser = Client::signed_in(app, a).await;
        let mut session = browser.only(&session_cookie());
        assert_eq!(session.ok(b, "/api/me").await, "guest");
        browser = Client::signed_in(app, a).await;
        new_token(a).await;
        new_token(b).await;
        copy_the_user_and_token(a, b).await;
        for cookie in [&session_cookie(), "remember_web"] {
            let mut carried = browser.only(cookie);
            assert_eq!(carried.ok(b, "/api/me").await, format!("1 of {b}"));
        }
    })
    .await;
}

/// In a single database `TenantUsers` finds only the tenant's own users.
#[tokio::test]
async fn an_unbound_session_is_a_guest_elsewhere_in_a_single_database() {
    let setup = Setup {
        bind: false,
        allow_unbound: true,
        ..setup("sso_s", Mode::SingleDatabase)
    };
    with_app(setup, None, async |app, [a, b]| {
        let browser = Client::signed_in(app, a).await;
        for cookie in [&session_cookie(), "remember_web"] {
            let mut carried = browser.only(cookie);
            assert_eq!(carried.ok(b, "/api/me").await, "guest");
        }
    })
    .await;
}

/// The safe setup: the API answers the tenant's own browser, and refuses every other tenant's
/// session, and a tenant's on the central API, whatever the users' passwords.
#[tokio::test]
async fn a_bound_api_refuses_another_tenants_session_in_both_modes() {
    for (label, mode, password) in [
        ("bound_s", Mode::SingleDatabase, None),
        ("bound_d", Mode::Database, None),
        ("bound_p", Mode::Database, Some("secret")),
    ] {
        with_app(setup(label, mode), password, async |app, [a, b]| {
            let user = stored(a).await.id;
            let mut browser = Client::signed_in(app, a).await;
            assert_eq!(browser.ok(a, "/api/me").await, format!("{user} of {a}"));
            assert_eq!(browser.ok(a, "/api/user").await, format!("{user} of {a}"));
            for elsewhere in [(b, "/api/me"), ("", "/api/central/me")] {
                let mut carried = Client::signed_in(app, a).await.only(&session_cookie());
                let (status, body) = carried.get(elsewhere.0, elsewhere.1).await;
                assert_eq!(status, 403, "{elsewhere:?}: {body}");
            }
            // A remember-me cookie alone starts a session of tenant `b`'s, for nobody.
            let mut remembered = browser.only("remember_web");
            assert_eq!(remembered.ok(b, "/api/me").await, "guest");
            assert_eq!(browser.ok(a, "/api/me").await, format!("{user} of {a}"));
        })
        .await;
    }
}

/// A copied database holds its users' remember tokens and personal access tokens, and the
/// framework compares nothing else. Clear them when you copy a tenant.
#[tokio::test]
async fn known_limit_a_copied_tenant_accepts_the_originals_tokens() {
    with_app(
        setup("copied", Mode::Database),
        Some("secret"),
        async |app, [a, b]| {
            let browser = Client::signed_in(app, a).await;
            let token = new_token(a).await;
            new_token(b).await;
            copy_the_user_and_token(a, b).await;
            assert_eq!(
                browser.only(&session_cookie()).get(b, "/api/me").await.0,
                403
            );
            let mut remembered = browser.only("remember_web");
            assert_eq!(remembered.ok(b, "/api/me").await, format!("1 of {b}"));
            let mut script = Client::with_token(app, &token);
            assert_eq!(script.ok(b, "/api/me").await, format!("1 of {b}"));

            tenancy::run(&Team(b.to_owned()), async {
                support::execute("UPDATE users SET remember_token = NULL").await;
                support::execute("DELETE FROM personal_access_tokens").await;
            })
            .await
            .unwrap();
            assert_eq!(browser.only("remember_web").ok(b, "/api/me").await, "guest");
            assert_eq!(script.ok(b, "/api/me").await, "guest");
        },
    )
    .await;
}

/// `BindSessionToTenant` lets a request through that has no session to bind.
#[tokio::test]
async fn a_bound_api_serves_clients_without_a_session_in_both_modes() {
    for (label, mode) in [("bearer_s", MODES[0].1), ("bearer_d", MODES[1].1)] {
        with_app(setup(label, mode), None, async |app, [a, _]| {
            let user = stored(a).await.id;
            let mut nobody = Client::new(app);
            assert_eq!(nobody.ok(a, "/api/me").await, "guest");
            assert_eq!(nobody.get(a, "/api/user").await.0, 401);
            assert!(nobody.cookies.is_empty());

            let mut script = Client::with_token(app, &new_token(a).await);
            assert_eq!(script.ok(a, "/api/me").await, format!("{user} of {a}"));
            assert_eq!(script.ok(a, "/api/user").await, format!("{user} of {a}"));
            // The token decides, whatever cookies come with it.
            let browser = Client::signed_in(app, a).await;
            script.cookies = browser.cookies.clone();
            script.bearer = Some("not a token".to_owned());
            assert_eq!(script.ok(a, "/api/me").await, "guest");
            assert_eq!(script.get(a, "/api/user").await.0, 401);
        })
        .await;
    }
}

/// `StartSession` after `BindSessionToTenant`: the session is never bound, so it isn't used.
#[tokio::test]
async fn a_session_started_after_the_binding_is_refused() {
    with_app(setup("late", Mode::Database), None, async |app, [a, b]| {
        let browser = Client::signed_in(app, a).await;
        for (tenant, mut client) in [(a, browser.clone()), (b, browser), (a, Client::new(app))] {
            let before = client.cookies.clone();
            let (status, body) = client.get(tenant, "/late/me").await;
            assert_eq!(status, 500, "{body}");
            assert_eq!(
                client.cookies, before,
                "no session cookie of the late session"
            );
        }
    })
    .await;
}

/// A session that support opened stays marked on the API.
#[tokio::test]
async fn an_impersonation_is_known_on_the_api() {
    with_app(setup("imp", Mode::Database), None, async |app, [a, _]| {
        let token = Impersonation::new::<User>(&Team(a.to_owned()), 1)
            .started_by("support")
            .redirect_to("/me")
            .unwrap()
            .create()
            .await
            .unwrap();
        let mut browser = Client::new(app);
        let (status, body) = browser
            .get(a, &format!("/impersonate/{}", token.secret()))
            .await;
        assert_eq!(status, 302, "{body}");
        let who = format!("1 of {a}, impersonated");
        assert_eq!(browser.ok(a, "/me").await, who);
        assert_eq!(browser.ok(a, "/api/me").await, who);
    })
    .await;
}

/// With a cookie per tenant on one host, `ScopeSessionCookies` has to run before `stateful_api()`
/// reads the cookies, so it goes with the global middleware. In the `web` group only, the API sees
/// no session of the tenant's: a guest, never someone else.
#[tokio::test]
async fn a_cookie_per_tenant_reaches_the_api_from_the_global_middleware() {
    for (label, scoped) in [("scope_g", Scoped::Global), ("scope_w", Scoped::Web)] {
        let setup = Setup {
            scoped,
            ..setup(label, Mode::Database)
        };
        with_app(setup, None, async |app, [a, b]| {
            let mut browser = Client::new(app);
            for tenant in [a, b] {
                assert_eq!(browser.ok(tenant, "/login").await, "signed in");
            }
            for tenant in [a, b] {
                let who = format!("1 of {tenant}");
                assert_eq!(browser.ok(tenant, "/me").await, who);
                let on_the_api = if scoped == Scoped::Global {
                    &who
                } else {
                    "guest"
                };
                assert_eq!(browser.ok(tenant, "/api/me").await, on_the_api);
            }
            // A central session in the same browser.
            assert_eq!(browser.ok("", "/central/visit").await, "visit 1");
            let (status, body) = browser.get(a, "/api/me").await;
            if scoped == Scoped::Global {
                assert_eq!((status, body), (200, format!("1 of {a}")));
                assert_eq!(browser.ok("", "/central/visit").await, "visit 2");
            } else {
                // The API took the central session for the tenant's, and refused it.
                assert_eq!(status, 403, "{body}");
            }
        })
        .await;
    }
}

// ---- Personal access tokens

/// Tenant `a`'s token on tenant `b`'s API, where per tenant database the token's ID and the user's
/// are the same.
#[tokio::test]
async fn a_token_is_refused_on_another_tenant_in_both_modes() {
    for (label, mode) in [("token_s", MODES[0].1), ("token_d", MODES[1].1)] {
        with_app(setup(label, mode), None, async |app, [a, b]| {
            let (first, second) = (new_token(a).await, new_token(b).await);
            let ids = [stored(a).await.id, stored(b).await.id];
            assert_eq!(ids[0] == ids[1], mode == Mode::Database);
            for (token, id, own, other) in [(&first, ids[0], a, b), (&second, ids[1], b, a)] {
                let mut script = Client::with_token(app, token);
                assert_eq!(script.ok(own, "/api/me").await, format!("{id} of {own}"));
                assert_eq!(script.ok(other, "/api/me").await, "guest");
                assert_eq!(script.get(other, "/api/user").await.0, 401);
                // The central database may have no tokens at all.
                let (_, body) = script.get("", "/api/central/me").await;
                assert!(!body.contains(" of "), "{body}");
                let (status, body) = script.get("no-such-tenant", "/api/me").await;
                assert_eq!(status, 404, "{body}");
            }
        })
        .await;
    }
}

/// Listing, finding and revoking stay with the tenant's user.
#[tokio::test]
async fn a_users_tokens_are_the_tenants_in_both_modes() {
    for (label, mode) in [("own_s", MODES[0].1), ("own_d", MODES[1].1)] {
        with_app(setup(label, mode), None, async |app, [a, b]| {
            new_token(a).await;
            let kept = new_token(b).await;
            let user = stored(a).await;
            tenancy::run(&Team(a.to_owned()), async {
                let tokens = PersonalAccessToken::of(&user).await.unwrap();
                assert_eq!(tokens.len(), 1);
                assert_eq!(PersonalAccessToken::revoke_all(&user).await.unwrap(), 1);
                assert_eq!(PersonalAccessToken::of(&user).await.unwrap().len(), 0);
            })
            .await
            .unwrap();
            let who = format!("{} of {b}", stored(b).await.id);
            assert_eq!(Client::with_token(app, &kept).ok(b, "/api/me").await, who);
        })
        .await;
    }
}

/// `auth:prune-tokens` prunes the default connection's table. Per tenant database that's a
/// tenant's when `tenants:run` runs it, which needs nothing registered.
#[tokio::test]
async fn expired_tokens_are_pruned_for_each_tenant() {
    const COUNT: &str = "SELECT COUNT(*) FROM personal_access_tokens";
    with_app(
        setup("prune_d", Mode::Database),
        None,
        async |app, [a, b]| {
            for tenant in [a, b] {
                let user = stored(tenant).await;
                tenancy::run(&Team(tenant.to_owned()), async {
                    PersonalAccessToken::create(&user, "old")
                        .expires_in(1.hour())
                        .await
                        .unwrap();
                })
                .await
                .unwrap();
                new_token(tenant).await;
                assert_eq!(value(tenant, COUNT).await, "2");
            }
            app.travel(3.days());
            app.command(&format!("tenants:run auth:prune-tokens --tenant={a}"))
                .await
                .assert_successful();
            assert_eq!(value(a, COUNT).await, "1");
            assert_eq!(value(b, COUNT).await, "2");
            app.command(&format!(
                "tenants:run auth:prune-tokens --tenant={b} -- --hours=100"
            ))
            .await
            .assert_successful();
            assert_eq!(value(b, COUNT).await, "2");
        },
    )
    .await;
}

static SEEN: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// [`whoami`], recorded: the response is a `500` whoever it was.
async fn recorded(auth: Auth<User>) -> laravel::Result<String> {
    let who = whoami(auth).await?;
    SEEN.lock().unwrap().push(who.clone());
    Ok(who)
}

/// The framework trims and decodes a cookie's name, so another spelling of the session cookie is
/// dropped as well when `StartSession` comes after the binding.
#[tokio::test]
async fn a_respelled_cookie_doesnt_sign_in_after_the_binding() {
    with_app(setup("enc", Mode::Database), None, async |app, [a, b]| {
        let browser = Client::signed_in(app, a).await;
        for cookie in [session_cookie().as_str(), "remember_web"] {
            for name in [
                cookie.to_owned(),
                cookie.replacen('_', "%5F", 1),
                cookie.replacen('_', "%5f", 1),
                format!("{cookie} "),
            ] {
                SEEN.lock().unwrap().clear();
                let response = app
                    .get("/late/recorded")
                    .header("x-tenant", b)
                    .header("cookie", format!("{name}={}", browser.cookies[cookie]))
                    .await;
                assert_eq!(response.status(), 500);
                assert_eq!(*SEEN.lock().unwrap(), ["guest"], "{name:?}");
            }
        }
    })
    .await;
}

/// Respelled, or under another tenant's name, on routes in the right order: refused or a guest.
#[tokio::test]
async fn a_respelled_cookie_is_refused_on_a_bound_route() {
    for (label, scoped) in [
        ("ordn", Scoped::No),
        ("ordw", Scoped::Web),
        ("ordg", Scoped::Global),
    ] {
        let setup = Setup {
            scoped,
            ..setup(label, Mode::Database)
        };
        with_app(setup, None, async |app, [a, b]| {
            let browser = Client::signed_in(app, a).await;
            for (cookie, value) in &browser.cookies {
                let plain = cookie.trim_end_matches(&format!("_{a}")).to_owned();
                let names = [cookie.clone(), plain.clone(), format!("{plain}_{b}")];
                for name in names
                    .iter()
                    .flat_map(|name| [name.replacen('_', "%5F", 1), name.clone()])
                {
                    for path in ["/me", "/api/me"] {
                        let response = app
                            .get(path)
                            .header("accept", "application/json")
                            .header("x-tenant", b)
                            .header("cookie", format!("{name}={value}"))
                            .await;
                        let (status, body) = (response.status().as_u16(), response.text());
                        assert!(
                            status == 403 || body == "guest",
                            "{path} {name}: {status} {body}"
                        );
                    }
                }
            }
        })
        .await;
    }
}

/// One table holds every tenant's tokens in a single database, so pruning them for one tenant is
/// refused.
#[tokio::test]
async fn pruning_one_tenants_tokens_is_refused_in_a_single_database() {
    const COUNT: &str = "SELECT COUNT(*) FROM personal_access_tokens";
    with_app(
        setup("prune_s", Mode::SingleDatabase),
        None,
        async |app, [a, b]| {
            for tenant in [a, b] {
                let user = stored(tenant).await;
                tenancy::run(&Team(tenant.to_owned()), async {
                    PersonalAccessToken::create(&user, "old")
                        .expires_in(1.hour())
                        .await
                        .unwrap();
                })
                .await
                .unwrap();
            }
            app.travel(3.days());
            app.command(&format!("tenants:run auth:prune-tokens --tenant={a}"))
                .await
                .assert_failed();
            assert_eq!(value(a, COUNT).await, "2");
        },
    )
    .await;
}

/// A session cookie whose name the framework percent-encodes, with `ScopeSessionCookies`.
#[tokio::test]
async fn a_name_the_framework_encodes_stays_signed_in() {
    for (label, scoped) in [("nmno", Scoped::No), ("nmglobal", Scoped::Global)] {
        let setup = Setup {
            scoped,
            ..setup(label, Mode::Database)
        };
        with_app(setup, None, async |app, [a, _]| {
            let mut browser = Client::signed_in(app, a).await;
            browser
                .cookies
                .retain(|name, _| !name.starts_with("remember"));
            assert_eq!(browser.ok(a, "/me").await, format!("1 of {a}"), "{label}");
        })
        .await;
    }
}

/// Spellings with malformed escapes, on the late route: the handler must see a guest.
#[tokio::test]
async fn malformed_escapes_never_sign_in() {
    with_app(setup("mal", Mode::Database), None, async |app, [a, b]| {
        let browser = Client::signed_in(app, a).await;
        let value = &browser.cookies[&session_cookie()];
        for name in [
            "%6caravel_session",
            "%6Caravel%5fsession",
            "laravel%255Fsession",
            "laravel%5session",
            "laravel%5Fsession%",
            "%zzlaravel%5Fsession",
            "laravel%+5session",
            "%20laravel_session",
            "laravel%5Fsession%20",
            "laravel%5Fsession%00",
            "\tlaravel%5Fsession\t",
            "laravel%C3session",
            "x=1;laravel%5Fsession",
            "=;laravel%5Fsession",
            "bad%;laravel%5Fsession",
        ] {
            SEEN.lock().unwrap().clear();
            let r = app
                .get("/late/recorded")
                .header("x-tenant", b)
                .header("cookie", format!("{name}={value}"))
                .await;
            assert_eq!(*SEEN.lock().unwrap(), ["guest"], "{name:?} {}", r.status());
        }
    })
    .await;
}
