//! A tenant that names its own database (`Tenant::database_name`): it's provisioned, served,
//! migrated, listed and dropped under that name, and nothing else ever is. On the driver
//! `TENANCY_TEST_DRIVER` selects.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::large_futures,
    missing_docs
)]

mod support;

use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};

use laravel::Application;
use laravel::testing::MakesConsoleRequests as _;
use laravel_rust_tenancy::database::TenantDatabaseManager as _;
use laravel_rust_tenancy::migrations::TenantMigrations;
use laravel_rust_tenancy::resolvers::{IdentityWrite, TenantFinder};
use laravel_rust_tenancy::{StoredIdentity, TenancyError, Tenant, TenantKey, Tenants, tenancy};

use support::{PREFIX, url_or_unreachable, with_cleanup};

/// Each tenant's row: the name of its database, and its identity.
#[derive(Clone, Debug, Default)]
struct Row {
    database: Option<String>,
    identity: Option<String>,
    untracked: bool,
}

static ROWS: LazyLock<Mutex<BTreeMap<String, Row>>> = LazyLock::new(Mutex::default);

fn rows() -> MutexGuard<'static, BTreeMap<String, Row>> {
    ROWS.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone, Debug)]
struct Shop {
    key: String,
    row: Row,
}

impl Tenant for Shop {
    fn tenant_key(&self) -> String {
        self.key.clone()
    }

    fn database_name(&self) -> Option<String> {
        self.row.database.clone()
    }

    fn database_identity(&self) -> StoredIdentity {
        if self.row.untracked {
            return StoredIdentity::Untracked;
        }
        StoredIdentity::from_column(self.row.identity.clone())
    }
}

fn load(key: &str) -> Shop {
    Shop {
        key: key.to_owned(),
        row: rows()[key].clone(),
    }
}

fn add(key: &str, database: Option<String>) {
    let row = Row {
        database,
        ..Row::default()
    };
    rows().insert(key.to_owned(), row);
}

struct Shops;

impl TenantFinder for Shops {
    type Tenant = Shop;

    async fn find(&self, key: &TenantKey) -> laravel::Result<Option<Shop>> {
        let row = rows().get(key.as_str()).cloned();
        Ok(row.map(|row| Shop {
            key: key.to_string(),
            row,
        }))
    }

    async fn chunk(
        &self,
        after: Option<&TenantKey>,
        limit: NonZeroUsize,
    ) -> laravel::Result<Vec<Shop>> {
        Ok(rows()
            .iter()
            .filter(|(key, _)| after.is_none_or(|after| key.as_str() > after.as_str()))
            .take(limit.get())
            .map(|(key, row)| Shop {
                key: key.clone(),
                row: row.clone(),
            })
            .collect())
    }

    async fn store_database_identity(
        &self,
        key: &TenantKey,
        expected: Option<&str>,
        identity: Option<String>,
    ) -> laravel::Result<IdentityWrite> {
        Ok(match rows().get_mut(key.as_str()) {
            Some(row) if row.identity.as_deref() == expected => {
                row.identity = identity;
                IdentityWrite::Written
            }
            _ => IdentityWrite::Conflict,
        })
    }
}

fn app() -> Application {
    support::database_builder(&url_or_unreachable(), |_| {})
        .with_services(|app| {
            app.instance(Tenants::new(Shops));
            app.instance(TenantMigrations::new());
        })
        .create()
}

async fn tenants() -> laravel::container::Inject<Tenants> {
    laravel::resolve::<Tenants>().await.unwrap()
}

async fn entered(shop: &Shop) -> laravel::Result<String> {
    Box::pin(tenancy::run(shop, async {
        support::current_database().await
    }))
    .await
}

fn refused_name(error: &laravel::Error, why: &str) -> bool {
    matches!(
        error.downcast_ref::<TenancyError>(),
        Some(TenancyError::TenantDatabaseName { reason, .. }) if reason.contains(why)
    )
}

#[laravel::test(app = app)]
async fn a_tenant_has_the_database_it_names_from_signup_to_removal(app: Application) {
    let Some(url) = support::database_url("database_names") else {
        return;
    };
    // `named` is a key too, so a default name can't be told from a chosen one by its shape.
    let (key, named) = (support::unique_key("nmshop"), support::unique_key("nmdb"));
    let name = format!("{PREFIX}{named}");
    add(&key, Some(name.clone()));
    with_cleanup(&url, &[key.clone(), named.clone()], async {
        tenants().await.provision(&load(&key)).await.unwrap();
        let (manager, _admin) = support::admin_manager(&url);
        assert!(manager.exists(&name).await.unwrap());
        assert!(!manager.exists(&format!("{PREFIX}{key}")).await.unwrap());
        assert!(entered(&load(&key)).await.unwrap().contains(&named));

        for command in [
            format!("tenants:migrate --tenant={key}"),
            format!("tenants:migrate-fresh --force --tenant={key}"),
        ] {
            app.command(&command).await.assert_successful();
        }
        assert!(entered(&load(&key)).await.unwrap().contains(&named));
        app.command(&format!("tenants:list --json --tenant={key}"))
            .await
            .assert_output_contains(&format!("\"database\":\"{name}\",\"database_exists\":true"));
        app.command(&format!("tenants:usage --json --tenant={key}"))
            .await
            .assert_output_contains(&format!("\"database\":\"{name}\""));

        // Its database isn't the orphan of a tenant with the key `named`.
        app.command("tenants:doctor")
            .await
            .assert_output_missing(&name);
        app.command(&format!(
            "tenants:drop-database --orphan --force --tenant={named}"
        ))
        .await
        .assert_failed();
        assert!(manager.exists(&name).await.unwrap());

        // A second row with the same name, and a tenant whose default name it is, get neither the
        // database nor a say in it.
        let twin = support::unique_key("nmtwin");
        add(&twin, Some(name.clone()));
        add(&named, None);
        for other in [&twin, &named] {
            assert!(entered(&load(other)).await.is_err());
            assert!(tenants().await.provision(&load(other)).await.is_err());
            assert!(tenants().await.deprovision(&load(other)).await.is_err());
        }
        assert!(entered(&load(&key)).await.unwrap().contains(&named));
        rows().remove(&twin);
        rows().remove(&named);

        tenants().await.deprovision(&load(&key)).await.unwrap();
        assert!(!manager.exists(&name).await.unwrap());
    })
    .await;
    rows().remove(&key);
}

#[laravel::test(app = app)]
async fn a_name_that_could_be_anything_else_is_refused(_app: Application) {
    if support::database_url("refused_names").is_none() {
        return;
    }
    let shop = |database: &str, untracked| Shop {
        key: "nmbad".into(),
        row: Row {
            database: Some(database.into()),
            identity: None,
            untracked,
        },
    };
    for (name, why) in [
        ("postgres", "doesn't start with"),
        (PREFIX, "after the prefix"),
        ("tenancy_test_Upper", "after the prefix"),
        ("tenancy_test_a\"b", "after the prefix"),
        ("tenancy_test_a.b", "after the prefix"),
    ] {
        let error = entered(&shop(name, false)).await.unwrap_err();
        assert!(refused_name(&error, why), "{name}: {error:?}");
        let error = tenants()
            .await
            .provision(&shop(name, false))
            .await
            .unwrap_err();
        assert!(refused_name(&error, why), "{name}: {error:?}");
    }
    let error = entered(&shop("tenancy_test_fine", true)).await.unwrap_err();
    assert!(
        refused_name(&error, "stores its database's identity"),
        "{error:?}"
    );
}
