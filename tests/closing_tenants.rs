//! Deleting one tenant now, going on with a deletion that stopped, and withdrawing one whose
//! tenant has another database by the time it's due. On the driver `TENANCY_TEST_DRIVER` selects.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::large_futures,
    missing_docs
)]

mod support;

use std::collections::BTreeMap;
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use laravel::Application;
use laravel::testing::MakesConsoleRequests as _;
use laravel_rust_tenancy::database::{AnyDatabaseManager, TenantDatabaseManager as _};
use laravel_rust_tenancy::deletion::{self, TenantDeletions};
use laravel_rust_tenancy::migrations::TenantMigrations;
use laravel_rust_tenancy::resolvers::{IdentityWrite, TenantFinder};
use laravel_rust_tenancy::{StoredIdentity, TenancyError, Tenant, TenantKey, Tenants, tenancy};
use support::{PREFIX, process_key, url_or_unreachable, with_database, with_database_name};

/// The tenants' rows: key to stored identity.
static ROWS: LazyLock<Mutex<BTreeMap<String, Option<String>>>> = LazyLock::new(Mutex::default);
/// Whether the handler fails, once.
static FAIL: Mutex<bool> = Mutex::new(false);

fn rows() -> MutexGuard<'static, BTreeMap<String, Option<String>>> {
    ROWS.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone)]
struct Shop(String, Option<String>);

impl Tenant for Shop {
    fn tenant_key(&self) -> String {
        self.0.clone()
    }

    fn database_identity(&self) -> StoredIdentity {
        StoredIdentity::from_column(self.1.clone())
    }
}

struct Shops;

impl TenantFinder for Shops {
    type Tenant = Shop;

    async fn find(&self, key: &TenantKey) -> laravel::Result<Option<Shop>> {
        let identity = rows().get(key.as_str()).cloned();
        Ok(identity.map(|identity| Shop(key.to_string(), identity)))
    }

    async fn store_database_identity(
        &self,
        key: &TenantKey,
        expected: Option<&str>,
        identity: Option<String>,
    ) -> laravel::Result<IdentityWrite> {
        Ok(match rows().get_mut(key.as_str()) {
            Some(row) if row.as_deref() == expected => {
                *row = identity;
                IdentityWrite::Written
            }
            _ => IdentityWrite::Conflict,
        })
    }
}

fn central() -> String {
    format!("{PREFIX}{}", process_key("closing"))
}

fn app() -> Application {
    let url = url_or_unreachable();
    support::database_builder_on(&url, &with_database_name(&url, &central()), |config| {
        config.require_database_identity = true;
    })
    .with_migrations(deletion::migrations())
    .with_services(|app| {
        app.instance(Tenants::new(Shops));
        app.instance(TenantMigrations::new());
        app.instance(TenantDeletions::new(|key: TenantKey| async move {
            if std::mem::take(&mut *FAIL.lock().unwrap_or_else(PoisonError::into_inner)) {
                return Err(laravel::Error::msg("the handler failed on purpose"));
            }
            rows().remove(key.as_str());
            Ok(())
        }));
    })
    .create()
}

/// Add a row for `key` and provision it.
async fn provision(tenants: &Tenants, key: &str) -> Shop {
    let shop = Shop(key.into(), None);
    rows().insert(key.into(), None);
    tenants.provision(&shop).await.unwrap();
    Shop(key.into(), rows().get(key).cloned().flatten())
}

async fn exists(key: &str) -> bool {
    let manager = AnyDatabaseManager::from_config().unwrap();
    manager.exists(&format!("{PREFIX}{key}")).await.unwrap()
}

#[laravel::test(app = app)]
async fn a_deletion_is_of_one_database_not_of_a_key(app: Application) {
    let Some(url) = support::database_url("closing_tenants") else {
        return;
    };
    let keys = [process_key("close_a"), process_key("close_b")];
    with_database(&url, &central(), async {
        app.command("migrate").await.assert_successful();
        let tenants = laravel::resolve::<Tenants>().await.unwrap();
        let (gone, again) = (&keys[0], &keys[1]);

        // Now: nothing without --force; a handler that fails leaves it to be resumed.
        provision(&tenants, gone).await;
        app.command(&format!("tenants:delete --tenant={gone}"))
            .await
            .assert_failed();
        assert!(exists(gone).await);
        app.command(&format!("tenants:delete --tenant={gone} --force --resume"))
            .await
            .assert_failed();
        *FAIL.lock().unwrap() = true;
        app.command(&format!("tenants:delete --tenant={gone} --force"))
            .await
            .assert_failed();
        assert!(!exists(gone).await, "its database went first");
        assert!(rows().contains_key(gone));
        // Claimed, so only asking to resume goes on with it at once.
        app.command(&format!("tenants:delete --tenant={gone} --force"))
            .await
            .assert_failed();
        app.command(&format!("tenants:delete --tenant={gone} --force --resume"))
            .await
            .assert_successful();
        assert!(!rows().contains_key(gone));
        assert_eq!(deletion::scheduled(gone).await.unwrap(), None);

        // Removed and made again under the same key since: another tenant's database.
        let first = provision(&tenants, again).await;
        deletion::schedule(&tenants, again, Duration::ZERO)
            .await
            .unwrap();
        tenants.deprovision(&first).await.unwrap();
        let second = provision(&tenants, again).await;
        assert_ne!(first.1, second.1);
        app.command("tenants:delete-due")
            .await
            .assert_successful()
            .assert_output_contains("the schedule was withdrawn");
        assert!(exists(again).await, "the new database stays");
        assert!(rows().contains_key(again));
        assert_eq!(deletion::scheduled(again).await.unwrap(), None);
        tenants.deprovision(&second).await.unwrap();
    })
    .await;
}

/// `require_database_identity`: a tenant type that stores none is refused, before a database is
/// made for it.
#[laravel::test(app = app)]
async fn a_tenant_without_a_stored_identity_is_refused(_app: Application) {
    let plain = support::Team(process_key("close_plain"));
    let refused = |error: laravel::Error| {
        assert!(
            matches!(
                error.downcast_ref::<TenancyError>(),
                Some(TenancyError::DatabaseIdentityRequired { .. })
            ),
            "{error}"
        );
    };
    refused(Box::pin(tenancy::run(&plain, async {})).await.unwrap_err());
    let tenants = laravel::resolve::<Tenants>().await.unwrap();
    refused(tenants.provision(&plain).await.unwrap_err());
}

fn central_all() -> String {
    format!("{PREFIX}{}", process_key("dropall"))
}

/// The tenants `tenants:drop-databases` walks: this test's own.
struct Few;

impl TenantFinder for Few {
    type Tenant = Shop;

    async fn find(&self, key: &TenantKey) -> laravel::Result<Option<Shop>> {
        Shops.find(key).await
    }

    async fn chunk(
        &self,
        after: Option<&TenantKey>,
        limit: std::num::NonZeroUsize,
    ) -> laravel::Result<Vec<Shop>> {
        Ok(rows()
            .iter()
            .filter(|(key, _)| key.starts_with("dropall_"))
            .filter(|(key, _)| after.is_none_or(|after| key.as_str() > after.as_str()))
            .take(limit.get())
            .map(|(key, identity)| Shop(key.clone(), identity.clone()))
            .collect())
    }

    async fn store_database_identity(
        &self,
        key: &TenantKey,
        expected: Option<&str>,
        identity: Option<String>,
    ) -> laravel::Result<IdentityWrite> {
        Shops.store_database_identity(key, expected, identity).await
    }
}

fn drop_all_app() -> Application {
    let url = url_or_unreachable();
    support::database_builder_on(&url, &with_database_name(&url, &central_all()), |_| {})
        .with_services(|app| {
            app.instance(Tenants::new(Few));
            app.instance(TenantMigrations::new());
        })
        .create()
}

/// `tenants:drop-databases`: every tenant's database goes, except a skipped one's, and the rows
/// stay.
#[laravel::test(app = drop_all_app)]
async fn every_tenants_database_is_dropped(app: Application) {
    let Some(url) = support::database_url("every_tenants_database_is_dropped") else {
        return;
    };
    let keys = ["a", "b", "c"].map(|name| process_key(&format!("dropall_{name}")));
    with_database(&url, &central_all(), async {
        let tenants = laravel::resolve::<Tenants>().await.unwrap();
        for key in &keys {
            provision(&tenants, key).await;
        }
        app.command("tenants:drop-databases")
            .await
            .assert_failed()
            .assert_output_contains(&format!("{}: would be dropped", keys[0]));
        for key in &keys {
            assert!(exists(key).await);
        }
        app.command(&format!(
            "tenants:drop-databases --force --chunk=1 --skip-tenant={}",
            keys[1]
        ))
        .await
        .assert_successful();
        assert!(!exists(&keys[0]).await);
        assert!(exists(&keys[1]).await, "skipped");
        assert!(!exists(&keys[2]).await);
        assert!(rows().contains_key(&keys[0]), "its row stays");
        app.command("tenants:drop-databases --force")
            .await
            .assert_successful()
            .assert_error_output_contains("Dropped 1 databases, 0 failed.");
        assert!(!exists(&keys[1]).await);
    })
    .await;
}
