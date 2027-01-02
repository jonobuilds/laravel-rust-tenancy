//! Login handoff: a one-time token made centrally and redeemed on the tenant's own host, signing
//! the user in as themselves. The same checks as impersonation, and tokens of one purpose are
//! never redeemed as the other. On the driver `TENANCY_TEST_DRIVER` selects, in both modes.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(
    clippy::unused_async,
    clippy::large_futures,
    clippy::too_many_lines,
    missing_docs
)]

#[path = "support/lossy_proxy.rs"]
mod lossy_proxy;
mod support;

use std::sync::{LazyLock, Mutex, PoisonError};

use laravel::Application;
use laravel::auth::{Auth, Authenticatable, RememberToken};
use laravel::config::Env;
use laravel::config::database::Endpoint;
use laravel::event::Event;
use laravel::foundation::ApplicationBuilder;
use laravel::hash::PasswordHash;
use laravel::http::{Redirect, Request};
use laravel::model::{self, model};
use laravel::routing::{Params, Router};
use laravel::session::Session;
use laravel::testing::{MakesConsoleRequests as _, MakesHttpRequests as _, TestResponse};
use laravel::time::ToSpan as _;
use laravel_rust_tenancy::auth::{EnsureUserBelongsToTenant, TenantUser, TenantUsers};
use laravel_rust_tenancy::handoff::{self, Handoff, HandoffCompleted};
use laravel_rust_tenancy::impersonation::{self, Impersonation};
use laravel_rust_tenancy::middleware::{BindSessionToTenant, EnsureCentral, InitializeTenancy};
use laravel_rust_tenancy::models::TenantModel as _;
use laravel_rust_tenancy::resolvers::{SubdomainResolver, find_with};
use laravel_rust_tenancy::{Mode, TenancyError, TenantKey, Tenants, belongs_to_tenant, tenancy};
use lossy_proxy::{Lose, LossyProxy};
use support::{
    CENTRAL, PREFIX, Team, TestDriver, database_builder_on, database_url, execute, process_key,
    url_or_unreachable, with_database, with_database_name,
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

/// Handoffs the listener saw: `{tenant}:{user}`.
static COMPLETED: LazyLock<Mutex<Vec<String>>> = LazyLock::new(Mutex::default);

fn completed() -> Vec<String> {
    COMPLETED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

async fn find_user(id: String) -> laravel::Result<Option<User>> {
    let Ok(id) = id.parse::<i64>() else {
        return Ok(None);
    };
    User::for_tenant()?.filter(User::id.eq(id)).first().await
}

async fn arrive(Params(token): Params<String>, request: Request) -> laravel::Result<Redirect> {
    handoff::consume::<User, _, _>(request, &token, find_user).await
}

async fn impersonate(Params(token): Params<String>, request: Request) -> laravel::Result<Redirect> {
    impersonation::consume::<User, _, _>(request, &token, find_user).await
}

async fn me(auth: Auth<User>, session: Session) -> laravel::Result<String> {
    let user = auth.user().await?;
    let who = user.map_or_else(|| "guest".to_owned(), |user| user.email);
    Ok(match impersonation::current(&session) {
        Some(by) => format!("{who} impersonated by {}", by.started_by),
        None => who,
    })
}

fn routes(route: &mut Router) {
    let teams = find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) });
    route
        .middleware(EnsureCentral)
        .middleware(BindSessionToTenant)
        .group(|route| {
            // The function itself refuses a central host, even if routed there.
            route.get("/central/handoff/{token}", arrive);
        });
    route
        .middleware(InitializeTenancy::new(SubdomainResolver::new(), teams))
        .middleware(BindSessionToTenant)
        .middleware(EnsureUserBelongsToTenant::<User>::new())
        .group(|route| {
            route.get("/handoff/{token}", arrive);
            route.get("/impersonate/{token}", impersonate);
            route.get("/me", me);
        });
}

fn central(label: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("handoff_{label}")))
}

fn app(mode: Mode, label: &'static str) -> Application {
    app_on(&url_or_unreachable(), mode, label)
}

fn app_on(url: &str, mode: Mode, label: &'static str) -> Application {
    builder_on(url, mode, label).create()
}

fn builder_on(url: &str, mode: Mode, label: &'static str) -> ApplicationBuilder {
    database_builder_on(
        url,
        &with_database_name(url, &central(label)),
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
        auth.session::<TenantUsers<model::Users<User>>>();
    })
    .with_events(|events, _config| {
        events.listen(async |event: Event<HandoffCompleted>| {
            COMPLETED
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(format!("{}:{}", event.tenant, event.user_id));
        });
    })
    .with_services(|app| {
        app.instance(Tenants::new(find_with(|key: TenantKey| async move {
            Ok(Some(Team(key.into())))
        })));
    })
    .with_routing(|routing, _config| {
        routing.web(routes);
    })
}

fn database_app() -> Application {
    app(Mode::Database, "db")
}

fn single_app() -> Application {
    app(Mode::SingleDatabase, "single")
}

/// The central connection reads from another database, which stands for a replica that lags.
fn replica_app() -> Application {
    let url = url_or_unreachable();
    let replica = Endpoint::new(with_database_name(&url, &central("replica_r")));
    builder_on(&url, Mode::SingleDatabase, "replica")
        .with_config(move |config, _env| {
            let central = config.database.connections.get_mut(CENTRAL).unwrap();
            central.read = Some(replica);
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

async fn handoff_for(team: &Team, user: i64) -> String {
    Handoff::new::<User>(team, user)
        .redirect_to("/me?from=central")
        .unwrap()
        .create()
        .await
        .unwrap()
        .secret()
        .to_owned()
}

async fn impersonation_for(team: &Team, user: i64) -> String {
    Impersonation::new::<User>(team, user)
        .started_by("support:7")
        .redirect_to("/me")
        .unwrap()
        .create()
        .await
        .unwrap()
        .secret()
        .to_owned()
}

async fn get(app: &Application, host: &str, path: &str) -> TestResponse {
    app.get(format!("http://{host}{path}")).await
}

async fn get_with(app: &Application, host: &str, path: &str, from: &TestResponse) -> TestResponse {
    app.get(format!("http://{host}{path}"))
        .with_cookies_from(from)
        .await
}

fn host(team: &Team) -> String {
    format!("{}.saas.test", team.0)
}

fn refused(response: &TestResponse) {
    response.assert_status(403);
}

/// What both modes must do. `a` has user 1 (`a@acme.test`); `b` has user 2 in single-database
/// mode, or its own user 1 in database-per-tenant mode.
async fn handoff_signs_in_once_on_its_own_tenant(app: &Application, a: &Team, b: &Team) {
    // Signed in as themselves, not impersonated, and redirected off the token's URL.
    let token = handoff_for(a, 1).await;
    let signed_in = get(app, &host(a), &format!("/handoff/{token}")).await;
    signed_in.assert_redirect_to("/me?from=central");
    get_with(app, &host(a), "/me", &signed_in)
        .await
        .assert_status(200)
        .assert_see("a@acme.test")
        .assert_dont_see("impersonated");
    assert!(completed().contains(&format!("{}:1", a.0)));
    // Once.
    refused(&get(app, &host(a), &format!("/handoff/{token}")).await);

    // A handoff token is never an impersonation, and an impersonation token never a handoff;
    // neither is used up by being presented at the other's route.
    let token = handoff_for(a, 1).await;
    refused(&get(app, &host(a), &format!("/impersonate/{token}")).await);
    get(app, &host(a), &format!("/handoff/{token}"))
        .await
        .assert_redirect_to("/me?from=central");
    let token = impersonation_for(a, 1).await;
    refused(&get(app, &host(a), &format!("/handoff/{token}")).await);
    get(app, &host(a), &format!("/impersonate/{token}"))
        .await
        .assert_redirect_to("/me");

    // A handoff in a session that was impersonated: signed in as the user, the mark removed.
    let impersonated = get(
        app,
        &host(a),
        &format!("/impersonate/{}", impersonation_for(a, 1).await),
    )
    .await;
    get_with(app, &host(a), "/me", &impersonated)
        .await
        .assert_see("impersonated by support:7");
    let handed_off = get_with(
        app,
        &host(a),
        &format!("/handoff/{}", handoff_for(a, 1).await),
        &impersonated,
    )
    .await;
    handed_off.assert_redirect_to("/me?from=central");
    get_with(app, &host(a), "/me", &handed_off)
        .await
        .assert_see("a@acme.test")
        .assert_dont_see("impersonated");

    // Another tenant's host, a central domain: refused, and the token still works where it
    // belongs.
    let token = handoff_for(a, 1).await;
    refused(&get(app, &host(b), &format!("/handoff/{token}")).await);
    get(app, "saas.test", &format!("/handoff/{token}"))
        .await
        .assert_status(404);
    refused(&get(app, "saas.test", &format!("/central/handoff/{token}")).await);
    get(app, &host(a), &format!("/handoff/{token}"))
        .await
        .assert_redirect_to("/me?from=central");

    // The session stays bound to its tenant.
    get_with(app, &host(b), "/me", &signed_in)
        .await
        .assert_status(403);

    // A user the tenant doesn't have.
    refused(
        &get(
            app,
            &host(a),
            &format!("/handoff/{}", handoff_for(a, 999).await),
        )
        .await,
    );

    // Expired.
    let token = handoff_for(a, 1).await;
    app.travel(61.seconds());
    refused(&get(app, &host(a), &format!("/handoff/{token}")).await);
    app.travel_back();

    // Made inside a tenant scope: refused, as impersonation is.
    let inside = tenancy::run(a, async { Handoff::new::<User>(a, 1).create().await.err() })
        .await
        .unwrap()
        .expect("refused in a tenant scope");
    assert!(
        matches!(
            inside.downcast_ref(),
            Some(TenancyError::ImpersonationInTenantScope { .. })
        ),
        "{inside}"
    );
    // An open redirect.
    assert!(
        Handoff::new::<User>(a, 1)
            .redirect_to("//evil.example")
            .is_err()
    );
}

#[laravel::test(app = database_app)]
async fn handoff_in_database_per_tenant_mode(app: Application) {
    let Some(url) = database_url("handoff_in_database_per_tenant_mode") else {
        return;
    };
    with_database(&url, &central("db"), async {
        app.command("migrate").await.assert_successful();
        support::with_tenants(&url, &["hoa", "hob"], |teams| async move {
            let (a, b) = (teams[0].clone(), teams[1].clone());
            for (team, email) in [(&a, "a@acme.test"), (&b, "b@globex.test")] {
                let key = team.0.clone();
                Box::pin(tenancy::run(team, async move {
                    execute(USERS).await;
                    insert_user(1, &key, email).await;
                }))
                .await
                .unwrap();
            }
            handoff_signs_in_once_on_its_own_tenant(&app, &a, &b).await;
        })
        .await;
    })
    .await;
}

#[laravel::test(app = single_app)]
async fn handoff_in_single_database_mode(app: Application) {
    let Some(url) = database_url("handoff_in_single_database_mode") else {
        return;
    };
    with_database(&url, &central("single"), async {
        app.command("migrate").await.assert_successful();
        execute(USERS).await;
        insert_user(1, "acme", "a@acme.test").await;
        insert_user(2, "globex", "b@globex.test").await;
        let (a, b) = (Team("acme".into()), Team("globex".into()));
        handoff_signs_in_once_on_its_own_tenant(&app, &a, &b).await;

        // A token row written before the `purpose` column existed is an impersonation token.
        Box::pin(tenancy::central(async {
            execute(
                "INSERT INTO tenant_impersonation_tokens (selector, verifier_hash, tenant_key, \
                 user_id, guard, redirect_path, started_by, expires_at, created_at) VALUES \
                 ('oldtoken', 'x', 'acme', '1', 'g', '/', 'support:1', CURRENT_TIMESTAMP, \
                 CURRENT_TIMESTAMP)",
            )
            .await;
            assert_eq!(
                support::scalar(
                    "SELECT purpose FROM tenant_impersonation_tokens WHERE selector = 'oldtoken'"
                )
                .await,
                "impersonation"
            );
        }))
        .await;

        // B's user through a token for A: the loader is scoped, so it finds nobody.
        refused(
            &get(
                &app,
                "acme.saas.test",
                &format!("/handoff/{}", handoff_for(&a, 2).await),
            )
            .await,
        );
    })
    .await;
}

/// R13-3: a handoff is followed at once, so its token may not have reached a read replica yet.
#[laravel::test(app = replica_app)]
async fn a_token_works_before_it_reaches_a_replica(app: Application) {
    let Some(url) = database_url("a_token_works_before_it_reaches_a_replica") else {
        return;
    };
    let (writer, replica) = (central("replica"), central("replica_r"));
    with_database(&url, &writer, async {
        with_database(&url, &replica, async {
            // The replica has the user, and not the token.
            for name in [&writer, &replica] {
                let database = support::direct_connection(&url, name);
                for sql in [
                    USERS,
                    "INSERT INTO users (id, tenant_id, email, password) \
                     VALUES (1, 'acme', 'a@acme.test', 'not a hash')",
                    "CREATE TABLE tenant_impersonation_tokens (id BIGSERIAL PRIMARY KEY, \
                     selector TEXT NOT NULL, verifier_hash TEXT NOT NULL, \
                     tenant_key TEXT NOT NULL, tenant_identity TEXT NULL, user_id TEXT NOT NULL, \
                     guard TEXT NOT NULL, redirect_path TEXT NOT NULL, started_by TEXT NOT NULL, \
                     expires_at TIMESTAMP NULL, consumed_at TIMESTAMP NULL, \
                     created_at TIMESTAMP NULL, purpose TEXT NOT NULL)",
                ] {
                    database.query(support::q(sql)).statement().await.unwrap();
                }
                database.close().await;
            }
            let token = handoff_for(&Team("acme".into()), 1).await;
            get(&app, "acme.saas.test", &format!("/handoff/{token}"))
                .await
                .assert_redirect_to("/me?from=central");
        })
        .await;
    })
    .await;
}

/// Using a token up is a write the framework may send twice when its reply is lost, and the
/// second finds the token used. That request is refused and the token is gone: never a second
/// sign-in, at the price of asking for a new link.
#[tokio::test]
async fn a_token_whose_use_lost_its_reply_is_refused_for_good() {
    let Some(url) = database_url("a_token_whose_use_lost_its_reply_is_refused_for_good") else {
        return;
    };
    let proxy = LossyProxy::start(&url);
    let app = app_on(&proxy.url(&url), Mode::SingleDatabase, "lost");
    let running = app.clone();
    app.scope(async move || {
        with_database(&url, &central("lost"), async {
            running.command("migrate").await.assert_successful();
            execute(USERS).await;
            insert_user(1, "acme", "a@acme.test").await;
            let acme = Team("acme".into());
            for n in 0..2 {
                let token = if n == 0 {
                    handoff_for(&acme, 1).await
                } else {
                    impersonation_for(&acme, 1).await
                };
                let path = format!("/{}/{token}", ["handoff", "impersonate"][n]);
                proxy.lose(Lose::Reply, "update tenant_impersonation_tokens");
                let first = get(&running, &host(&acme), &path).await;
                proxy.assert_lost(n + 1);
                if support::driver() == TestDriver::Sqlite {
                    first.assert_redirect();
                } else {
                    refused(&first);
                    // And it signed nobody in.
                    get_with(&running, &host(&acme), "/me", &first)
                        .await
                        .assert_dont_see("a@acme.test");
                }
                refused(&get(&running, &host(&acme), &path).await);
            }
        })
        .await;
    })
    .await;
}
