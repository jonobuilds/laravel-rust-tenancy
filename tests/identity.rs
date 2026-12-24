//! Database identity (0.1.0-beta.4): a tenant that stores its database's identity is served only
//! the database that carries it. On the driver `TENANCY_TEST_DRIVER` selects.
//!
//! V-6 and V-7 in `tests/review4_verify.rs` are the findings this closes; the built-in model is
//! covered in `tests/default_tenant.rs`. These cover the rest: a stale or foreign identity, the
//! `ProvisionTenant` job, untracked tenants, and a store that fails.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::large_futures,
    missing_docs
)]

mod support;

use laravel_rust_tenancy::resolvers::IdentityWrite;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use laravel::Application;
use laravel_rust_tenancy::database::TenantDatabaseManager as _;
use laravel_rust_tenancy::provisioning::{IfReady, ProvisionTenant};
use laravel_rust_tenancy::resolvers::TenantFinder;
use laravel_rust_tenancy::{StoredIdentity, TenancyError, Tenant, TenantKey, Tenants, tenancy};
use tokio::sync::Notify;

use support::{Team, database_url, execute, url_or_unreachable, with_cleanup};

static ROWS: LazyLock<Mutex<HashMap<String, Option<String>>>> = LazyLock::new(Mutex::default);
/// Keys whose identity can't be stored, as when the central database is down.
static STORE_FAILS: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);

/// Keys whose next write is stored but reported as a conflict, as when its reply is lost and the
/// framework sends it again.
static REPLY_LOST: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);

/// A key whose identity has just been cleared, as a drop does right before `DROP DATABASE`: that
/// run says so, then waits to go on.
static PAUSE: LazyLock<Mutex<Option<Pause>>> = LazyLock::new(Mutex::default);

/// The key, what the paused run says, and what it waits for.
type Pause = (String, Arc<Notify>, Arc<Notify>);

fn lose_reply(key: &str) {
    REPLY_LOST
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(key.to_owned());
}

fn store_fails(key: &str, fails: bool) {
    let mut keys = STORE_FAILS.lock().unwrap_or_else(PoisonError::into_inner);
    if fails {
        keys.insert(key.to_owned());
    } else {
        keys.remove(key);
    }
}

fn rows() -> MutexGuard<'static, HashMap<String, Option<String>>> {
    ROWS.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone, Debug)]
struct Shop {
    key: String,
    identity: Option<String>,
}

impl Tenant for Shop {
    fn tenant_key(&self) -> String {
        self.key.clone()
    }

    fn database_identity(&self) -> StoredIdentity {
        StoredIdentity::from_column(self.identity.clone())
    }
}

fn load(key: &str) -> Shop {
    let identity = rows().get(key).cloned().flatten();
    Shop {
        key: key.to_owned(),
        identity,
    }
}

struct Shops;

impl TenantFinder for Shops {
    type Tenant = Shop;

    async fn find(&self, key: &TenantKey) -> laravel::Result<Option<Shop>> {
        let identity = rows().get(key.as_str()).cloned();
        Ok(identity.map(|identity| Shop {
            key: key.to_string(),
            identity,
        }))
    }

    async fn store_database_identity(
        &self,
        key: &TenantKey,
        expected: Option<&str>,
        identity: Option<String>,
    ) -> laravel::Result<IdentityWrite> {
        let fails = STORE_FAILS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(key.as_str());
        if fails {
            return Err(laravel::Error::msg("the central database is down"));
        }
        // Central: the package calls the finder outside any tenant scope.
        assert_eq!(tenancy::current_key(), None);
        let cleared = identity.is_none();
        let wrote = compare_and_set(key, expected, identity);
        let pause = if cleared {
            let mut pause = PAUSE.lock().unwrap_or_else(PoisonError::into_inner);
            pause.take_if(|(paused, _, _)| paused.as_str() == key.as_str())
        } else {
            None
        };
        if let Some((_, reached, go_on)) = pause {
            reached.notify_one();
            go_on.notified().await;
        }
        Ok(wrote)
    }
}

/// A compare-and-set under the map's lock, as the contract asks.
fn compare_and_set(
    key: &TenantKey,
    expected: Option<&str>,
    identity: Option<String>,
) -> IdentityWrite {
    let mut rows = rows();
    match rows.get_mut(key.as_str()) {
        Some(row) if row.as_deref() == expected => {
            *row = identity;
            let lost = REPLY_LOST
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(key.as_str());
            if lost {
                IdentityWrite::Conflict
            } else {
                IdentityWrite::Written
            }
        }
        _ => IdentityWrite::Conflict,
    }
}

fn app() -> Application {
    support::database_builder(&url_or_unreachable(), |_| {})
        .with_services(|app| {
            app.instance(Tenants::new(Shops));
        })
        .create()
}

fn is(error: &laravel::Error, expected: fn(&TenancyError) -> bool) -> bool {
    error.downcast_ref::<TenancyError>().is_some_and(expected)
}

fn mismatch(error: &laravel::Error) -> bool {
    is(error, |error| {
        matches!(error, TenancyError::DatabaseIdentityMismatch { .. })
    })
}

async fn tenants() -> laravel::container::Inject<Tenants> {
    laravel::resolve::<Tenants>().await.unwrap()
}

async fn enter(shop: &Shop) -> laravel::Result<String> {
    Box::pin(tenancy::run(shop, async { tenancy::require_key() })).await?
}

#[laravel::test(app = app)]
async fn a_stored_identity_is_required_and_compared(_app: Application) {
    let Some(url) = database_url("a_stored_identity_is_required_and_compared") else {
        return;
    };
    let key = support::unique_key("idshop");
    rows().insert(key.clone(), None);
    with_cleanup(&url, std::slice::from_ref(&key), async {
        // Not provisioned: not ready, not a mismatch.
        let error = enter(&load(&key)).await.unwrap_err();
        assert!(
            is(&error, |error| matches!(
                error,
                TenancyError::TenantNotReady { .. }
            )),
            "{error:?}"
        );

        let report = tenants().await.provision(&load(&key)).await.unwrap();
        assert_eq!(rows()[&key], report.identity);
        assert_eq!(enter(&load(&key)).await.unwrap(), key);

        // A tenant value carrying another identity is refused, even with the connection
        // registered and inside the revalidation interval.
        let forged = Shop {
            key: key.clone(),
            identity: Some("0123456789abcdef".into()),
        };
        let error = enter(&forged).await.unwrap_err();
        assert!(mismatch(&error));
        assert!(
            error
                .to_string()
                .contains("doesn't carry the identity stored"),
            "{error}"
        );
        // And one carrying none.
        let blank = Shop {
            key: key.clone(),
            identity: None,
        };
        assert!(mismatch(&enter(&blank).await.unwrap_err()));
        // The right one still enters, after the registration was dropped and made again.
        assert_eq!(enter(&load(&key)).await.unwrap(), key);

        // Resuming with another identity stored is refused whatever `IfReady` says.
        for if_ready in [IfReady::Refuse, IfReady::Migrate] {
            let error = tenants()
                .await
                .resume_provisioning(&forged, if_ready)
                .await
                .unwrap_err();
            assert!(mismatch(&error), "{error:?}");
        }
        // The owner may migrate its own ready database.
        tenants()
            .await
            .resume_provisioning(&load(&key), IfReady::Migrate)
            .await
            .unwrap();

        // Deprovisioning clears the identity, then drops.
        tenants().await.deprovision(&load(&key)).await.unwrap();
        assert_eq!(rows()[&key], None);
        let error = enter(&load(&key)).await.unwrap_err();
        assert!(
            is(&error, |error| matches!(
                error,
                TenancyError::TenantNotReady { .. }
            )),
            "{error:?}"
        );
    })
    .await;
    rows().remove(&key);
}

/// The identity is stored when provisioning writes the marker, before migrating, so a run that
/// stops part-way is continued under it, and requests see a tenant that isn't ready (not a
/// mismatch) meanwhile.
#[laravel::test(app = app)]
async fn a_partial_run_resumes_under_its_identity(app: Application) {
    use laravel::testing::MakesConsoleRequests as _;
    let Some(url) = database_url("a_partial_run_resumes_under_its_identity") else {
        return;
    };
    let key = support::unique_key("idpartial");
    rows().insert(key.clone(), None);
    with_cleanup(&url, std::slice::from_ref(&key), async {
        // Created and marked `provisioning`, not migrated.
        app.command(&format!("tenants:create-database --tenant={key}"))
            .await
            .assert_successful();
        let first = rows()[&key].clone();
        assert!(first.is_some(), "stored when the marker was written");
        let error = enter(&load(&key)).await.unwrap_err();
        assert!(
            is(&error, |error| matches!(
                error,
                TenancyError::TenantNotReady { .. }
            )),
            "{error:?}"
        );

        app.command(&format!("tenants:create-database --migrate --tenant={key}"))
            .await
            .assert_successful();
        assert_eq!(rows()[&key], first, "the same database, the same identity");
        assert_eq!(enter(&load(&key)).await.unwrap(), key);

        // The job's retry on the ready database it provisioned refuses it as
        // `AlreadyProvisioned`, not as a mismatch: the identity is its own.
        let error = tenants()
            .await
            .resume_provisioning(&load(&key), IfReady::Refuse)
            .await
            .unwrap_err();
        assert!(
            is(&error, |error| matches!(
                error,
                TenancyError::AlreadyProvisioned { .. }
            )),
            "{error:?}"
        );
    })
    .await;
    rows().remove(&key);
}

/// The `ProvisionTenant` job stores the identity through the finder.
#[laravel::test(app = app)]
async fn the_job_stores_the_identity(_app: Application) {
    let Some(url) = database_url("the_job_stores_the_identity") else {
        return;
    };
    let key = support::unique_key("idjob");
    rows().insert(key.clone(), None);
    with_cleanup(&url, std::slice::from_ref(&key), async {
        let key_parsed = TenantKey::parse(&key).unwrap();
        // The test application's queue runs jobs inline.
        ProvisionTenant::new(&key_parsed)
            .dispatch_sync()
            .await
            .unwrap();
        assert!(rows()[&key].is_some());
        assert_eq!(enter(&load(&key)).await.unwrap(), key);
    })
    .await;
    rows().remove(&key);
}

/// When the identity can't be stored, provisioning stops before migrating and deprovisioning
/// before dropping.
#[laravel::test(app = app)]
async fn a_store_that_fails_stops_the_lifecycle(_app: Application) {
    let Some(url) = database_url("a_store_that_fails_stops_the_lifecycle") else {
        return;
    };
    let key = support::unique_key("idfail");
    rows().insert(key.clone(), None);
    with_cleanup(&url, std::slice::from_ref(&key), async {
        store_fails(&key, true);
        let failed = tenants().await.provision(&load(&key)).await;
        store_fails(&key, false);
        assert!(failed.is_err());
        assert_eq!(rows()[&key], None);
        // The identity is stored before the database is created: nothing was created.
        assert!(!database_exists(&key).await);
        // So the retry creates it, and stores.
        tenants()
            .await
            .resume_provisioning(&load(&key), IfReady::Refuse)
            .await
            .unwrap();
        assert!(rows()[&key].is_some());

        store_fails(&key, true);
        let failed = tenants().await.deprovision(&load(&key)).await;
        store_fails(&key, false);
        assert!(failed.is_err());
        assert_eq!(
            enter(&load(&key)).await.unwrap(),
            key,
            "nothing was dropped"
        );
    })
    .await;
    rows().remove(&key);
}

/// A stored identity reported as a conflict, because the write ran twice, is this run's own.
/// Another run's stays a conflict, and so does a row found cleared: who cleared it can't be told.
#[laravel::test(app = app)]
async fn an_identity_whose_reply_was_lost_is_our_own(_app: Application) {
    let Some(url) = database_url("an_identity_whose_reply_was_lost_is_our_own") else {
        return;
    };
    let key = support::unique_key("idlost");
    rows().insert(key.clone(), None);
    with_cleanup(&url, std::slice::from_ref(&key), async {
        let conflict = |error: &laravel::Error| {
            is(error, |error| {
                matches!(error, TenancyError::IdentityConflict { .. })
            })
        };
        lose_reply(&key);
        let report = tenants().await.provision(&load(&key)).await.unwrap();
        assert_eq!(rows()[&key], report.identity);
        assert_eq!(enter(&load(&key)).await.unwrap(), key);

        // Cleared, with the reply lost: refused before anything is dropped, and run again it
        // finishes.
        lose_reply(&key);
        let error = tenants().await.deprovision(&load(&key)).await.unwrap_err();
        assert!(conflict(&error), "{error:?}");
        assert_eq!(rows()[&key], None);
        assert!(database_exists(&key).await);
        assert!(
            tenants()
                .await
                .deprovision(&load(&key))
                .await
                .unwrap()
                .dropped
        );

        // Another run's identity on the row.
        let stale = load(&key);
        let theirs = Some("0123456789abcdef0123456789abcdef".to_owned());
        rows().insert(key.clone(), theirs.clone());
        let error = tenants().await.provision(&stale).await.unwrap_err();
        assert!(conflict(&error), "{error:?}");
        assert_eq!(rows()[&key], theirs, "another run's identity was replaced");
        assert!(!database_exists(&key).await);
    })
    .await;
    rows().remove(&key);
}

fn tenant_database(key: &str) -> String {
    support::database_name(
        laravel::config().section::<laravel_rust_tenancy::TenancyConfig>(),
        key,
    )
}

async fn database_exists(key: &str) -> bool {
    laravel_rust_tenancy::database::AnyDatabaseManager::from_config()
        .unwrap()
        .exists(&tenant_database(key))
        .await
        .unwrap()
}

/// Every path that continues an existing database, for a tenant whose row stores `identity`.
/// Returns what each one did, `Ok` or the error.
async fn continue_every_way(app: &Application, key: &str) -> Vec<(String, bool)> {
    use laravel::testing::MakesConsoleRequests as _;
    let mut outcomes = Vec::new();
    for if_ready in [IfReady::Refuse, IfReady::Migrate] {
        let result = tenants()
            .await
            .resume_provisioning(&load(key), if_ready)
            .await;
        outcomes.push((
            format!("resume_provisioning({if_ready:?})"),
            result.is_err_and(|error| mismatch(&error)),
        ));
    }
    let job = ProvisionTenant::new(&TenantKey::parse(key).unwrap())
        .dispatch_sync()
        .await;
    outcomes.push(("ProvisionTenant".to_owned(), job.is_err()));
    for command in [
        "tenants:migrate",
        "tenants:create-database",
        "tenants:create-database --migrate",
        "tenants:mark-ready",
    ] {
        let refused = app
            .command(&format!("{command} --tenant={key}"))
            .await
            .exit_code()
            == 1;
        outcomes.push((command.to_owned(), refused));
    }
    outcomes
}

/// A database that exists under a tracked tenant's name but carries no marker (a run that
/// stopped between creating it and writing its marker, or one made by hand) is never continued:
/// not with the identity the run stored, and not with none stored. Nothing is stored. It isn't
/// shown to be the tenant's, so deprovisioning refuses it too (R8-2): it's dropped by hand, and
/// the tenant provisioned again.
#[laravel::test(app = app)]
async fn a_database_without_the_stored_identity_is_never_continued(app: Application) {
    let Some(url) = database_url("a_database_without_the_stored_identity_is_never_continued")
    else {
        return;
    };
    let key = support::unique_key("idnomark");
    with_cleanup(&url, std::slice::from_ref(&key), async {
        laravel_rust_tenancy::database::AnyDatabaseManager::from_config()
            .unwrap()
            .create(&tenant_database(&key))
            .await
            .unwrap();
        for stored in [Some("0123456789abcdef0123456789abcdef".to_owned()), None] {
            rows().insert(key.clone(), stored.clone());
            for (path, refused) in continue_every_way(&app, &key).await {
                assert!(
                    refused,
                    "{path} continued a database without a marker ({stored:?})"
                );
            }
            assert_eq!(rows()[&key], stored, "something stored an identity");
            let refused = tenants()
                .await
                .deprovision(&load(&key))
                .await
                .expect_err("deprovisioning dropped a database without a marker");
            assert!(
                matches!(
                    refused.downcast_ref::<TenancyError>(),
                    Some(TenancyError::DatabaseNotOwned { .. })
                ),
                "{refused}"
            );
            assert_eq!(rows()[&key], stored, "deprovisioning cleared the identity");
        }
        // By hand, as the known-limits page says, after checking it holds nothing.
        let manager = laravel_rust_tenancy::database::AnyDatabaseManager::from_config().unwrap();
        manager.drop(&tenant_database(&key)).await.unwrap();
        tenants().await.deprovision(&load(&key)).await.unwrap();
        tenants().await.provision(&load(&key)).await.unwrap();
        assert_eq!(enter(&load(&key)).await.unwrap(), key);
    })
    .await;
    rows().remove(&key);
}

/// What a marker says is untrusted: an identity that isn't 1 to 64 ASCII letters and digits is
/// no identity. It matches no row, and `tenants:record-identity` won't adopt the database.
#[laravel::test(app = app)]
async fn a_malformed_marker_identity_is_no_identity(app: Application) {
    use laravel::testing::MakesConsoleRequests as _;
    let Some(url) = database_url("a_malformed_marker_identity_is_no_identity") else {
        return;
    };
    let key = support::unique_key("idbad");
    rows().insert(key.clone(), None);
    with_cleanup(&url, std::slice::from_ref(&key), async {
        tenants().await.provision(&load(&key)).await.unwrap();
        let stored = rows()[&key].clone().unwrap();
        // The row stores the identity; the marker gets it with something appended.
        let tampered = format!("{stored}' OR '1'='1");
        let direct = support::direct_connection(&url, &tenant_database(&key));
        direct
            .query(support::q(&support::sql(
                "UPDATE tenant_provisioning SET identity = $1 WHERE id = 1",
            )))
            .bind(tampered)
            .statement()
            .await
            .unwrap();
        direct.close().await;
        // Another identity forgets the registration this process holds; then the real row is
        // registered afresh, which reads the marker.
        let other = Shop {
            key: key.clone(),
            identity: Some("ffffffffffffffffffffffffffffffff".to_owned()),
        };
        assert!(mismatch(&enter(&other).await.unwrap_err()));
        assert!(mismatch(&enter(&load(&key)).await.unwrap_err()));

        // An operator asked to adopt it is refused too.
        rows().insert(key.clone(), None);
        app.command(&format!("tenants:record-identity --tenant={key}"))
            .await
            .assert_exit_code(1)
            .assert_error_output_contains("isn't an identity");
        assert_eq!(rows()[&key], None);
    })
    .await;
    rows().remove(&key);
}

async fn create_notes(tx: &mut laravel::db::Transaction<'_>) -> laravel::Result<()> {
    tx.query(support::q(
        "CREATE TABLE notes (id BIGINT PRIMARY KEY, body TEXT NOT NULL)",
    ))
    .statement()
    .await?;
    Ok(())
}

fn one_migration() -> laravel_rust_tenancy::migrations::TenantMigrations {
    laravel_rust_tenancy::migrations::TenantMigrations::new().add(
        "2026_12_05_000001_create_notes",
        laravel_rust_tenancy::tenant_migration!(create_notes),
    )
}

fn upgrade_app() -> Application {
    support::database_builder(&url_or_unreachable(), |_| {})
        .with_services(|app| {
            app.instance(Tenants::new(Shops));
            app.instance(one_migration());
        })
        .create()
}

/// The upgrade path for a PostgreSQL tenant from before 0.1.0-beta.3 (no marker, migrations all
/// applied) in an application that now tracks identities: every other path refuses it, and
/// `tenants:record-identity`, which an operator runs by name, gives it a marker and an identity
/// and records it. On MySQL and SQLite such a database was never ready, and isn't adopted.
#[laravel::test(app = upgrade_app)]
async fn a_tenant_from_before_markers_is_adopted_only_by_record_identity(app: Application) {
    use laravel::testing::MakesConsoleRequests as _;
    let Some(url) = database_url("a_tenant_from_before_markers_is_adopted_only_by_record_identity")
    else {
        return;
    };
    let key = support::unique_key("idlegacy");
    rows().insert(key.clone(), None);
    with_cleanup(&url, std::slice::from_ref(&key), async {
        let database = tenant_database(&key);
        laravel_rust_tenancy::database::AnyDatabaseManager::from_config()
            .unwrap()
            .create(&database)
            .await
            .unwrap();
        let direct = support::direct_connection(&url, &database);
        one_migration().migrate(&direct).await.unwrap();
        direct.close().await;

        for (path, refused) in continue_every_way(&app, &key).await {
            assert!(refused, "{path} adopted a database from before markers");
        }
        assert_eq!(rows()[&key], None);
        assert!(enter(&load(&key)).await.is_err());

        let recorded = app
            .command(&format!("tenants:record-identity --tenant={key}"))
            .await;
        if support::driver() == support::TestDriver::Postgres {
            recorded.assert_successful();
            let stored = rows()[&key].clone().expect("recorded");
            assert_eq!(enter(&load(&key)).await.unwrap(), key);
            let marker = Box::pin(tenancy::run(&load(&key), async {
                support::scalar("SELECT identity FROM tenant_provisioning WHERE id = 1").await
            }))
            .await
            .unwrap();
            assert_eq!(marker, stored);
        } else {
            recorded
                .assert_exit_code(1)
                .assert_error_output_contains("isn't ready");
            assert_eq!(rows()[&key], None);
        }
    })
    .await;
    rows().remove(&key);
}

fn lax_app() -> Application {
    // A finder that matches keys loosely and returns another tenant: `acme` for `acme-x`.
    let lax = || {
        laravel_rust_tenancy::resolvers::find_with(|key: TenantKey| async move {
            Ok(Some(Team(key.as_str().trim_end_matches("-x").to_owned())))
        })
    };
    support::database_builder(&url_or_unreachable(), |_| {})
        .with_services(move |app| {
            app.instance(Tenants::new(lax()));
        })
        .with_routing(move |routing, _config| {
            routing.routes(move |route: &mut laravel::routing::Router| {
                route
                    .middleware(laravel_rust_tenancy::middleware::InitializeTenancy::new(
                        laravel_rust_tenancy::resolvers::HeaderResolver::new(),
                        lax(),
                    ))
                    .group(|route| {
                        route.get("/key", || async { tenancy::require_key() });
                    });
            });
        })
        .create()
}

/// A finder asked for one key that returns a tenant with another is refused, by requests and by
/// `Tenants::find`: a key never runs as another tenant, whatever the finder's lookup matched.
#[laravel::test(app = lax_app)]
async fn a_finder_that_returns_another_tenant_is_refused(app: Application) {
    use laravel::testing::MakesHttpRequests as _;
    let other = |error: &laravel::Error| {
        is(error, |error| {
            matches!(error, TenancyError::FinderReturnedOtherTenant { .. })
        })
    };
    let error = tenants()
        .await
        .find(&TenantKey::parse("acme-x").unwrap())
        .await
        .unwrap_err();
    assert!(other(&error), "{error:?}");
    let response = app.get("/key").header("x-tenant", "acme-x").await;
    assert_eq!(response.status().as_u16(), 500, "{}", response.text());
    // Exact matches still work (the database isn't needed to refuse; this one isn't provisioned).
    assert!(
        tenants()
            .await
            .find(&TenantKey::parse("acme").unwrap())
            .await
            .unwrap()
            .is_some()
    );
}

/// A tenant that doesn't track identities behaves as in 0.1.0-beta.3, finder or not.
#[laravel::test(app = app)]
async fn untracked_tenants_are_unchanged(_app: Application) {
    let Some(url) = database_url("untracked_tenants_are_unchanged") else {
        return;
    };
    let key = support::unique_key("iduntracked");
    with_cleanup(&url, std::slice::from_ref(&key), async {
        let team = Team(key.clone());
        assert_eq!(team.database_identity(), StoredIdentity::Untracked);
        tenants().await.provision(&team).await.unwrap();
        Box::pin(tenancy::run(&team, async {
            execute("CREATE TABLE notes (id BIGINT PRIMARY KEY)").await;
        }))
        .await
        .unwrap();
        tenants()
            .await
            .resume_provisioning(&team, IfReady::Migrate)
            .await
            .unwrap();
        tenants().await.deprovision(&team).await.unwrap();
    })
    .await;
}

fn short_waits() -> Application {
    support::database_builder(&url_or_unreachable(), |config| {
        config.migration_lock_timeout = Duration::from_secs(1);
    })
    .with_services(|app| {
        app.instance(Tenants::new(Shops));
    })
    .create()
}

/// A drop has checked the database, cleared the identity, and is about to send its
/// `DROP DATABASE`. Another run finishes the drop, makes the tenant's database anew and serves
/// it: the first run must not drop that one. On every driver: SQLite has no server to be late,
/// but the check and the removal of the file are as far apart.
#[laravel::test(app = short_waits)]
async fn a_drop_doesnt_take_a_database_made_after_its_check(_app: Application) {
    let Some(url) = database_url("a_drop_doesnt_take_a_database_made_after_its_check") else {
        return;
    };
    let key = support::unique_key("idpause");
    rows().insert(key.clone(), None);
    with_cleanup(&url, std::slice::from_ref(&key), async {
        tenants().await.provision(&load(&key)).await.unwrap();
        let (reached, go_on) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        *PAUSE.lock().unwrap_or_else(PoisonError::into_inner) =
            Some((key.clone(), Arc::clone(&reached), Arc::clone(&go_on)));
        let first = async { Box::pin(tenants().await.deprovision(&load(&key))).await };
        let second = async {
            reached.notified().await;
            let made = async {
                Box::pin(tenants().await.deprovision(&load(&key))).await?;
                Box::pin(tenants().await.provision(&load(&key))).await
            }
            .await;
            go_on.notify_one();
            made
        };
        let (first, second) = tokio::join!(first, second);
        if second.is_ok() {
            let served = enter(&load(&key)).await;
            assert!(served.is_ok(), "the first run dropped it: {served:?}");
        }
        first.unwrap();
        let error = second.unwrap_err().to_string();
        assert!(
            error.contains("another process is making, dropping"),
            "{error}"
        );
        // The lock went with the first run.
        tenants().await.provision(&load(&key)).await.unwrap();
        tenants().await.deprovision(&load(&key)).await.unwrap();
    })
    .await;
    rows().remove(&key);
}
