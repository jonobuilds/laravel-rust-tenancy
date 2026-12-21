//! Milestone 1: the tenant scope, without a database.
//!
//! Covers safety invariants 1 (fail closed), 4 (`central` restores the tenant) and 5 (key
//! validation), plus the context mirror and `tenancy::spawn`.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(clippy::unused_async)]

use std::panic::AssertUnwindSafe;
use std::time::Duration;

use futures_util::FutureExt as _;
use laravel::Application;
use laravel_rust_tenancy::{
    Mode, TenancyConfig, TenancyError, TenancyServiceProvider, Tenant, tenancy,
};

#[derive(Clone, Debug, PartialEq)]
struct Team(&'static str);

impl Tenant for Team {
    fn tenant_key(&self) -> String {
        self.0.to_owned()
    }
}

#[derive(Clone, Debug)]
struct OtherTenant;

impl Tenant for OtherTenant {
    fn tenant_key(&self) -> String {
        "other".into()
    }
}

/// Single-database mode, so scopes don't need a database connection.
fn create() -> Application {
    Application::configure()
        .with_config(|config, _env| {
            config.cache.add_store(
                "tenant",
                laravel::config::cache::StoreConfig::custom(
                    laravel_rust_tenancy::cache::MEMORY_DRIVER,
                ),
            );
            config.cache.default = "tenant".into();
        })
        .with_providers(|providers| {
            providers.add(TenancyServiceProvider);
        })
        .with_config(|config, _env| {
            config.section_mut::<TenancyConfig>().mode = Mode::SingleDatabase;
        })
        .create()
}

fn is_no_tenant(error: &laravel::Error) -> bool {
    matches!(error.downcast_ref(), Some(TenancyError::NoTenant))
}

fn context_tenant() -> Option<String> {
    laravel::context::get("tenant")
}

// Invariant 1: tenant-scoped helpers fail closed.

#[laravel::test(app = create)]
async fn helpers_fail_with_no_tenant_outside_a_scope(_app: Application) {
    assert_eq!(tenancy::current_key(), None);
    assert!(is_no_tenant(&tenancy::require_key().unwrap_err()));
    assert!(is_no_tenant(&tenancy::current::<Team>().unwrap_err()));
}

#[laravel::test(app = create)]
async fn helpers_fail_with_no_tenant_inside_central(_app: Application) {
    tenancy::run(&Team("acme"), async {
        tenancy::central(async {
            assert_eq!(tenancy::current_key(), None);
            assert!(is_no_tenant(&tenancy::require_key().unwrap_err()));
            assert!(is_no_tenant(&tenancy::current::<Team>().unwrap_err()));
        })
        .await;
    })
    .await
    .unwrap();
}

#[laravel::test(app = create)]
async fn no_tenant_renders_as_a_server_error(_app: Application) {
    assert_eq!(tenancy::require_key().unwrap_err().status(), 500);
}

#[laravel::test(app = create)]
async fn the_context_value_alone_does_not_set_a_tenant(_app: Application) {
    laravel::context::add("tenant", "acme");

    assert_eq!(tenancy::current_key(), None);
    assert!(is_no_tenant(&tenancy::require_key().unwrap_err()));
}

#[laravel::test(app = create)]
async fn current_returns_the_tenant_and_checks_its_type(_app: Application) {
    tenancy::run(&Team("acme"), async {
        assert_eq!(tenancy::current::<Team>().unwrap(), Team("acme"));
        assert!(matches!(
            tenancy::current::<OtherTenant>()
                .unwrap_err()
                .downcast_ref(),
            Some(TenancyError::WrongTenantType { .. })
        ));
    })
    .await
    .unwrap();
}

// Scopes and the context mirror.

#[laravel::test(app = create)]
async fn run_sets_and_then_clears_the_tenant(_app: Application) {
    tenancy::run(&Team("acme"), async {
        assert_eq!(tenancy::require_key().unwrap(), "acme");
        assert_eq!(context_tenant().as_deref(), Some("acme"));
    })
    .await
    .unwrap();

    assert_eq!(tenancy::current_key(), None);
    assert_eq!(context_tenant(), None);
}

#[laravel::test(app = create)]
async fn nested_runs_switch_tenant_and_switch_back(_app: Application) {
    tenancy::run(&Team("acme"), async {
        tenancy::run(&Team("globex"), async {
            assert_eq!(tenancy::current_key().as_deref(), Some("globex"));
            assert_eq!(context_tenant().as_deref(), Some("globex"));
        })
        .await
        .unwrap();

        assert_eq!(tenancy::current_key().as_deref(), Some("acme"));
        assert_eq!(context_tenant().as_deref(), Some("acme"));
    })
    .await
    .unwrap();
}

#[laravel::test(app = create)]
async fn concurrent_scopes_in_one_task_stay_separate(_app: Application) {
    async fn observe(tenant: &'static str) -> Vec<Option<String>> {
        let mut seen = Vec::new();
        for _ in 0..5 {
            seen.push(tenancy::current_key());
            tokio::task::yield_now().await;
        }
        assert!(seen.iter().all(|key| key.as_deref() == Some(tenant)));
        seen
    }

    let (acme, globex) = tokio::join!(
        tenancy::run(&Team("acme"), observe("acme")),
        tenancy::run(&Team("globex"), observe("globex")),
    );

    assert_eq!(acme.unwrap().len(), 5);
    assert_eq!(globex.unwrap().len(), 5);
}

// Invariant 4: `central` restores the tenant afterwards.

#[laravel::test(app = create)]
async fn central_restores_the_tenant_after_finishing(_app: Application) {
    tenancy::run(&Team("acme"), async {
        tenancy::central(async {
            assert_eq!(context_tenant(), None);
        })
        .await;

        assert_eq!(tenancy::current_key().as_deref(), Some("acme"));
        assert_eq!(context_tenant().as_deref(), Some("acme"));
    })
    .await
    .unwrap();
}

#[laravel::test(app = create)]
async fn central_restores_the_tenant_after_an_early_return(_app: Application) {
    tenancy::run(&Team("acme"), async {
        let result: laravel::Result<()> = tenancy::central(async {
            tenancy::require_key()?;
            unreachable!("require_key fails inside central");
        })
        .await;

        assert!(is_no_tenant(&result.unwrap_err()));
        assert_eq!(tenancy::current_key().as_deref(), Some("acme"));
        assert_eq!(context_tenant().as_deref(), Some("acme"));
    })
    .await
    .unwrap();
}

#[laravel::test(app = create)]
async fn central_restores_the_tenant_after_a_panic(_app: Application) {
    tenancy::run(&Team("acme"), async {
        let outcome = AssertUnwindSafe(tenancy::central(async {
            panic!("central work failed");
        }))
        .catch_unwind()
        .await;

        assert!(outcome.is_err());
        assert_eq!(tenancy::current_key().as_deref(), Some("acme"));
        assert_eq!(context_tenant().as_deref(), Some("acme"));
    })
    .await
    .unwrap();
}

#[laravel::test(app = create)]
async fn central_restores_the_tenant_when_dropped(_app: Application) {
    tenancy::run(&Team("acme"), async {
        let timed_out = tokio::time::timeout(
            Duration::from_millis(10),
            tenancy::central(std::future::pending::<()>()),
        )
        .await;

        assert!(timed_out.is_err());
        assert_eq!(tenancy::current_key().as_deref(), Some("acme"));
        assert_eq!(context_tenant().as_deref(), Some("acme"));
    })
    .await
    .unwrap();
}

// Invariant 5: tenant keys are validated before use.

#[laravel::test(app = create)]
async fn run_rejects_invalid_keys_without_running_the_future(_app: Application) {
    for key in [
        "",
        "acme corp",
        "../etc",
        "a;DROP",
        "ténant",
        &*"a".repeat(65).leak(),
    ] {
        let mut ran = false;
        let error = tenancy::run(&Team(key), async { ran = true })
            .await
            .unwrap_err();

        assert!(!ran, "the future ran for {key:?}");
        assert!(matches!(
            error.downcast_ref(),
            Some(TenancyError::InvalidKey { .. })
        ));
        assert_eq!(tenancy::current_key(), None);
        assert_eq!(context_tenant(), None);
    }
}

#[laravel::test(app = create)]
async fn run_accepts_keys_at_the_length_limit(_app: Application) {
    let key: &'static str = "a".repeat(64).leak();

    let seen = tenancy::run(&Team(key), async { tenancy::current_key() })
        .await
        .unwrap();
    assert_eq!(seen.as_deref(), Some(key));
}

// Invariant 6: spawned tasks.

#[laravel::test(app = create)]
async fn tenancy_spawn_carries_the_tenant(_app: Application) {
    let key = tenancy::run(&Team("acme"), async {
        tenancy::spawn(async { tenancy::current_key() })
            .await
            .unwrap()
    })
    .await
    .unwrap();

    assert_eq!(key.as_deref(), Some("acme"));
}

#[laravel::test(app = create)]
async fn framework_spawn_does_not_carry_the_tenant(_app: Application) {
    let key = tenancy::run(&Team("acme"), async {
        laravel::task::spawn(async { tenancy::current_key() })
            .await
            .unwrap()
    })
    .await
    .unwrap();

    assert_eq!(key, None);
}

#[laravel::test(app = create)]
async fn tenancy_spawn_outside_a_scope_has_no_tenant(_app: Application) {
    let key = tenancy::spawn(async { tenancy::current_key() })
        .await
        .unwrap();

    assert_eq!(key, None);
}
