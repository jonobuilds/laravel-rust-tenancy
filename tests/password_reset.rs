//! Password resets through `TenantUsers`: the framework's `Passwords` broker finds the user with
//! `UserProvider::find_by_email`, new in Laravel Rust 0.4.
//!
//! Members log in by username, so the framework's default `find_by_email` fails for them. In
//! single-database mode, one `members` table holds every tenant's members, and an unscoped lookup
//! could find another tenant's member with the same address first; in database-per-tenant mode,
//! each tenant's database has its own `members` table.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::large_futures,
    missing_docs
)]

mod support;

use std::sync::{Arc, Mutex};

use laravel::Application;
use laravel::auth::{Authenticatable, Passwords, RememberToken};
use laravel::config::Env;
use laravel::hash::PasswordHash;
use laravel::model::{self, model};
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

#[model(hooks)]
#[derive(Authenticatable)]
pub struct Member {
    pub id: i64,
    pub tenant_id: String,
    #[auth(username)]
    pub username: String,
    pub email: String,
    #[serde(skip)]
    pub password: PasswordHash,
    #[serde(skip)]
    pub remember_token: Option<RememberToken>,
}

belongs_to_tenant!(Member, tenant_id);

impl TenantUser for Member {
    const LOGIN_COLUMN: &'static str = "username";

    fn user_tenant_key(&self) -> Option<&str> {
        Some(&self.tenant_id)
    }
}

/// The two tenants' keys: database-per-tenant keys name databases, so they're this process's.
fn tenants(test: &str) -> [String; 2] {
    [
        process_key(&format!("reset_{test}_a")),
        process_key(&format!("reset_{test}_b")),
    ]
}

/// Asks for a reset link for `email`, and answers with the member the broker found, or `none`.
async fn forgot(
    passwords: Passwords<Member>,
    Params(email): Params<String>,
) -> laravel::Result<String> {
    let found = Arc::new(Mutex::new(None));
    let slot = Arc::clone(&found);
    passwords
        .send_reset_link_with(&email, move |member: Member, _token: String| {
            *slot.lock().unwrap() = Some(format!("{} of {}", member.username, member.tenant_id));
            std::future::ready(Ok(()))
        })
        .await?;
    let found = found.lock().unwrap().take();
    Ok(found.unwrap_or_else(|| "none".to_owned()))
}

fn routes(route: &mut Router) {
    route.get("/central/forgot/{email}", forgot);
    let teams = find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) });
    route
        .middleware(InitializeTenancy::new(HeaderResolver::new(), teams))
        .group(|route| {
            route.get("/forgot/{email}", forgot);
        });
}

fn central(test: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("reset_{test}")))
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
        auth.session::<TenantUsers<model::Users<Member>>>();
    })
    .with_routing(|routing, _config| {
        routing.web(routes);
    })
    .create()
}

async fn create_members() {
    execute(
        "CREATE TABLE members (id BIGINT PRIMARY KEY, tenant_id TEXT NOT NULL, \
         username TEXT NOT NULL, email TEXT NOT NULL, password TEXT NOT NULL, remember_token TEXT)",
    )
    .await;
}

/// Inserts members on the default connection: each `(id, tenant, username)`, all with the same
/// address.
async fn insert_members(members: &[(i64, &str, &str)]) {
    for &(id, tenant, username) in members {
        laravel::db::default_connection()
            .unwrap()
            .query(support::q(
                "INSERT INTO members (id, tenant_id, username, email, password) \
                 VALUES ($1, $2, $3, $4, $5)",
            ))
            .bind(id)
            .bind(tenant)
            .bind(username)
            .bind("same@example.test")
            .bind("not-a-hash")
            .statement()
            .await
            .unwrap();
    }
}

/// Both tenants have a member with the same address: each tenant finds its own, by email only,
/// and central code finds no one.
async fn each_tenant_finds_its_own_member(app: &Application, [a, b]: &[String; 2]) {
    app.get("/forgot/same@example.test")
        .header("x-tenant", a)
        .await
        .assert_status(200)
        .assert_see(&format!("ada of {a}"));
    app.get("/forgot/same@example.test")
        .header("x-tenant", b)
        .await
        .assert_status(200)
        .assert_see(&format!("grace of {b}"));

    // By email only, never by the login column.
    app.get("/forgot/ada")
        .header("x-tenant", a)
        .await
        .assert_status(200)
        .assert_see("none");

    // Outside a tenant scope, no one.
    app.get("/central/forgot/same@example.test")
        .await
        .assert_status(200)
        .assert_see("none");
}

fn single_app() -> Application {
    app("same", Mode::SingleDatabase)
}

#[laravel::test(app = single_app)]
async fn a_reset_finds_the_member_of_the_current_tenant_by_email_when_members_log_in_by_username(
    app: Application,
) {
    let Some(url) = database_url("password_reset_same") else {
        return;
    };
    with_database(&url, &central("same"), async {
        let [a, b] = tenants("same");
        create_members().await;
        insert_members(&[(1, &a, "ada"), (2, &b, "grace")]).await;
        each_tenant_finds_its_own_member(&app, &[a, b]).await;
    })
    .await;
}

fn per_tenant_app() -> Application {
    app("db", Mode::Database)
}

#[laravel::test(app = per_tenant_app)]
async fn a_reset_finds_the_member_in_the_current_tenants_database_per_tenant_database(
    app: Application,
) {
    let Some(url) = database_url("password_reset_db") else {
        return;
    };
    with_database(&url, &central("db"), async {
        let keys = tenants("db");
        with_keys(&url, keys.to_vec(), |teams| async move {
            // The same member ID in each tenant's database.
            for (team, username) in teams.iter().zip(["ada", "grace"]) {
                tenancy::run(team, async {
                    create_members().await;
                    insert_members(&[(1, &team.0, username)]).await;
                })
                .await
                .unwrap();
            }
            each_tenant_finds_its_own_member(&app, &keys).await;
        })
        .await;
    })
    .await;
}
