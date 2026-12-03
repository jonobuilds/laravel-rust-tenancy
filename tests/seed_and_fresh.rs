//! `tenants:seed` and `tenants:migrate-fresh` (0.1.0-beta.4). On the driver
//! `TENANCY_TEST_DRIVER` selects.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::large_futures,
    clippy::too_many_lines,
    missing_docs
)]

mod support;

use laravel_rust_tenancy::resolvers::IdentityWrite;
use std::num::NonZeroUsize;

use laravel::Application;
use laravel::config::Env;
use laravel::db::AnyTransaction;
use laravel::testing::MakesConsoleRequests as _;
use laravel_rust_tenancy::migrations::TenantMigrations;
use laravel_rust_tenancy::seeders::TenantSeeders;
use laravel_rust_tenancy::{StoredIdentity, Tenant, TenantKey, Tenants, tenancy, tenant_migration};
use support::{PREFIX, database_url, execute, process_key, scalar, url_or_unreachable};

async fn create_notes(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query(support::q(
        "CREATE TABLE notes (id BIGINT PRIMARY KEY, body TEXT NOT NULL)",
    ))
    .statement()
    .await?;
    Ok(())
}

async fn welcome() -> laravel::Result<()> {
    support::query("INSERT INTO notes (id, body) VALUES (1, $1)")
        .bind(format!("welcome to {}", tenancy::require_key()?))
        .statement()
        .await?;
    Ok(())
}

async fn second() -> laravel::Result<()> {
    support::query("INSERT INTO notes (id, body) VALUES (2, 'second')")
        .statement()
        .await?;
    Ok(())
}

/// A tenant whose identity is tracked in `ROWS` when its key starts with `tracked`.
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
        if self.key.starts_with("tracked") {
            StoredIdentity::from_column(self.identity.clone())
        } else {
            StoredIdentity::Untracked
        }
    }
}

static ROWS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::BTreeMap<String, Option<String>>>,
> = std::sync::LazyLock::new(std::sync::Mutex::default);

fn rows() -> std::sync::MutexGuard<'static, std::collections::BTreeMap<String, Option<String>>> {
    ROWS.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

struct Shops;

impl laravel_rust_tenancy::resolvers::TenantFinder for Shops {
    type Tenant = Shop;

    async fn find(&self, key: &TenantKey) -> laravel::Result<Option<Shop>> {
        let identity = rows().get(key.as_str()).cloned();
        Ok(identity.map(|identity| Shop {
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
        // A compare-and-set under the map's lock, as the contract asks.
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

fn app_in(environment: &'static str) -> Application {
    support::database_builder(&url_or_unreachable(), |_| {})
        .replace_env(Env::from_iter([("APP_ENV", environment)]))
        .with_services(|app| {
            app.instance(Tenants::new(Shops));
            app.instance(TenantMigrations::new().add(
                "2026_12_03_000001_create_notes",
                tenant_migration!(create_notes),
            ));
            app.instance(
                TenantSeeders::new()
                    .add("welcome", welcome)
                    .add("second", second),
            );
        })
        .create()
}

fn testing_app() -> Application {
    app_in("testing")
}

fn production_app() -> Application {
    app_in("production")
}

async fn notes(key: &str) -> Vec<String> {
    let shop = Shops.find_shop(key).await;
    Box::pin(tenancy::run(&shop, async {
        support::query("SELECT body FROM notes ORDER BY id")
            .select()
            .await
            .unwrap()
            .iter()
            .map(|row| row.try_get::<String>("body").unwrap())
            .collect::<Vec<_>>()
    }))
    .await
    .unwrap()
}

impl Shops {
    async fn find_shop(&self, key: &str) -> Shop {
        use laravel_rust_tenancy::resolvers::TenantFinder as _;
        self.find(&TenantKey::parse(key).unwrap())
            .await
            .unwrap()
            .unwrap()
    }
}

#[laravel::test(app = testing_app)]
async fn seed_and_migrate_fresh(app: Application) {
    let Some(url) = database_url("seed_and_migrate_fresh") else {
        return;
    };
    let (a, b) = (process_key("sfa"), process_key("sfb"));
    rows().insert(a.clone(), None);
    rows().insert(b.clone(), None);
    support::with_cleanup(&url, &[a.clone(), b.clone()], async {
        // By key: the other tests in this file share `ROWS`, so "every tenant" includes theirs.
        for key in [&a, &b] {
            app.command(&format!("tenants:create-database --migrate --tenant={key}"))
                .await
                .assert_successful();
        }

        // Seeding: every seeder in each tenant, or one.
        app.command(&format!("tenants:seed --tenant={a} --seeder=welcome"))
            .await
            .assert_successful()
            .assert_output_contains("seeded welcome");
        assert_eq!(notes(&a).await, [format!("welcome to {a}")]);
        app.command("tenants:seed --seeder=nope")
            .await
            .assert_exit_code(1);
        app.command(&format!("tenants:seed --tenant={b}"))
            .await
            .assert_successful();
        assert_eq!(
            notes(&b).await,
            [format!("welcome to {b}"), "second".to_owned()]
        );

        // migrate-fresh: refused without --force, and nothing changes.
        app.command(&format!("tenants:migrate-fresh --tenant={a}"))
            .await
            .assert_exit_code(1);
        assert_eq!(notes(&a).await, [format!("welcome to {a}")]);

        // With it: the data is gone, the migrations ran again, and --seed seeds.
        app.command(&format!("tenants:migrate-fresh --tenant={a} --force"))
            .await
            .assert_successful()
            .assert_output_contains("migrated 2026_12_03_000001_create_notes");
        assert_eq!(notes(&a).await, Vec::<String>::new());
        app.command(&format!(
            "tenants:migrate-fresh --tenant={a} --force --seed"
        ))
        .await
        .assert_successful();
        assert_eq!(
            notes(&a).await,
            [format!("welcome to {a}"), "second".to_owned()]
        );
        assert_eq!(notes(&b).await.len(), 2, "another tenant was touched");
    })
    .await;
    rows().remove(&a);
    rows().remove(&b);
}

/// A tracked tenant's database is wiped only if it's its own, and gets a new identity.
#[laravel::test(app = testing_app)]
async fn migrate_fresh_refuses_an_orphan_and_renews_the_identity(app: Application) {
    let Some(url) = database_url("migrate_fresh_refuses_an_orphan_and_renews_the_identity") else {
        return;
    };
    let key = process_key("trackedfresh");
    rows().insert(key.clone(), None);
    support::with_cleanup(&url, std::slice::from_ref(&key), async {
        app.command(&format!("tenants:create-database --migrate --tenant={key}"))
            .await
            .assert_successful();
        let first = rows()[&key].clone();
        assert!(first.is_some());
        app.command(&format!("tenants:seed --tenant={key} --seeder=welcome"))
            .await
            .assert_successful();

        app.command(&format!("tenants:migrate-fresh --tenant={key} --force"))
            .await
            .assert_successful();
        let second = rows()[&key].clone();
        assert!(second.is_some());
        assert_ne!(first, second, "a new database, a new identity");
        assert_eq!(notes(&key).await, Vec::<String>::new());

        // The row loses its identity (a new tenant took the key): the database isn't its own.
        rows().insert(key.clone(), None);
        app.command(&format!("tenants:seed --tenant={key} --seeder=welcome"))
            .await
            .assert_exit_code(1);
        app.command(&format!("tenants:migrate-fresh --tenant={key} --force"))
            .await
            .assert_exit_code(1)
            .assert_error_output_contains("no database identity recorded");
        rows().insert(key.clone(), second);
        assert_eq!(
            notes(&key).await,
            Vec::<String>::new(),
            "the database is still there"
        );
    })
    .await;
    rows().remove(&key);
}

fn central_key() -> String {
    process_key("sfcentral")
}

/// An app whose central connection is the prefixed database of `central_key()`.
fn prefixed_central_app() -> Application {
    let url = url_or_unreachable();
    let central = support::with_database_name(&url, &format!("{PREFIX}{}", central_key()));
    support::database_builder_on(&url, &central, |_| {})
        .replace_env(Env::from_iter([("APP_ENV", "testing")]))
        .with_services(|app| {
            app.instance(Tenants::new(Shops));
        })
        .create()
}

/// The central database is never wiped, even for a tenant whose key names it.
#[laravel::test(app = prefixed_central_app)]
async fn migrate_fresh_refuses_the_central_database(app: Application) {
    let Some(url) = database_url("migrate_fresh_refuses_the_central_database") else {
        return;
    };
    let key = central_key();
    let database = format!("{PREFIX}{key}");
    rows().insert(key.clone(), None);
    support::with_database(&url, &database, async {
        execute("CREATE TABLE keep (id BIGINT PRIMARY KEY)").await;
        app.command(&format!("tenants:migrate-fresh --tenant={key} --force"))
            .await
            .assert_exit_code(1)
            .assert_error_output_contains("central or template");
        assert_eq!(
            scalar(&support::table_exists_sql("keep")).await,
            "1",
            "the central database was touched"
        );
    })
    .await;
    rows().remove(&key);
}

#[laravel::test(app = production_app)]
async fn production_needs_explicit_flags(app: Application) {
    let Some(url) = database_url("production_needs_explicit_flags") else {
        return;
    };
    let key = process_key("sfprod");
    rows().insert(key.clone(), None);
    support::with_cleanup(&url, std::slice::from_ref(&key), async {
        app.command(&format!("tenants:create-database --migrate --tenant={key}"))
            .await
            .assert_successful();
        app.command(&format!("tenants:seed --tenant={key}"))
            .await
            .assert_exit_code(1);
        app.command(&format!("tenants:seed --tenant={key} --force"))
            .await
            .assert_successful();
        app.command(&format!("tenants:migrate-fresh --tenant={key} --force"))
            .await
            .assert_exit_code(1)
            .assert_error_output_contains("--production");
        assert_eq!(notes(&key).await.len(), 2);
        app.command(&format!(
            "tenants:migrate-fresh --tenant={key} --force --production"
        ))
        .await
        .assert_successful();
        assert_eq!(notes(&key).await, Vec::<String>::new());
    })
    .await;
    rows().remove(&key);
}

fn single_key() -> String {
    process_key("sfsingle")
}

fn single_app() -> Application {
    let url = url_or_unreachable();
    let shared = support::with_database_name(&url, &format!("{PREFIX}{}", single_key()));
    support::database_builder_on(&url, &shared, |config| {
        config.mode = laravel_rust_tenancy::Mode::SingleDatabase;
    })
    .replace_env(Env::from_iter([("APP_ENV", "testing")]))
    .with_services(|app| {
        app.instance(Tenants::new(Shops));
        app.instance(TenantSeeders::new().add("welcome", welcome));
    })
    .create()
}

/// Single-database mode: seeders run with the tenant in scope; migrate-fresh has no tenant
/// database to recreate and refuses.
#[laravel::test(app = single_app)]
async fn single_database_mode_seeds_and_refuses_fresh(app: Application) {
    let Some(url) = database_url("single_database_mode_seeds_and_refuses_fresh") else {
        return;
    };
    let key = process_key("sfone");
    rows().insert(key.clone(), None);
    support::with_database(&url, &format!("{PREFIX}{}", single_key()), async {
        execute("CREATE TABLE notes (id BIGINT PRIMARY KEY, body TEXT NOT NULL)").await;
        app.command(&format!("tenants:seed --tenant={key}"))
            .await
            .assert_successful();
        assert_eq!(
            scalar("SELECT body FROM notes WHERE id = 1").await,
            format!("welcome to {key}")
        );
        app.command(&format!("tenants:migrate-fresh --tenant={key} --force"))
            .await
            .assert_exit_code(1);
    })
    .await;
    rows().remove(&key);
}

/// R5-4: a tenant that is down stays down through `tenants:migrate-fresh`, with its message and
/// retry, in the new database's marker, which is what other processes read; and one that was up
/// stays up.
#[laravel::test(app = testing_app)]
async fn migrate_fresh_keeps_the_maintenance_state(app: Application) {
    let Some(url) = database_url("migrate_fresh_keeps_the_maintenance_state") else {
        return;
    };
    let (down, up) = (process_key("trackeddown"), process_key("trackedup"));
    rows().insert(down.clone(), None);
    rows().insert(up.clone(), None);
    support::with_cleanup(&url, &[down.clone(), up.clone()], async {
        for key in [&down, &up] {
            app.command(&format!("tenants:create-database --migrate --tenant={key}"))
                .await
                .assert_successful();
        }
        app.command(&format!(
            "tenants:down --tenant={down} --message=restoring --retry=120"
        ))
        .await
        .assert_successful();
        for key in [&down, &up] {
            app.command(&format!("tenants:migrate-fresh --tenant={key} --force"))
                .await
                .assert_successful();
        }
        let tenants = laravel::resolve::<Tenants>().await.unwrap();
        let status = |key: String| {
            let tenants = &tenants;
            async move {
                let entry = tenants
                    .find(&TenantKey::parse(&key).unwrap())
                    .await
                    .unwrap()
                    .unwrap();
                laravel_rust_tenancy::maintenance::status(&entry)
                    .await
                    .unwrap()
            }
        };
        let kept = status(down.clone()).await.expect("still down");
        assert_eq!(kept.message.as_deref(), Some("restoring"));
        assert_eq!(kept.retry_after, Some(120));
        assert_eq!(status(up.clone()).await, None);
    })
    .await;
    rows().remove(&down);
    rows().remove(&up);
}
