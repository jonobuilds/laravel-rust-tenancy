//! The default-cache boot check, in both modes: an application whose default cache store isn't a
//! `TenantStore` refuses to boot, because every tenant would share login throttling (a successful
//! login on one tenant resets another's count), isolated commands' locks, password-reset entries
//! and rate limits. `allow_shared_default_cache` opts out, with a warning at boot.

#![allow(missing_docs)]

mod support;

use std::sync::{Arc, Mutex, PoisonError};

use laravel::Application;
use laravel_rust_tenancy::{Mode, TenancyError};
use support::{database_builder, unreachable_url};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};

/// An app in `mode` whose default store is `default`: `tenant` (the support's `tenancy-memory`
/// store) or Laravel's plain `memory` store.
fn app(mode: Mode, default: &'static str, opt_out: bool) -> Application {
    database_builder(&unreachable_url(), move |config| {
        config.mode = mode;
        config.allow_shared_default_cache = opt_out;
    })
    .with_config(move |config, _env| config.cache.default = default.into())
    .create()
}

/// Records the package's warning messages.
#[derive(Default)]
struct Warnings(Mutex<Vec<String>>);

struct Message(Option<String>);

impl Visit for Message {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = Some(format!("{value:?}"));
        }
    }
}

impl Subscriber for Warnings {
    fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _attributes: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }

    fn record(&self, _span: &Id, _values: &Record<'_>) {}

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let metadata = event.metadata();
        if metadata.target() == "laravel_rust_tenancy" && *metadata.level() == tracing::Level::WARN
        {
            let mut message = Message(None);
            event.record(&mut message);
            if let Some(message) = message.0 {
                self.0
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(message);
            }
        }
    }

    fn enter(&self, _span: &Id) {}

    fn exit(&self, _span: &Id) {}
}

/// Boots `app` and returns its result with the package's warnings.
async fn boot(app: Application) -> (laravel::Result<()>, Vec<String>) {
    let warnings = Arc::new(Warnings::default());
    let _default = tracing::subscriber::set_default(Arc::clone(&warnings));
    let booted = app.boot().await;
    let seen = warnings
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    (booted, seen)
}

fn shared_store_warnings(warnings: &[String]) -> usize {
    warnings
        .iter()
        .filter(|warning| warning.contains("is shared by every tenant"))
        .count()
}

#[laravel::test]
async fn single_database_mode_refuses_a_shared_default_cache_store() {
    let (booted, _) = boot(app(Mode::SingleDatabase, "memory", false)).await;
    let error = booted.unwrap_err();
    assert!(
        matches!(
            error.downcast_ref(),
            Some(TenancyError::SharedDefaultCacheStore { store }) if store == "memory"
        ),
        "{error}"
    );
    // What's wrong, why, the fix and the opt-out.
    let message = error.to_string();
    for expected in [
        "isn't a TenantStore",
        "a successful login on one tenant resets another tenant's count",
        "config.cache.add_store(\"tenant\"",
        "laravel_rust_tenancy::cache::DATABASE_DRIVER",
        "config.cache.default = \"tenant\"",
        "allow_shared_default_cache = true",
    ] {
        assert!(
            message.contains(expected),
            "missing {expected:?} in: {message}"
        );
    }
}

#[laravel::test]
async fn single_database_mode_boots_with_a_tenant_store() {
    let (booted, warnings) = boot(app(Mode::SingleDatabase, "tenant", false)).await;
    booted.unwrap();
    assert_eq!(shared_store_warnings(&warnings), 0, "{warnings:?}");
}

#[laravel::test]
async fn single_database_mode_boots_with_the_opt_out_and_warns_once() {
    let (booted, warnings) = boot(app(Mode::SingleDatabase, "memory", true)).await;
    booted.unwrap();
    assert_eq!(shared_store_warnings(&warnings), 1, "{warnings:?}");
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains("login throttling")),
        "{warnings:?}"
    );
}

#[laravel::test]
async fn database_mode_is_unchanged() {
    let (booted, _) = boot(app(Mode::Database, "memory", false)).await;
    assert!(matches!(
        booted.unwrap_err().downcast_ref(),
        Some(TenancyError::SharedDefaultCacheStore { .. })
    ));
    boot(app(Mode::Database, "tenant", false)).await.0.unwrap();
    let (booted, warnings) = boot(app(Mode::Database, "memory", true)).await;
    booted.unwrap();
    assert_eq!(shared_store_warnings(&warnings), 1, "{warnings:?}");
}
