//! Laravel Rust 0.4's short-lived database passwords (`ConnectionConfig::password_provider`, for
//! Amazon RDS IAM tokens or rotated secrets) on tenant connections.
//!
//! Database per tenant: a tenant connection is the template's configuration pointed at the
//! tenant's database, so it keeps the template's provider and asks it for the template user's
//! password. (With per-tenant MySQL users or PostgreSQL roles, the tenant's own user logs in with
//! its stored password and the provider is dropped: unit tests in `src/connections.rs`.)
//!
//! Single database: tenants use the central connection, provider and all.
//!
//! SQLite has no passwords and the framework refuses a provider on it, so these skip there.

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
use laravel::config::database::{PasswordProvider, PasswordRequest};
use laravel_rust_tenancy::{Mode, tenancy};
use support::{
    CENTRAL, PREFIX, Team, TestDriver, database_builder_on, database_url, driver, process_key,
    url_or_unreachable, with_database, with_database_name, with_keys,
};

/// Every request a provider was asked, by connection: `(connection, username)`.
static ASKED: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

/// A provider for `connection` that records each request and returns `password`, the test
/// URL's (empty on a local server whose test user has none; CI's users have one).
fn provider(connection: String, password: String) -> PasswordProvider {
    PasswordProvider::new(move |request: PasswordRequest| {
        ASKED
            .lock()
            .unwrap()
            .push((connection.clone(), request.username));
        let password = password.clone();
        async move { Ok(password) }
    })
}

fn asked(connection: &str) -> Vec<String> {
    ASKED
        .lock()
        .unwrap()
        .iter()
        .filter(|(asked, _)| asked == connection)
        .map(|(_, username)| username.clone())
        .collect()
}

fn central(test: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("pwp_{test}")))
}

/// `mode`, with a recording provider on the template connection and the central connection,
/// recorded as `{test}:template` and `{test}:central`.
fn app(test: &'static str, mode: Mode) -> Application {
    let url = url_or_unreachable();
    database_builder_on(
        &url,
        &with_database_name(&url, &central(test)),
        move |config| {
            config.mode = mode;
        },
    )
    .with_config(move |config, _env| {
        let password = url_password(&url_or_unreachable());
        for (name, label) in [("tenant_template", "template"), (CENTRAL, "central")] {
            if let Some(connection) = config.database.connections.get_mut(name) {
                connection.password_provider =
                    Some(provider(format!("{test}:{label}"), password.clone()));
            }
        }
    })
    .create()
}

/// The password in the test URL, percent-decoded.
fn url_password(url: &str) -> String {
    let encoded = url::Url::parse(url)
        .ok()
        .and_then(|url| url.password().map(str::to_owned))
        .unwrap_or_default();
    let bytes = encoded.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let hex = (bytes[at] == b'%')
            .then(|| bytes.get(at + 1..at + 3))
            .flatten()
            .and_then(|hex| u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok());
        if let Some(byte) = hex {
            decoded.push(byte);
            at += 3;
        } else {
            decoded.push(bytes[at]);
            at += 1;
        }
    }
    String::from_utf8(decoded).expect("a UTF-8 password")
}

/// The user the test URL logs in as.
fn url_user(url: &str) -> String {
    url::Url::parse(url).unwrap().username().to_owned()
}

fn per_tenant_app() -> Application {
    app("db", Mode::Database)
}

#[laravel::test(app = per_tenant_app)]
async fn a_tenant_connection_asks_the_templates_password_provider(_app: Application) {
    if driver() == TestDriver::Sqlite {
        return;
    }
    let Some(url) = database_url("a_tenant_connection_asks_the_templates_password_provider") else {
        return;
    };
    let key = process_key("pwp_db_tenant");
    let user = url_user(&url);
    with_database(&url, &central("db"), async {
        with_keys(&url, vec![key.clone()], |teams| async move {
            let before = asked("db:template").len();
            let database = tenancy::run(&teams[0], async { support::current_database().await })
                .await
                .unwrap();
            assert!(database.ends_with(&key), "{database}");
            let asked = asked("db:template");
            assert!(
                asked.len() > before,
                "the tenant connection didn't ask the template's provider"
            );
            assert!(asked[before..].iter().all(|asked| *asked == user));
        })
        .await;
    })
    .await;
}

fn single_app() -> Application {
    app("single", Mode::SingleDatabase)
}

#[laravel::test(app = single_app)]
async fn a_tenant_scope_in_single_database_mode_uses_the_central_password_provider(
    _app: Application,
) {
    if driver() == TestDriver::Sqlite {
        return;
    }
    let Some(url) =
        database_url("a_tenant_scope_in_single_database_mode_uses_the_central_password_provider")
    else {
        return;
    };
    with_database(&url, &central("single"), async {
        tenancy::run(&Team(process_key("pwp_single")), async {
            support::scalar("SELECT 1").await
        })
        .await
        .unwrap();
        let central = asked("single:central");
        assert!(
            !central.is_empty(),
            "the central connection didn't ask its provider"
        );
        assert!(central.iter().all(|user| *user == url_user(&url)));
        assert!(
            asked("single:template").is_empty(),
            "single-database mode has no tenant connections"
        );
    })
    .await;
}
