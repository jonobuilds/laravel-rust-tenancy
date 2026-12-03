//! PostgreSQL: at boot, the package warns when the role tenant connections log in as can manage
//! the server (a superuser, `CREATEDB`, `CREATEROLE`, or the central database's owner). The test
//! role has `CREATEDB`, as the suite needs, so the warning is expected. One test in this binary:
//! it installs a global `tracing` subscriber.

#![allow(clippy::unused_async, missing_docs)]

mod support;

use laravel::Application;
use laravel_rust_tenancy::resolvers::find_with;
use laravel_rust_tenancy::{TenantKey, Tenants};
use support::{
    PREFIX, Team, TestDriver, database_builder_on, database_url, driver, process_key,
    url_or_unreachable, with_database_name,
};

/// Warnings logged while [`Warnings`] is the global subscriber.
static WARNED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// A `tracing` subscriber that keeps the message of every warning: enough to see the boot check
/// without a logging dependency.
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

fn boot_app() -> Application {
    // Global, before the application boots: the check runs in a task on any worker thread. This
    // binary holds one test, so no other application's warning can be counted.
    let _ = tracing::dispatcher::set_global_default(tracing::Dispatch::new(Warnings));
    let url = url_or_unreachable();
    let central = format!("{PREFIX}{}", process_key("pgs_boot"));
    database_builder_on(&url, &with_database_name(&url, &central), |_| {})
        .with_services(|app| {
            app.instance(Tenants::new(find_with(|key: TenantKey| async move {
                Ok(Some(Team(key.into())))
            })));
        })
        .create()
}

#[laravel::test(app = boot_app)]
async fn boot_warns_when_the_tenant_role_can_manage_the_server(app: Application) {
    if driver() != TestDriver::Postgres {
        return;
    }
    if database_url("boot_warns_when_the_tenant_role_can_manage_the_server").is_none() {
        return;
    }
    let _ = &app;
    // The check runs in the background after boot; give it a moment.
    let found = async {
        for _ in 0..50 {
            let warned = WARNED
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .any(|message| message.contains("tenant connections on PostgreSQL log in as role"));
            if warned {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        false
    };
    assert!(
        found.await,
        "no boot warning: {:?}",
        WARNED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    );
}
