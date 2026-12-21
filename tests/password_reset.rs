//! Password resets through `TenantUsers`: the framework's `Passwords` broker finds the user with
//! `UserProvider::find_by_email`, new in Laravel Rust 0.4.
//!
//! Single database: one `members` table with a `tenant_id` column, and members who log in by
//! username. The framework's default `find_by_email` fails for them, and an unscoped lookup could
//! find another tenant's member with the same address first.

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
use laravel_rust_tenancy::{Mode, TenantKey, belongs_to_tenant};
use support::{
    PREFIX, Team, database_builder_on, database_url, execute, process_key, url_or_unreachable,
    with_database, with_database_name,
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

const A: &str = "reset_acme";
const B: &str = "reset_globex";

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

fn app(test: &str) -> Application {
    let url = url_or_unreachable();
    database_builder_on(&url, &with_database_name(&url, &central(test)), |config| {
        config.mode = Mode::SingleDatabase;
    })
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

async fn seed() {
    execute(
        "CREATE TABLE members (id BIGSERIAL PRIMARY KEY, tenant_id TEXT NOT NULL, \
         username TEXT NOT NULL, email TEXT NOT NULL, password TEXT NOT NULL, remember_token TEXT)",
    )
    .await;
    for (id, tenant, username) in [(1_i64, A, "ada"), (2, B, "grace")] {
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

fn reset_app() -> Application {
    app("same")
}

#[laravel::test(app = reset_app)]
async fn a_reset_finds_the_member_of_the_current_tenant_by_email_when_members_log_in_by_username(
    app: Application,
) {
    let Some(url) = database_url("password_reset_same") else {
        return;
    };
    with_database(&url, &central("same"), async {
        seed().await;

        // Both tenants have a member with this address: each tenant finds its own.
        app.get("/forgot/same@example.test")
            .header("x-tenant", A)
            .await
            .assert_status(200)
            .assert_see(&format!("ada of {A}"));
        app.get("/forgot/same@example.test")
            .header("x-tenant", B)
            .await
            .assert_status(200)
            .assert_see(&format!("grace of {B}"));

        // By email only, never by the login column.
        app.get("/forgot/ada")
            .header("x-tenant", A)
            .await
            .assert_status(200)
            .assert_see("none");

        // Outside a tenant scope, no one.
        app.get("/central/forgot/same@example.test")
            .await
            .assert_status(200)
            .assert_see("none");
    })
    .await;
}
