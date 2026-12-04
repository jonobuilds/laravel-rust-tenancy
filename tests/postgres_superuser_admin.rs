//! PostgreSQL with `tenant_database_users` on: the template connection's role is the admin
//! account, which owns what tenant migrations create. The boot check, and `tenants:doctor`, warn
//! when it's a superuser, and only then: an admin with `CREATEDB` and `CREATEROLE` alone, as
//! per-tenant roles need, isn't warned about.
//!
//! The superuser is `TENANCY_TEST_POSTGRES_SUPERUSER_URL` (the server's bootstrap superuser);
//! the ordinary admin is `TENANCY_TEST_ROLES_URL`. Skipped without them, or off PostgreSQL. One
//! boot test in this binary: it installs a global `tracing` subscriber.

#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use std::io::Write as _;

use laravel::Application;
use laravel::testing::MakesConsoleRequests as _;
use laravel_rust_tenancy::resolvers::find_with;
use laravel_rust_tenancy::{TenancyConfig, TenantKey, Tenants};
use support::{
    PREFIX, Team, TestDriver, database_builder_on, driver, process_key, with_database_name,
};

const SUPERUSER_VAR: &str = "TENANCY_TEST_POSTGRES_SUPERUSER_URL";
const ROLES_VAR: &str = "TENANCY_TEST_ROLES_URL";
const WARNING: &str = "is a superuser. With `tenant_database_users` on it is the admin account";

/// Warnings logged while [`Warnings`] is the global subscriber.
static WARNED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// A `tracing` subscriber that keeps the message of every warning.
struct Warnings;

struct Message<'a>(&'a mut String);

impl tracing::field::Visit for Message<'_> {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            *self.0 = format!("{value:?}");
        }
    }
}

impl tracing::Subscriber for Warnings {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() <= tracing::Level::WARN
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        if *event.metadata().level() == tracing::Level::WARN {
            let mut message = String::new();
            event.record(&mut Message(&mut message));
            WARNED
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(message);
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// `name`'s URL on PostgreSQL, or `None` (and a note) without it.
fn var(name: &str, test: &str) -> Option<String> {
    if driver() != TestDriver::Postgres {
        return None;
    }
    match std::env::var(name) {
        Ok(url) if !url.is_empty() => Some(url),
        _ => {
            assert!(
                std::env::var("CI").as_deref() != Ok("true"),
                "{name} must be set when CI=true; `{test}` needs it"
            );
            let _ = writeln!(std::io::stderr(), "SKIPPED {test}: set {name}");
            None
        }
    }
}

fn central(label: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("su_{label}")))
}

/// An application with per-tenant roles on, its template logging in at `var`'s URL.
fn app_as(var_name: &'static str, label: &str) -> Application {
    let url = std::env::var(var_name)
        .ok()
        .filter(|url| !url.is_empty() && driver() == TestDriver::Postgres);
    let on = url.is_some();
    let url = url.unwrap_or_else(support::unreachable_url);
    let central = central(label);
    database_builder_on(
        &url,
        &with_database_name(&url, &central),
        move |config: &mut TenancyConfig| {
            config.tenant_database_users = on;
            config.mysql_tenant_user_prefix = "tenancy_test_u".into();
        },
    )
    .replace_env(laravel::config::Env::from_iter([
        ("APP_ENV", "testing"),
        (
            "APP_KEY",
            "base64:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=",
        ),
    ]))
    .with_migrations(laravel_rust_tenancy::mysql_users::migrations())
    .with_services(|app| {
        app.instance(Tenants::new(find_with(|key: TenantKey| async move {
            Ok(Some(Team(key.into())))
        })));
    })
    .create()
}

fn superuser_app() -> Application {
    // Global, before the application boots: the check runs in a task on any worker thread.
    let _ = tracing::dispatcher::set_global_default(tracing::Dispatch::new(Warnings));
    app_as(SUPERUSER_VAR, "boot")
}

fn ordinary_app() -> Application {
    app_as(ROLES_VAR, "ordinary")
}

/// `tenants:doctor`'s output, in a central database made for it on `url`'s server.
async fn doctor(app: &Application, url: &str, label: &str) -> String {
    let mut out = String::new();
    support::with_database(url, &central(label), async {
        app.command("migrate").await.assert_successful();
        let ran = app.command("tenants:doctor").await;
        out = format!("{}{}", ran.output(), ran.error_output());
    })
    .await;
    out
}

#[laravel::test(app = superuser_app)]
async fn a_superuser_admin_account_is_warned_about_at_boot_and_by_doctor(app: Application) {
    let test = "a_superuser_admin_account_is_warned_about_at_boot_and_by_doctor";
    let Some(url) = var(SUPERUSER_VAR, test) else {
        return;
    };
    // The check runs in the background after boot; give it a moment.
    let mut warned = false;
    for _ in 0..50 {
        warned = WARNED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|message| message.contains(WARNING));
        if warned {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(
        warned,
        "no boot warning: {:?}",
        WARNED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    );
    let out = doctor(&app, &url, "boot").await;
    assert!(out.contains(WARNING), "{out}");
}

#[laravel::test(app = ordinary_app)]
async fn an_admin_account_with_createdb_and_createrole_is_not_warned_about(app: Application) {
    let test = "an_admin_account_with_createdb_and_createrole_is_not_warned_about";
    let Some(url) = var(ROLES_VAR, test) else {
        return;
    };
    let out = doctor(&app, &url, "ordinary").await;
    assert!(!out.contains(WARNING), "{out}");
    assert!(
        !out.contains("tenant connections on PostgreSQL log in as role"),
        "{out}"
    );
}
