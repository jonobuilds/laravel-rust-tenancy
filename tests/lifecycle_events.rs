//! Lifecycle events: dispatched centrally after the operation finishes, a failing listener never
//! undoes it, and `lifecycle::as_tenant` enters the tenant's scope only for the database the
//! event was about. On the driver `TENANCY_TEST_DRIVER` selects.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::large_futures,
    clippy::too_many_lines,
    missing_docs
)]

mod support;

use std::num::NonZeroUsize;
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};

use laravel::Application;
use laravel::event::Event;
use laravel::testing::MakesConsoleRequests as _;
use laravel_rust_tenancy::database::{AnyDatabaseManager, TenantDatabaseManager as _};
use laravel_rust_tenancy::lifecycle::{
    self, TenantDeprovisioned, TenantMaintenanceEnded, TenantMaintenanceStarted, TenantProvisioned,
};
use laravel_rust_tenancy::maintenance::{self, Maintenance};
use laravel_rust_tenancy::migrations::TenantMigrations;
use laravel_rust_tenancy::provisioning::IfReady;
use laravel_rust_tenancy::resolvers::IdentityWrite;
use laravel_rust_tenancy::{StoredIdentity, TenancyError, Tenant, TenantKey, Tenants, tenancy};
use support::{database_url, process_key, url_or_unreachable};

/// A tenant whose identity is tracked in `ROWS`.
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

type Rows = std::collections::BTreeMap<String, Option<String>>;

static ROWS: LazyLock<Mutex<Rows>> = LazyLock::new(Mutex::default);

fn rows() -> MutexGuard<'static, Rows> {
    ROWS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The identity `key`'s row stores, without holding the lock.
fn stored(key: &str) -> Option<String> {
    rows().get(key).cloned().flatten()
}

struct Shops;

impl laravel_rust_tenancy::resolvers::TenantFinder for Shops {
    type Tenant = Shop;

    async fn find(&self, key: &TenantKey) -> laravel::Result<Option<Shop>> {
        Ok(rows().get(key.as_str()).cloned().map(|identity| Shop {
            key: key.to_string(),
            identity,
        }))
    }

    async fn chunk(
        &self,
        after: Option<&TenantKey>,
        limit: NonZeroUsize,
    ) -> laravel::Result<Vec<Shop>> {
        let rows = rows().clone();
        Ok(rows
            .into_iter()
            .filter(|(key, _)| after.is_none_or(|after| key.as_str() > after.as_str()))
            .take(limit.get())
            .map(|(key, identity)| Shop { key, identity })
            .collect())
    }

    async fn store_database_identity(
        &self,
        key: &TenantKey,
        expected: Option<&str>,
        identity: Option<String>,
    ) -> laravel::Result<IdentityWrite> {
        let mut rows = rows();
        Ok(match rows.get_mut(key.as_str()) {
            Some(row) if row.as_deref() == expected => {
                *row = identity;
                IdentityWrite::Written
            }
            _ => IdentityWrite::Conflict,
        })
    }
}

/// What a listener saw: the event, its tenant, and the scope it ran in (`central` or a key).
static HEARD: LazyLock<Mutex<Vec<(String, String, String)>>> = LazyLock::new(Mutex::default);

/// `TenantProvisioned` events, kept to replay `as_tenant` later.
static PROVISIONED: LazyLock<Mutex<Vec<TenantProvisioned>>> = LazyLock::new(Mutex::default);

/// Databases a listener reached through `as_tenant`, by tenant.
static REACHED: LazyLock<Mutex<Vec<(String, String)>>> = LazyLock::new(Mutex::default);

fn hear(event: &str, tenant: &str) {
    let scope = tenancy::current_key().unwrap_or_else(|| "central".into());
    HEARD
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push((event.into(), tenant.into(), scope));
}

fn heard(tenant: &str) -> Vec<(String, String)> {
    HEARD
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .filter(|(_, key, _)| key == tenant)
        .map(|(event, _, scope)| (event.clone(), scope.clone()))
        .collect()
}

/// Keys starting with `lefail` have listeners that fail.
fn fails(tenant: &str) -> laravel::Result<()> {
    if tenant.starts_with("lefail_") {
        Err(laravel::Error::msg("the listener failed"))
    } else {
        Ok(())
    }
}

fn app() -> Application {
    support::database_builder(&url_or_unreachable(), |_| {})
        .with_events(|events, _config| {
            events.listen(async |event: Event<TenantProvisioned>| {
                hear("provisioned", &event.tenant);
                PROVISIONED
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push((*event).clone());
                fails(&event.tenant)?;
                if event.tenant.starts_with("lescope_") {
                    let tenant = event.tenant.clone();
                    lifecycle::as_tenant(&*event, async move {
                        let database = support::current_database().await;
                        REACHED
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .push((tenant, database));
                        Ok(())
                    })
                    .await?;
                }
                Ok::<_, laravel::Error>(())
            });
            events.listen(async |event: Event<TenantDeprovisioned>| {
                hear(
                    if event.dropped {
                        "deprovisioned"
                    } else {
                        "deprovisioned-none"
                    },
                    &event.tenant,
                );
                fails(&event.tenant)
            });
            events.listen(async |event: Event<TenantMaintenanceStarted>| {
                hear(
                    &format!("down:{}", event.message.clone().unwrap_or_default()),
                    &event.tenant,
                );
                fails(&event.tenant)
            });
            events.listen(async |event: Event<TenantMaintenanceEnded>| {
                hear("up", &event.tenant);
                fails(&event.tenant)
            });
        })
        .with_services(|app| {
            app.instance(Tenants::new(Shops));
            app.instance(TenantMigrations::new());
        })
        .create()
}

async fn tenants() -> laravel::container::Inject<Tenants> {
    laravel::resolve::<Tenants>().await.unwrap()
}

fn central(events: &[&str]) -> Vec<(String, String)> {
    events
        .iter()
        .map(|event| ((*event).to_owned(), "central".to_owned()))
        .collect()
}

/// Provisioned once when the tenant becomes ready, never for a ready tenant; deprovisioned once;
/// every listener runs centrally, even when the operation ran inside a tenant's scope.
#[laravel::test(app = app)]
async fn events_fire_once_and_centrally(app: Application) {
    let Some(url) = database_url("events_fire_once_and_centrally") else {
        return;
    };
    let key = process_key("leonce");
    rows().insert(key.clone(), None);
    support::with_cleanup(&url, std::slice::from_ref(&key), async {
        let shop = Shop {
            key: key.clone(),
            identity: None,
        };
        let report = tenants().await.provision(&shop).await.unwrap();
        let provisioned = PROVISIONED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|event| event.tenant == key)
            .cloned()
            .expect("TenantProvisioned");
        assert!(provisioned.created);
        assert_eq!(provisioned.database, report.database);
        assert_eq!(provisioned.identity, report.identity);
        assert_eq!(provisioned.identity, rows()[&key], "the stored identity");

        // Already ready: migrating again is not provisioning.
        let entry = tenants()
            .await
            .find(&TenantKey::parse(&key).unwrap())
            .await
            .unwrap()
            .unwrap();
        tenants()
            .await
            .resume_provisioning_entry(&entry, IfReady::Migrate)
            .await
            .unwrap();
        app.command(&format!("tenants:migrate --tenant={key}"))
            .await
            .assert_successful();

        // Dispatched from inside the tenant's scope: still central.
        let inside = entry.clone();
        entry
            .run(async move {
                maintenance::down(&inside, Maintenance::new().message("upgrading")).await?;
                assert!(maintenance::up(&inside).await?);
                // Not down: no event.
                assert!(!maintenance::up(&inside).await?);
                Ok(())
            })
            .await
            .unwrap();

        let entry = tenants()
            .await
            .find(&TenantKey::parse(&key).unwrap())
            .await
            .unwrap()
            .unwrap();
        let shop = Shop {
            key: key.clone(),
            identity: match entry.database_identity() {
                StoredIdentity::Stored(identity) => Some(identity.clone()),
                _ => None,
            },
        };
        tenants().await.deprovision(&shop).await.unwrap();
        assert_eq!(
            heard(&key),
            central(&["provisioned", "down:upgrading", "up", "deprovisioned"])
        );
    })
    .await;
    rows().remove(&key);
}

/// A failing listener is reported, and the operation still completes and returns `Ok`: the
/// tenant is ready after provisioning, down after `down`, and gone after deprovisioning.
#[laravel::test(app = app)]
async fn a_failing_listener_never_undoes_the_operation(app: Application) {
    let Some(url) = database_url("a_failing_listener_never_undoes_the_operation") else {
        return;
    };
    let key = process_key("lefail");
    rows().insert(key.clone(), None);
    support::with_cleanup(&url, std::slice::from_ref(&key), async {
        let shop = Shop {
            key: key.clone(),
            identity: None,
        };
        let report = tenants().await.provision(&shop).await.unwrap();
        assert!(report.ready);
        assert!(rows()[&key].is_some(), "the identity is stored");
        let entry = tenants()
            .await
            .find(&TenantKey::parse(&key).unwrap())
            .await
            .unwrap()
            .unwrap();
        // Ready and reachable, despite the listener.
        let inside = entry.clone();
        entry
            .run(async move {
                assert!(
                    support::current_database()
                        .await
                        .ends_with(inside.key().as_str())
                );
                Ok(())
            })
            .await
            .unwrap();

        app.command(&format!("tenants:down --tenant={key}"))
            .await
            .assert_successful();
        assert!(
            maintenance::status(&entry).await.unwrap().is_some(),
            "still down"
        );
        app.command(&format!("tenants:up --tenant={key}"))
            .await
            .assert_successful();

        let shop = Shop {
            key: key.clone(),
            identity: stored(&key),
        };
        let dropped = tenants().await.deprovision(&shop).await.unwrap();
        assert!(dropped.dropped);
        assert_eq!(rows()[&key], None, "the identity is cleared");
        let manager = AnyDatabaseManager::from_config().unwrap();
        assert!(
            !manager.exists(&dropped.database).await.unwrap(),
            "the database is gone"
        );
        assert_eq!(
            heard(&key),
            central(&["provisioned", "down:", "up", "deprovisioned"])
        );
    })
    .await;
    rows().remove(&key);
}

/// `as_tenant` runs the listener on the tenant's own database, and refuses an event about a
/// database the tenant no longer has, or a tenant that isn't there.
#[laravel::test(app = app)]
async fn listeners_opt_in_to_the_tenant_scope(app: Application) {
    let Some(url) = database_url("listeners_opt_in_to_the_tenant_scope") else {
        return;
    };
    let _ = &app;
    let key = process_key("lescope");
    rows().insert(key.clone(), None);
    support::with_cleanup(&url, std::slice::from_ref(&key), async {
        let shop = Shop {
            key: key.clone(),
            identity: None,
        };
        let report = tenants().await.provision(&shop).await.unwrap();
        let reached: Vec<_> = REACHED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|(tenant, _)| *tenant == key)
            .map(|(_, database)| database.clone())
            .collect();
        assert_eq!(reached.len(), 1);
        assert!(
            reached[0].contains(&report.database),
            "{} is not {}",
            reached[0],
            report.database
        );
        let first = PROVISIONED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|event| event.tenant == key)
            .cloned()
            .unwrap();

        // Deprovisioned: the old event's database is gone.
        let shop = Shop {
            key: key.clone(),
            identity: stored(&key),
        };
        tenants().await.deprovision(&shop).await.unwrap();
        let error = lifecycle::as_tenant(&first, async { Ok(()) })
            .await
            .unwrap_err();
        assert!(
            matches!(
                error.downcast_ref(),
                Some(TenancyError::IdentityConflict { .. })
            ),
            "{error:?}"
        );

        // Provisioned again under the same key: a new database, and the old event still can't
        // reach it.
        tenants()
            .await
            .provision(&Shop {
                key: key.clone(),
                identity: None,
            })
            .await
            .unwrap();
        let error = lifecycle::as_tenant(&first, async { Ok(()) })
            .await
            .unwrap_err();
        assert!(
            matches!(
                error.downcast_ref(),
                Some(TenancyError::IdentityConflict { .. })
            ),
            "{error:?}"
        );
        let shop = Shop {
            key: key.clone(),
            identity: stored(&key),
        };
        tenants().await.deprovision(&shop).await.unwrap();

        // The row is gone: not found.
        rows().remove(&key);
        let error = lifecycle::as_tenant(&first, async { Ok(()) })
            .await
            .unwrap_err();
        assert!(
            matches!(error.downcast_ref(), Some(TenancyError::TenantNotFound)),
            "{error:?}"
        );
    })
    .await;
    rows().remove(&key);
}
