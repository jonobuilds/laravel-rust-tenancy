//! Listeners for the framework's `LoggedIn` and `UserAuthenticated` events can tell an
//! impersonated or handed-over login from a user's own, in both modes.

#![allow(
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::large_futures,
    clippy::too_many_lines,
    missing_docs
)]

mod support;

use std::sync::{LazyLock, Mutex, PoisonError};

use laravel::Application;
use laravel::auth::events::{LoggedIn, UserAuthenticated};
use laravel::auth::{Auth, Authenticatable, RememberToken, UserProvider};
use laravel::config::Env;
use laravel::cookie::EncryptCookies;
use laravel::event::Event;
use laravel::hash::PasswordHash;
use laravel::http::{Middleware, Next, Redirect, Request, Response};
use laravel::model::{self, model};
use laravel::routing::{Params, Router};
use laravel::session::{Session, StartSession};
use laravel::testing::{MakesConsoleRequests as _, MakesHttpRequests as _, TestResponse};
use laravel_rust_tenancy::auth::{
    EnsureUserBelongsToTenant, LoginOrigin, TenantUser, TenantUsers, login_origin,
};
use laravel_rust_tenancy::handoff::{self, Handoff};
use laravel_rust_tenancy::impersonation::{self, Impersonation};
use laravel_rust_tenancy::middleware::{
    BindSessionToTenant, EnsureCentral, InitializeTenancy, InitializeTenancyFromOrigin,
};
use laravel_rust_tenancy::models::TenantModel as _;
use laravel_rust_tenancy::resolvers::{SubdomainResolver, find_with};
use laravel_rust_tenancy::{Mode, TenantKey, Tenants, belongs_to_tenant, tenancy};
use support::{
    PREFIX, Team, database_builder_on, database_url, execute, process_key, url_or_unreachable,
    with_database, with_database_name,
};

const APP_KEY: &str = "base64:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";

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

/// A user type with no session guard, so logging one in fails.
#[derive(Clone)]
pub struct Operator;

impl Authenticatable for Operator {
    type Id = i64;
    fn auth_id(&self) -> i64 {
        1
    }
    fn auth_password(&self) -> Option<&PasswordHash> {
        None
    }
    fn remember_token(&self) -> Option<&str> {
        None
    }
}

impl TenantUser for Operator {
    fn user_tenant_key(&self) -> Option<&str> {
        None
    }

    fn belongs_to_current_tenant(&self) -> bool {
        true
    }
}

/// What the listeners saw, as `(email, event and origin)`.
static SEEN: LazyLock<Mutex<Vec<(String, String)>>> = LazyLock::new(Mutex::default);

fn describe(origin: LoginOrigin) -> String {
    match origin {
        LoginOrigin::Direct => "direct".into(),
        LoginOrigin::Impersonation(by) => {
            format!("impersonated as {} by {}", by.user_id, by.started_by)
        }
        LoginOrigin::Handoff => "handoff".into(),
        other => format!("{other:?}").to_lowercase(),
    }
}

fn saw(user: &User, event: &str) {
    SEEN.lock().unwrap_or_else(PoisonError::into_inner).push((
        user.email.clone(),
        format!("{event}: {}", describe(login_origin())),
    ));
}

/// What the listeners saw of `email` since the last call.
fn seen(email: &str) -> Vec<String> {
    let mut all = SEEN.lock().unwrap_or_else(PoisonError::into_inner);
    let (its, rest) = all.drain(..).partition(|(of, _)| of == email);
    *all = rest;
    let its: Vec<(String, String)> = its;
    its.into_iter().map(|(_, event)| event).collect()
}

async fn find_user(id: String) -> laravel::Result<Option<User>> {
    let Ok(id) = id.parse::<i64>() else {
        return Ok(None);
    };
    User::for_tenant()?.filter(User::id.eq(id)).first().await
}

/// A user's own sign-in, however the application checks who they are.
async fn sign_in(Params(id): Params<String>, auth: Auth<User>) -> laravel::Result<&'static str> {
    auth.login(&find_user(id).await?.expect("a user")).await?;
    Ok("signed in")
}

async fn impersonate(Params(token): Params<String>, request: Request) -> laravel::Result<Redirect> {
    impersonation::consume::<User, _, _>(request, &token, find_user).await
}

async fn arrive(Params(token): Params<String>, request: Request) -> laravel::Result<Redirect> {
    handoff::consume::<User, _, _>(request, &token, find_user).await
}

/// The framework holds the events of a login inside a transaction until it commits.
async fn arrive_in_transaction(
    Params(token): Params<String>,
    request: Request,
) -> laravel::Result<Redirect> {
    laravel::db::transaction(async |_tx| {
        handoff::consume::<User, _, _>(request, &token, find_user).await
    })
    .await
}

async fn operator(_id: String) -> laravel::Result<Option<Operator>> {
    Ok(Some(Operator))
}

async fn impersonate_operator(
    Params(token): Params<String>,
    request: Request,
) -> laravel::Result<Redirect> {
    impersonation::consume::<Operator, _, _>(request, &token, operator).await
}

async fn arrive_operator(
    Params(token): Params<String>,
    request: Request,
) -> laravel::Result<Redirect> {
    handoff::consume::<Operator, _, _>(request, &token, operator).await
}

/// The signed-in user, and what the session and the package say of them.
async fn me(auth: Auth<User>, session: Session) -> laravel::Result<String> {
    let who = auth
        .user()
        .await?
        .map_or_else(|| "guest".to_owned(), |user| user.email);
    let marked = impersonation::current(&session).is_some();
    Ok(format!(
        "{who}, marked: {marked}, {}",
        describe(login_origin())
    ))
}

async fn end(session: Session) -> laravel::Result<String> {
    impersonation::end(&session).await?;
    Ok(describe(login_origin()))
}

async fn origin() -> String {
    describe(login_origin())
}

/// Loads the signed-in user, as a rate limiter or an activity log does.
#[derive(Clone)]
struct LoadsUser;

impl Middleware for LoadsUser {
    async fn handle(&self, request: Request, next: Next) -> laravel::Result<Response> {
        request.user::<User>().await?;
        Ok(next.run(request).await)
    }
}

fn routes(route: &mut Router) {
    let teams = || find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) });
    route.get("/undecided", origin);
    route.get("/undecided/me", me);
    // The user is loaded before the tenant is known.
    route
        .middleware(LoadsUser)
        .middleware(InitializeTenancy::new(SubdomainResolver::new(), teams()))
        .group(|route| {
            route.get("/early/me", me);
        });
    // Each middleware that tells the package about the session, alone. `api_routes` has the last.
    route.middleware(EnsureCentral).group(|route| {
        route.get("/only-central", origin);
    });
    route
        .middleware(InitializeTenancyFromOrigin::new(
            SubdomainResolver::new(),
            teams(),
        ))
        .group(|route| {
            route.get("/only-from-origin", origin);
        });
    route
        .middleware(EnsureCentral)
        .middleware(BindSessionToTenant)
        .group(|route| {
            route.get("/central", origin);
        });
    route
        .middleware(InitializeTenancy::new(SubdomainResolver::new(), teams()))
        .middleware(BindSessionToTenant)
        .middleware(EnsureUserBelongsToTenant::<User>::new())
        .group(|route| {
            route.get("/sign-in/{id}", sign_in);
            route.get("/impersonate/{token}", impersonate);
            route.get("/handoff/{token}", arrive);
            route.get("/handoff-in-transaction/{token}", arrive_in_transaction);
            route.get("/impersonate-operator/{token}", impersonate_operator);
            route.get("/handoff-operator/{token}", arrive_operator);
            route.get("/me", me);
            route.get("/end", end);
        });
    // Without `BindSessionToTenant`.
    route
        .middleware(InitializeTenancy::new(SubdomainResolver::new(), teams()))
        .group(|route| {
            route.get("/unbound/me", me);
        });
}

/// Routes with no session when the tenant is decided.
fn api_routes(route: &mut Router) {
    let teams = find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) });
    route
        .middleware(InitializeTenancy::new(SubdomainResolver::new(), teams))
        .group(|route| {
            route.get("/sessionless", origin);
            route
                .middleware(EncryptCookies::default())
                .middleware(StartSession)
                .middleware(BindSessionToTenant)
                .group(|route| {
                    route.get("/only-bound", origin);
                });
        });
}

fn central(label: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("origin_{label}")))
}

fn app(mode: Mode, label: &'static str) -> Application {
    app_with::<TenantUsers<model::Users<User>>>(mode, label)
}

fn app_with<P: UserProvider>(mode: Mode, label: &'static str) -> Application {
    let url = url_or_unreachable();
    database_builder_on(
        &url,
        &with_database_name(&url, &central(label)),
        move |config| {
            config.mode = mode;
            config.central_domains = vec!["saas.test".into()];
        },
    )
    .replace_env(Env::from_iter([
        ("APP_ENV", "testing"),
        ("APP_KEY", APP_KEY),
        ("APP_URL", "http://saas.test"),
    ]))
    .with_migrations(impersonation::migrations())
    .with_auth(|auth, _config| {
        auth.session::<P>();
    })
    .with_events(|events, _config| {
        events.listen(async |event: Event<LoggedIn<User>>| saw(&event.user, "logged in"));
        events.listen(async |event: Event<UserAuthenticated<User>>| {
            saw(&event.user, "authenticated");
        });
    })
    .with_services(|app| {
        app.instance(Tenants::new(find_with(|key: TenantKey| async move {
            Ok(Some(Team(key.into())))
        })));
    })
    .with_routing(|routing, _config| {
        routing.web(routes);
        routing.routes(api_routes);
    })
    .create()
}

const USERS: &str = "CREATE TABLE users (id BIGSERIAL PRIMARY KEY, tenant_id TEXT NOT NULL, \
                     email TEXT NOT NULL, password TEXT NOT NULL, remember_token TEXT)";

async fn insert_user(id: i64, tenant: &str, email: &str) {
    support::query("INSERT INTO users (id, tenant_id, email, password) VALUES ($1, $2, $3, $4)")
        .bind(id)
        .bind(tenant)
        .bind(email)
        .bind("not a hash")
        .statement()
        .await
        .unwrap();
}

/// A browser on one tenant's host: it sends back the cookies of its last response.
struct Browser<'a> {
    app: &'a Application,
    host: String,
    last: Option<TestResponse>,
}

impl<'a> Browser<'a> {
    fn new(app: &'a Application, team: &Team) -> Self {
        Self {
            app,
            host: format!("{}.saas.test", team.0),
            last: None,
        }
    }

    async fn visit(&mut self, path: &str, status: u16) -> String {
        let mut request = self
            .app
            .get(format!("http://{}{path}", self.host))
            .acting_as(&Operator);
        if let Some(last) = &self.last {
            request = request.with_cookies_from(last);
        }
        let response = request.await;
        assert_eq!(
            response.status().as_u16(),
            status,
            "{path}: {}",
            response.text()
        );
        let text = response.text();
        self.last = Some(response);
        text
    }
}

async fn impersonation_of<U: Authenticatable>(team: &Team, by: &str) -> String {
    let token = Impersonation::new::<U>(team, 1)
        .started_by(by)
        .create()
        .await
        .unwrap();
    token.secret().to_owned()
}

async fn handoff_of<U: Authenticatable>(team: &Team) -> String {
    let token = Handoff::new::<U>(team, 1).create().await.unwrap();
    token.secret().to_owned()
}

/// What both modes must do, for `team`'s user 1, `email`.
async fn listeners_can_tell(app: &Application, team: &Team, email: &str, mode: Mode) {
    let support = "impersonated as 1 by support:7";
    // `EnsureUserBelongsToTenant` loads the user before the handler in single-database mode only.
    let arriving_as = |origin: &str| match mode {
        Mode::SingleDatabase => vec![format!("authenticated: {origin}")],
        _ => Vec::new(),
    };

    // Their own sign-in, and their next request.
    let mut own = Browser::new(app, team);
    own.visit("/sign-in/1", 200).await;
    assert_eq!(seen(email), ["logged in: direct", "authenticated: direct"]);
    assert_eq!(
        own.visit("/me", 200).await,
        format!("{email}, marked: false, direct")
    );
    assert_eq!(seen(email), ["authenticated: direct"]);

    // An impersonation, for its login and every later request.
    let mut operator = Browser::new(app, team);
    let token = impersonation_of::<User>(team, "support:7").await;
    operator.visit(&format!("/impersonate/{token}"), 302).await;
    assert_eq!(
        seen(email),
        [
            format!("logged in: {support}"),
            format!("authenticated: {support}")
        ]
    );
    assert_eq!(
        operator.visit("/me", 200).await,
        format!("{email}, marked: true, {support}")
    );
    assert_eq!(seen(email), [format!("authenticated: {support}")]);
    // On a route without `BindSessionToTenant` too.
    operator.visit("/unbound/me", 200).await;
    assert_eq!(seen(email), [format!("authenticated: {support}")]);

    // A handoff in that session: the request starts impersonated, and ends as the user's own.
    let token = handoff_of::<User>(team).await;
    operator.visit(&format!("/handoff/{token}"), 302).await;
    assert_eq!(
        seen(email),
        [
            arriving_as(support),
            vec!["logged in: handoff".into(), "authenticated: handoff".into()]
        ]
        .concat()
    );
    assert_eq!(
        operator.visit("/me", 200).await,
        format!("{email}, marked: false, direct")
    );
    assert_eq!(seen(email), ["authenticated: direct"]);

    // A handoff whose events wait for a transaction to commit.
    let mut arriving = Browser::new(app, team);
    let token = handoff_of::<User>(team).await;
    arriving
        .visit(&format!("/handoff-in-transaction/{token}"), 302)
        .await;
    assert_eq!(
        seen(email),
        ["logged in: handoff", "authenticated: handoff"]
    );

    // An impersonation over a user's own session, then the end of it.
    let token = impersonation_of::<User>(team, "support:7").await;
    own.visit(&format!("/impersonate/{token}"), 302).await;
    assert_eq!(
        seen(email),
        [
            arriving_as("direct"),
            vec![
                format!("logged in: {support}"),
                format!("authenticated: {support}")
            ]
        ]
        .concat()
    );
    assert_eq!(own.visit("/end", 200).await, "direct");
    seen(email);
    assert_eq!(own.visit("/me", 200).await, "guest, marked: false, direct");
    own.visit("/sign-in/1", 200).await;
    assert_eq!(seen(email), ["logged in: direct", "authenticated: direct"]);
}

/// A login that fails leaves the session as it was.
async fn a_failed_login_leaves_no_trace(app: &Application, team: &Team, email: &str) {
    let mut own = Browser::new(app, team);
    own.visit("/sign-in/1", 200).await;
    let token = impersonation_of::<Operator>(team, "support:8").await;
    own.visit(&format!("/impersonate-operator/{token}"), 500)
        .await;
    assert_eq!(
        own.visit("/me", 200).await,
        format!("{email}, marked: false, direct")
    );

    let mut operator = Browser::new(app, team);
    let token = impersonation_of::<User>(team, "support:7").await;
    operator.visit(&format!("/impersonate/{token}"), 302).await;
    let still = format!("{email}, marked: true, impersonated as 1 by support:7");
    let token = handoff_of::<Operator>(team).await;
    operator
        .visit(&format!("/handoff-operator/{token}"), 500)
        .await;
    assert_eq!(operator.visit("/me", 200).await, still);
    let token = impersonation_of::<Operator>(team, "support:8").await;
    operator
        .visit(&format!("/impersonate-operator/{token}"), 500)
        .await;
    assert_eq!(operator.visit("/me", 200).await, still);
    seen(email);
}

/// Where nobody is signed in, or there's no session to read.
async fn without_a_login(app: &Application, team: &Team) {
    let on = |host: &str, path: &str| app.get(format!("http://{host}{path}"));
    on("saas.test", "/central").await.assert_see("direct");
    // No middleware of the package's has seen the session, which could be an impersonated one.
    on("saas.test", "/undecided").await.assert_see("unknown");
    on("saas.test", "/only-central").await.assert_see("direct");
    on("saas.test", "/only-from-origin")
        .header("origin", format!("http://{}.saas.test", team.0))
        .await
        .assert_see("direct");
    on(&format!("{}.saas.test", team.0), "/sessionless")
        .await
        .assert_see("unknown");
    on(&format!("{}.saas.test", team.0), "/only-bound")
        .await
        .assert_see("direct");
    // Not in a request.
    assert_eq!(login_origin(), LoginOrigin::Unknown);
    assert!(!login_origin().is_direct());
}

fn database_app() -> Application {
    app(Mode::Database, "db")
}

#[laravel::test(app = database_app)]
async fn listeners_can_tell_in_database_per_tenant_mode(app: Application) {
    let Some(url) = database_url("listeners_can_tell_in_database_per_tenant_mode") else {
        return;
    };
    with_database(&url, &central("db"), async {
        app.command("migrate").await.assert_successful();
        support::with_tenants(&url, &["origina"], |teams| async move {
            let team = &teams[0];
            let key = team.0.clone();
            Box::pin(tenancy::run(team, async move {
                execute(USERS).await;
                insert_user(1, &key, "a@db.test").await;
            }))
            .await
            .unwrap();
            Box::pin(listeners_can_tell(&app, team, "a@db.test", Mode::Database)).await;
            Box::pin(a_failed_login_leaves_no_trace(&app, team, "a@db.test")).await;
            without_a_login(&app, team).await;
        })
        .await;
    })
    .await;
}

fn single_app() -> Application {
    app(Mode::SingleDatabase, "single")
}

#[laravel::test(app = single_app)]
async fn listeners_can_tell_in_single_database_mode(app: Application) {
    let Some(url) = database_url("listeners_can_tell_in_single_database_mode") else {
        return;
    };
    with_database(&url, &central("single"), async {
        app.command("migrate").await.assert_successful();
        execute(USERS).await;
        insert_user(1, "acme", "a@single.test").await;
        let team = Team("acme".into());
        Box::pin(listeners_can_tell(
            &app,
            &team,
            "a@single.test",
            Mode::SingleDatabase,
        ))
        .await;
        Box::pin(a_failed_login_leaves_no_trace(&app, &team, "a@single.test")).await;
        without_a_login(&app, &team).await;
    })
    .await;
}

fn unscoped_app() -> Application {
    app_with::<model::Users<User>>(Mode::SingleDatabase, "unscoped")
}

/// The framework's own user provider finds a user with no tenant in scope, so the event can come
/// before the package has seen the session.
#[laravel::test(app = unscoped_app)]
async fn an_impersonation_the_package_has_not_seen_is_never_direct(app: Application) {
    let Some(url) = database_url("an_impersonation_the_package_has_not_seen_is_never_direct")
    else {
        return;
    };
    with_database(&url, &central("unscoped"), async {
        app.command("migrate").await.assert_successful();
        execute(USERS).await;
        let email = "a@unscoped.test";
        insert_user(1, "acme", email).await;
        let team = Team("acme".into());
        let mut operator = Browser::new(&app, &team);
        let token = Box::pin(impersonation_of::<User>(&team, "support:7")).await;
        operator.visit(&format!("/impersonate/{token}"), 302).await;
        seen(email);
        for path in ["/undecided/me", "/early/me"] {
            let page = operator.visit(path, 200).await;
            assert!(
                page.starts_with(&format!("{email}, marked: true")),
                "{page}"
            );
            assert_eq!(seen(email), ["authenticated: unknown"], "{path}");
        }
    })
    .await;
}
