//! Impersonation (0.1.0-beta.4): one-time tokens made centrally and consumed on the tenant's own
//! host, with Laravel's real session guard. On the driver `TENANCY_TEST_DRIVER` selects, in both
//! modes.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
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
use laravel::auth::{Auth, Authenticatable, RememberToken};
use laravel::config::Env;
use laravel::event::Event;
use laravel::hash::PasswordHash;
use laravel::http::{Redirect, Request};
use laravel::model::{self, model};
use laravel::routing::{Params, Router};
use laravel::session::Session;
use laravel::testing::{MakesConsoleRequests as _, MakesHttpRequests as _, TestResponse};
use laravel::time::ToSpan as _;
use laravel_rust_tenancy::auth::{EnsureUserBelongsToTenant, TenantUser, TenantUsers};
use laravel_rust_tenancy::impersonation::{
    self, Impersonation, ImpersonationEnded, ImpersonationStarted,
};
use laravel_rust_tenancy::middleware::{BindSessionToTenant, EnsureCentral, InitializeTenancy};
use laravel_rust_tenancy::models::TenantModel as _;
use laravel_rust_tenancy::resolvers::{SubdomainResolver, find_with};
use laravel_rust_tenancy::signed::{self, ValidateTenantSignature};
use laravel_rust_tenancy::{Mode, TenancyError, TenantKey, Tenants, belongs_to_tenant, tenancy};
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

/// Another user type, for a token made for another guard.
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

/// Events the listeners saw: `started:<user>` and `ended:<user>`.
static EVENTS: LazyLock<Mutex<Vec<String>>> = LazyLock::new(Mutex::default);

fn events() -> Vec<String> {
    EVENTS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

async fn find_user(id: String) -> laravel::Result<Option<User>> {
    let Ok(id) = id.parse::<i64>() else {
        return Ok(None);
    };
    // Only the current tenant's users: in single-database mode the table is shared.
    User::for_tenant()?.filter(User::id.eq(id)).first().await
}

/// The consume handler, as an application writes it.
async fn consume(Params(token): Params<String>, request: Request) -> laravel::Result<Redirect> {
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

async fn end(session: Session) -> laravel::Result<String> {
    let ended = impersonation::end(&session).await?;
    Ok(format!("ended: {}", ended.is_some()))
}

async fn sign(Params(token): Params<String>) -> laravel::Result<String> {
    let url = signed::signed_route(consume_signed, [("token", token.as_str())])?;
    Ok(url)
}

async fn consume_signed(
    Params(token): Params<String>,
    request: Request,
) -> laravel::Result<Redirect> {
    consume(Params(token), request).await
}

fn routes(route: &mut Router) {
    let teams = find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) });
    route
        .middleware(EnsureCentral)
        .middleware(BindSessionToTenant)
        .group(|route| {
            // The function itself refuses a central host, even if routed there.
            route.get("/central/impersonate/{token}", consume);
        });
    route
        .middleware(InitializeTenancy::new(SubdomainResolver::new(), teams))
        .middleware(BindSessionToTenant)
        .middleware(EnsureUserBelongsToTenant::<User>::new())
        .group(|route| {
            route.get("/impersonate/{token}", consume);
            route.get("/me", me);
            route.get("/end", end);
            route.get("/sign/{token}", sign);
            route.middleware(ValidateTenantSignature).group(|route| {
                route.get("/signed/impersonate/{token}", consume_signed);
            });
        });
}

fn central(label: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("imp_{label}")))
}

fn app(mode: Mode, label: &'static str) -> Application {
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
        auth.session::<TenantUsers<model::Users<User>>>();
    })
    .with_events(|events, _config| {
        events.listen(async |event: Event<ImpersonationStarted>| {
            EVENTS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(format!("started:{}", event.impersonation.user_id));
        });
        events.listen(async |event: Event<ImpersonationEnded>| {
            EVENTS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(format!("ended:{}", event.impersonation.user_id));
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
    .create()
}

fn database_app() -> Application {
    app(Mode::Database, "db")
}

fn single_app() -> Application {
    app(Mode::SingleDatabase, "single")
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

async fn token_for(team: &Team, user: i64) -> String {
    Impersonation::new::<User>(team, user)
        .started_by("support:7")
        .redirect_to("/me?tab=1")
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

fn host(team: &Team) -> String {
    format!("{}.saas.test", team.0)
}

fn refused(response: &TestResponse) {
    response.assert_status(403);
}

/// Database per tenant: two tenants, each with user 1 in its own database.
#[laravel::test(app = database_app)]
async fn impersonation_in_database_per_tenant_mode(app: Application) {
    let Some(url) = database_url("impersonation_in_database_per_tenant_mode") else {
        return;
    };
    with_database(&url, &central("db"), async {
        app.command("migrate").await.assert_successful();
        support::with_tenants(&url, &["impa", "impb"], |teams| async move {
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

            // The happy path: signed in, marked, redirected off the token's URL.
            let token = token_for(&a, 1).await;
            let signed_in = get(&app, &host(&a), &format!("/impersonate/{token}")).await;
            signed_in.assert_redirect_to("/me?tab=1");
            get_with(&app, &host(&a), "/me", &signed_in)
                .await
                .assert_status(200)
                .assert_see("a@acme.test impersonated by support:7");
            assert!(events().contains(&"started:1".to_owned()));

            // Reuse.
            refused(&get(&app, &host(&a), &format!("/impersonate/{token}")).await);

            // The session stays bound to its tenant: on B it's refused, unchanged.
            get_with(&app, &host(&b), "/me", &signed_in)
                .await
                .assert_status(403);

            // Ending it signs the user out and dispatches the event.
            let ended = get_with(&app, &host(&a), "/end", &signed_in).await;
            ended.assert_status(200).assert_see("ended: true");
            get_with(&app, &host(&a), "/me", &ended)
                .await
                .assert_see("guest");
            assert!(events().contains(&"ended:1".to_owned()));

            // Wrong tenant and wrong host: refused, and the token still works where it belongs.
            let token = token_for(&a, 1).await;
            refused(&get(&app, &host(&b), &format!("/impersonate/{token}")).await);
            // A central domain: the tenant routes don't resolve there, and the function refuses
            // it even when routed there.
            get(&app, "saas.test", &format!("/impersonate/{token}"))
                .await
                .assert_status(404);
            refused(&get(&app, "saas.test", &format!("/central/impersonate/{token}")).await);
            get(&app, &host(&a), &format!("/impersonate/{token}"))
                .await
                .assert_redirect_to("/me?tab=1");

            // Tampered: either half, or the shape.
            let token = token_for(&a, 1).await;
            let (selector, verifier) = token.split_once('.').unwrap();
            let flip = |text: &str| {
                let mut chars: Vec<char> = text.chars().collect();
                let last = chars.last_mut().unwrap();
                *last = if *last == 'a' { 'b' } else { 'a' };
                chars.into_iter().collect::<String>()
            };
            for tampered in [
                format!("{selector}.{}", flip(verifier)),
                format!("{}.{verifier}", flip(selector)),
                format!("{selector}{verifier}"),
                format!("{selector}.{verifier}x"),
                // The same selector in another case: MySQL's default collation would match it.
                format!(
                    "{}.{verifier}",
                    selector
                        .chars()
                        .map(|c| if c.is_ascii_lowercase() {
                            c.to_ascii_uppercase()
                        } else {
                            c.to_ascii_lowercase()
                        })
                        .collect::<String>()
                ),
            ] {
                refused(&get(&app, &host(&a), &format!("/impersonate/{tampered}")).await);
            }
            // Tampering didn't burn it.
            get(&app, &host(&a), &format!("/impersonate/{token}"))
                .await
                .assert_redirect_to("/me?tab=1");

            // Another guard (user type).
            let operator = Impersonation::new::<Operator>(&a, 1)
                .started_by("support:7")
                .create()
                .await
                .unwrap();
            refused(
                &get(
                    &app,
                    &host(&a),
                    &format!("/impersonate/{}", operator.secret()),
                )
                .await,
            );

            // A user that isn't in this tenant's database.
            refused(
                &get(
                    &app,
                    &host(&a),
                    &format!("/impersonate/{}", token_for(&a, 999).await),
                )
                .await,
            );

            // Expiry: past 60 seconds.
            let token = token_for(&a, 1).await;
            app.travel(61.seconds());
            refused(&get(&app, &host(&a), &format!("/impersonate/{token}")).await);
            app.travel_back();

            // An open redirect: refused when made, and refused when the stored path was altered.
            for path in [
                "//evil.example",
                "https://evil.example",
                "/\\evil.example",
                "evil",
            ] {
                let error = Impersonation::new::<User>(&a, 1)
                    .redirect_to(path)
                    .unwrap_err();
                assert!(matches!(
                    error.downcast_ref(),
                    Some(TenancyError::InvalidRedirectPath { .. })
                ));
            }
            let token = token_for(&a, 1).await;
            let selector = token.split_once('.').unwrap().0.to_owned();
            Box::pin(tenancy::central(async {
                support::query(
                    "UPDATE tenant_impersonation_tokens SET redirect_path = $1 WHERE selector = $2",
                )
                .bind("//evil.example/")
                .bind(selector)
                .statement()
                .await
                .unwrap();
            }))
            .await;
            refused(&get(&app, &host(&a), &format!("/impersonate/{token}")).await);

            // Two consumptions racing: exactly one signs in.
            for _ in 0..5 {
                let token = token_for(&a, 1).await;
                let path = format!("/impersonate/{token}");
                let (one, two) = {
                    let a_host = host(&a);
                    futures_util::join!(get(&app, &a_host, &path), get(&app, &a_host, &path))
                };
                let mut statuses = [one.status().as_u16(), two.status().as_u16()];
                statuses.sort_unstable();
                assert_eq!(statuses, [302, 403], "one redirect, one refusal");
            }

            // Behind a tenant-signed URL, unchanged: the signed link works once; a tampered
            // signature is refused without spending the token.
            let token = token_for(&a, 1).await;
            let url = get(&app, &host(&a), &format!("/sign/{token}")).await.text();
            let path = &url[url.find("/signed/").unwrap()..];
            let tampered = path.replace("signature=", "signature=0");
            get(&app, &host(&a), &tampered).await.assert_status(403);
            get(&app, &host(&a), path)
                .await
                .assert_redirect_to("/me?tab=1");

            // After the tenant is deprovisioned: refused before any tenant code runs.
            let token = token_for(&a, 1).await;
            laravel::resolve::<Tenants>()
                .await
                .unwrap()
                .deprovision(&a)
                .await
                .unwrap();
            get(&app, &host(&a), &format!("/impersonate/{token}"))
                .await
                .assert_status(503);
        })
        .await;
    })
    .await;
}

/// Single database: one users table. A token for tenant A naming tenant B's user is refused.
#[laravel::test(app = single_app)]
async fn impersonation_in_single_database_mode(app: Application) {
    let Some(url) = database_url("impersonation_in_single_database_mode") else {
        return;
    };
    with_database(&url, &central("single"), async {
        app.command("migrate").await.assert_successful();
        execute(USERS).await;
        insert_user(1, "acme", "a@acme.test").await;
        insert_user(2, "globex", "b@globex.test").await;
        let (a, b) = (Team("acme".into()), Team("globex".into()));

        let token = token_for(&a, 1).await;
        let signed_in = get(&app, "acme.saas.test", &format!("/impersonate/{token}")).await;
        signed_in.assert_redirect_to("/me?tab=1");
        get_with(&app, "acme.saas.test", "/me", &signed_in)
            .await
            .assert_see("a@acme.test impersonated by support:7");
        // EnsureUserBelongsToTenant and BindSessionToTenant, unchanged.
        get_with(&app, "globex.saas.test", "/me", &signed_in)
            .await
            .assert_status(403);

        // B's user, through a token for A: the loader is scoped, so it finds nobody.
        refused(
            &get(
                &app,
                "acme.saas.test",
                &format!("/impersonate/{}", token_for(&a, 2).await),
            )
            .await,
        );
        // And a token for B on A's host.
        refused(
            &get(
                &app,
                "acme.saas.test",
                &format!("/impersonate/{}", token_for(&b, 2).await),
            )
            .await,
        );
    })
    .await;
}

async fn get_with(app: &Application, host: &str, path: &str, from: &TestResponse) -> TestResponse {
    app.get(format!("http://{host}{path}"))
        .with_cookies_from(from)
        .await
}
