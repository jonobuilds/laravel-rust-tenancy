//! Review 13: scheduled deletion when a run is overtaken by another, when one tenant's deletion
//! panics, and when a synced row is attached to a tenant on its way out. On the driver
//! `TENANCY_TEST_DRIVER` selects.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::large_futures,
    missing_docs
)]

mod support;

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use laravel::Application;
use laravel::testing::MakesConsoleRequests as _;
use laravel::time::{Timestamp, ToSpan as _};
use laravel_rust_tenancy::database::{AnyDatabaseManager, TenantDatabaseManager as _};
use laravel_rust_tenancy::deletion::{self, TenantDeletion, TenantDeletions};
use laravel_rust_tenancy::resolvers::find_with;
use laravel_rust_tenancy::syncing::{self, SyncedResource};
use laravel_rust_tenancy::{Mode, TenancyConfig, TenantKey, Tenants};
use support::{
    PREFIX, Team, database_builder_on, database_name, database_url, process_key, scalar,
    url_or_unreachable, with_database, with_database_name, with_keys,
};
use tokio::sync::Semaphore;

/// The tenants' rows: a tenant exists while its key is here. The handler removes it.
static ROWS: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

fn rows() -> MutexGuard<'static, BTreeSet<String>> {
    ROWS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Stops the next pass while it's armed.
struct Gate {
    armed: AtomicBool,
    entered: Semaphore,
    opened: Semaphore,
}

impl Gate {
    const fn new() -> Self {
        Self {
            armed: AtomicBool::new(false),
            entered: Semaphore::const_new(0),
            opened: Semaphore::const_new(0),
        }
    }

    async fn pass(&self) {
        if self.armed.swap(false, Ordering::SeqCst) {
            self.entered.add_permits(1);
            self.opened.acquire().await.unwrap().forget();
        }
    }
}

/// In the directory, as a run reads the tenant `stalled`.
static READING: Gate = Gate::new();
/// In the handler, for the tenant `held`.
static HANDLING: Gate = Gate::new();

struct Accounts;

impl SyncedResource for Accounts {
    const NAME: &'static str = "accounts";
    type Row = ();

    async fn find(_: &str) -> laravel::Result<Option<()>> {
        Ok(Some(()))
    }

    async fn save_copy((): &()) -> laravel::Result<()> {
        Ok(())
    }

    async fn delete_copy(_: &str) -> laravel::Result<()> {
        Ok(())
    }
}

fn key(label: &str) -> String {
    process_key(&format!("r13_{label}"))
}

fn central(label: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("r13_central_{label}")))
}

fn app(mode: Mode, label: &'static str) -> Application {
    let url = url_or_unreachable();
    let central = with_database_name(&url, &central(label));
    database_builder_on(&url, &central, move |config| config.mode = mode)
        .with_migrations(deletion::migrations())
        .with_migrations(syncing::migrations())
        .with_services(|app| {
            app.instance(Tenants::new(find_with(|key: TenantKey| async move {
                if key.as_str().contains("stalled") {
                    READING.pass().await;
                }
                Ok(rows().contains(key.as_str()).then(|| Team(key.into())))
            })));
            app.instance(TenantDeletions::new(|key: TenantKey| async move {
                assert!(!key.as_str().contains("panics"), "on purpose");
                if key.as_str().contains("held") {
                    HANDLING.pass().await;
                }
                if key.as_str().contains("attached") {
                    let tenants = laravel::resolve::<Tenants>().await?;
                    syncing::attach::<Accounts>(&tenants, "u1", key.as_str()).await?;
                }
                rows().remove(key.as_str());
                Ok(())
            }));
        })
        .create()
}

fn stalled_app() -> Application {
    app(Mode::Database, "stalled")
}

fn held_app() -> Application {
    app(Mode::SingleDatabase, "held")
}

fn busy_app() -> Application {
    app(Mode::SingleDatabase, "busy")
}

fn panics_app() -> Application {
    app(Mode::SingleDatabase, "panics")
}

fn attached_app() -> Application {
    app(Mode::SingleDatabase, "attached")
}

async fn claim_at(started_at: Timestamp) {
    TenantDeletion::query()
        .update()
        .started_at(Some(started_at))
        .await
        .unwrap();
}

async fn claimed_at() -> Option<Timestamp> {
    let row = TenantDeletion::query().first().await.unwrap();
    row.unwrap().started_at
}

fn took_over(report: &deletion::DeletionReport) {
    assert_eq!(report.deleted, Vec::<TenantKey>::new());
    let (_, error) = &report.failed[0];
    assert!(
        error.to_string().contains("another run took over"),
        "{error}"
    );
}

/// R13-1: a run stalled for longer than a claim lasts, while another finished its deletion and the
/// key was given to a new tenant. The new tenant keeps its database and its row.
#[laravel::test(app = stalled_app)]
async fn an_overtaken_run_leaves_a_new_tenant_alone(app: Application) {
    let Some(url) = database_url("an_overtaken_run_leaves_a_new_tenant_alone") else {
        return;
    };
    with_database(&url, &central("stalled"), async {
        app.command("migrate").await.assert_successful();
        with_keys(&url, vec![key("stalled")], |teams| async move {
            let team = &teams[0];
            rows().insert(team.0.clone());
            let tenants = laravel::resolve::<Tenants>().await.unwrap();
            let deletions = laravel::resolve::<TenantDeletions>().await.unwrap();
            deletion::schedule(&tenants, &team.0, Duration::ZERO)
                .await
                .unwrap();
            READING.armed.store(true, Ordering::SeqCst);
            let (stalled, ()) = tokio::join!(deletion::delete_due(&tenants, &deletions), async {
                READING.entered.acquire().await.unwrap().forget();
                claim_at(Timestamp::UNIX_EPOCH + 1.hour()).await;
                let report = deletion::delete_due(&tenants, &deletions).await.unwrap();
                assert_eq!(report.deleted.len(), 1, "{report:?}");
                assert!(!rows().contains(&team.0));
                rows().insert(team.0.clone());
                tenants.provision(team).await.unwrap();
                READING.opened.add_permits(1);
            });
            took_over(&stalled.unwrap());
            assert!(rows().contains(&team.0));
            let config = laravel::config();
            let name = database_name(config.section::<TenancyConfig>(), &team.0);
            let manager = AnyDatabaseManager::from_config().unwrap();
            assert!(manager.exists(&name).await.unwrap());
        })
        .await;
    })
    .await;
}

/// R13-1: a deletion that takes longer than a claim lasts keeps its claim, so no other run starts
/// on it, and a run whose claim is gone stops, wherever it is.
#[laravel::test(app = held_app)]
async fn a_slow_deletion_keeps_its_claim(app: Application) {
    let Some(url) = database_url("a_slow_deletion_keeps_its_claim") else {
        return;
    };
    with_database(&url, &central("held"), async {
        app.command("migrate").await.assert_successful();
        let tenant = key("held");
        rows().insert(tenant.clone());
        let tenants = laravel::resolve::<Tenants>().await.unwrap();
        let deletions = laravel::resolve::<TenantDeletions>().await.unwrap();
        deletion::schedule(&tenants, &tenant, Duration::ZERO)
            .await
            .unwrap();
        deletion::__RENEW_EVERY_MS.fetch_min(50, Ordering::Relaxed);
        HANDLING.armed.store(true, Ordering::SeqCst);
        let (report, ()) = tokio::join!(deletion::delete_due(&tenants, &deletions), async {
            HANDLING.entered.acquire().await.unwrap().forget();
            let first = claimed_at().await;
            // The column may hold whole seconds.
            tokio::time::sleep(Duration::from_millis(1500)).await;
            assert!(claimed_at().await > first);
            // Renewing may be under way: whoever writes last has the claim.
            for _ in 0..20 {
                claim_at(Timestamp::UNIX_EPOCH + 1.hour()).await;
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        });
        took_over(&report.unwrap());
        assert!(rows().contains(&tenant), "its handler was stopped");
    })
    .await;
}

/// A renewal beside the run's own check of its claim isn't taken for another run's.
#[laravel::test(app = busy_app)]
async fn renewing_beside_a_check_keeps_the_claim(app: Application) {
    let Some(url) = database_url("renewing_beside_a_check_keeps_the_claim") else {
        return;
    };
    with_database(&url, &central("busy"), async {
        app.command("migrate").await.assert_successful();
        deletion::__RENEW_EVERY_MS.store(0, Ordering::Relaxed);
        let tenants = laravel::resolve::<Tenants>().await.unwrap();
        let deletions = laravel::resolve::<TenantDeletions>().await.unwrap();
        for n in 0..150 {
            let tenant = key(&format!("busy{n}"));
            rows().insert(tenant.clone());
            deletion::delete_now(&tenants, &deletions, &tenant)
                .await
                .unwrap();
        }
    })
    .await;
}

/// R13-2: a handler that panics for one tenant, the first of every run, doesn't keep the others
/// from being deleted.
#[laravel::test(app = panics_app)]
async fn a_panic_leaves_the_other_tenants_to_be_deleted(app: Application) {
    let Some(url) = database_url("a_panic_leaves_the_other_tenants_to_be_deleted") else {
        return;
    };
    with_database(&url, &central("panics"), async {
        app.command("migrate").await.assert_successful();
        let (panics, after) = (key("a_panics"), key("b_after"));
        rows().extend([panics.clone(), after.clone()]);
        let tenants = laravel::resolve::<Tenants>().await.unwrap();
        for key in [&panics, &after] {
            deletion::schedule(&tenants, key, Duration::ZERO)
                .await
                .unwrap();
        }
        app.command("tenants:delete-due")
            .await
            .assert_exit_code(1)
            .assert_output_contains(&format!("Deleted tenant `{after}`"))
            .assert_error_output_contains(&format!("Tenant `{panics}` wasn't fully deleted"));
        assert!(rows().contains(&panics));
        assert!(!rows().contains(&after));
        let held = deletion::scheduled(&panics).await.unwrap().unwrap();
        assert!(held.started_at.is_some(), "it will be tried again");
    })
    .await;
}

/// R12-9, in a deletion: a copy attached until the tenant is gone leaves no record for the next
/// tenant with the key.
#[laravel::test(app = attached_app)]
async fn a_copy_attached_during_a_deletion_leaves_no_record(app: Application) {
    let Some(url) = database_url("a_copy_attached_during_a_deletion_leaves_no_record") else {
        return;
    };
    with_database(&url, &central("attached"), async {
        app.command("migrate").await.assert_successful();
        let tenant = key("attached");
        rows().insert(tenant.clone());
        app.command(&format!("tenants:delete --tenant={tenant} --force"))
            .await
            .assert_successful();
        assert_eq!(scalar("SELECT count(*) FROM tenant_resources").await, "0");
    })
    .await;
}
