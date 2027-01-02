//! `migrate:fresh` with `migrate_fresh_drops_tenants`, on the driver `TENANCY_TEST_DRIVER` selects.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::large_futures,
    missing_docs
)]

mod support;

use std::sync::atomic::{AtomicBool, Ordering};

use laravel::Application;
use laravel::testing::MakesConsoleRequests as _;
use laravel_rust_tenancy::database::{AnyDatabaseManager, TenantDatabaseManager as _};
use laravel_rust_tenancy::migrations::TenantMigrations;
use laravel_rust_tenancy::resolvers::TenantFinder;
use laravel_rust_tenancy::{TenantKey, Tenants, pending, tenant_users};
use support::{CENTRAL, PREFIX, Team, process_key, url_or_unreachable, with_database};

const PENDING_PREFIX: &str = "tenancy_test_mfp_";

/// Whether the finder fails, as when the tenants' table isn't there.
static UNREADABLE: AtomicBool = AtomicBool::new(false);
/// Whether one tenant names the central database.
static REFUSED: AtomicBool = AtomicBool::new(false);

fn keys() -> [String; 2] {
    ["a", "b"].map(|name| process_key(&format!("t_mf{name}")))
}

fn central() -> String {
    format!("{PREFIX}t_{}", process_key("mfc"))
}

struct Teams;

impl TenantFinder for Teams {
    type Tenant = Team;

    async fn find(&self, key: &TenantKey) -> laravel::Result<Option<Team>> {
        Ok(Some(Team(key.to_string())))
    }

    async fn chunk(
        &self,
        after: Option<&TenantKey>,
        _limit: std::num::NonZeroUsize,
    ) -> laravel::Result<Vec<Team>> {
        if UNREADABLE.load(Ordering::SeqCst) {
            return Err(laravel::Error::msg("no such table"));
        }
        let mut keys = keys().to_vec();
        if REFUSED.load(Ordering::SeqCst) {
            keys.insert(0, process_key("mfc"));
        }
        Ok(if after.is_none() {
            keys.into_iter().map(Team).collect()
        } else {
            Vec::new()
        })
    }
}

fn app_with(drops_tenants: bool) -> Application {
    let url = url_or_unreachable();
    support::database_builder_on(
        &url,
        &support::with_database_name(&url, &central()),
        move |config| {
            config.migrate_fresh_drops_tenants = drops_tenants;
            config.pending_database_prefix = PENDING_PREFIX.into();
            config.pending_pool_size = 1;
            config.database_prefix = format!("{PREFIX}t_");
        },
    )
    .with_migrations(pending::migrations())
    .with_migrations(tenant_users::migrations())
    .with_services(|app| {
        app.instance(Tenants::new(Teams));
        app.instance(TenantMigrations::new());
    })
    .create()
}

fn app() -> Application {
    app_with(true)
}

fn unchanged_app() -> Application {
    app_with(false)
}

async fn databases() -> [bool; 2] {
    let manager = AnyDatabaseManager::from_config().unwrap();
    let [a, b] = keys().map(|key| format!("{PREFIX}t_{key}"));
    [
        manager.exists(&a).await.unwrap(),
        manager.exists(&b).await.unwrap(),
    ]
}

/// A row in a central table, which dropping the table loses.
async fn mark() {
    laravel::db::connection(CENTRAL)
        .unwrap()
        .query("CREATE TABLE marked (id INTEGER)")
        .statement()
        .await
        .unwrap();
}

async fn marked() -> bool {
    let central = laravel::db::connection(CENTRAL).unwrap();
    central.schema().has_table("marked").await.unwrap()
}

async fn pending_names() -> Vec<String> {
    let central = laravel::db::connection(CENTRAL).unwrap();
    let rows = central
        .query("SELECT name FROM tenant_pending_databases")
        .select()
        .await
        .unwrap();
    rows.iter()
        .map(|row| row.try_get("name").unwrap())
        .collect()
}

async fn provision() {
    let tenants = laravel::resolve::<Tenants>().await.unwrap();
    for key in keys() {
        tenants.provision(&Team(key)).await.unwrap();
    }
    assert_eq!(databases().await, [true, true]);
}

#[laravel::test(app = app)]
async fn migrate_fresh_drops_every_tenants_database_first(app: Application) {
    let Some(url) = support::database_url("migrate_fresh") else {
        return;
    };
    with_database(&url, &central(), async {
        // A new database: nothing to read tenants from, and nothing in the way.
        app.command("migrate:fresh")
            .await
            .assert_successful()
            .assert_error_output_contains("there are no tenants");
        provision().await;
        mark().await;
        app.command("tenants:pending-create 1")
            .await
            .assert_successful();
        assert_eq!(pending_names().await.len(), 1);

        // Nothing is dropped for a seeder that doesn't exist.
        app.command("migrate:fresh --seeder=nobody")
            .await
            .assert_failed();
        assert_eq!(databases().await, [true, true]);
        assert!(marked().await);

        // Another connection's tables have no tenants.
        app.command("migrate:fresh --database=nowhere")
            .await
            .assert_failed();
        assert_eq!(databases().await, [true, true]);

        // Tenants that can't be read, or one that can't be dropped: the central tables stay.
        UNREADABLE.store(true, Ordering::SeqCst);
        app.command("migrate:fresh")
            .await
            .assert_failed()
            .assert_error_output_contains("--keep-tenants");
        UNREADABLE.store(false, Ordering::SeqCst);
        assert_eq!(databases().await, [true, true]);
        assert!(marked().await);
        REFUSED.store(true, Ordering::SeqCst);
        app.command("migrate:fresh")
            .await
            .assert_failed()
            .assert_error_output_contains("1 databases weren't dropped");
        REFUSED.store(false, Ordering::SeqCst);
        assert_eq!(databases().await, [false, false]);
        assert!(marked().await);

        provision().await;
        app.command("migrate:fresh --keep-tenants")
            .await
            .assert_successful();
        assert_eq!(databases().await, [true, true]);
        assert!(!marked().await);

        mark().await;
        app.command("tenants:pending-create 1")
            .await
            .assert_successful();
        let made = pending_names().await;
        app.command("migrate:fresh").await.assert_successful();
        assert_eq!(databases().await, [false, false]);
        assert!(!marked().await);
        assert!(pending_names().await.is_empty(), "migrated again");
        let manager = AnyDatabaseManager::from_config().unwrap();
        assert_eq!(made.len(), 1);
        assert!(!manager.exists(&made[0]).await.unwrap());
    })
    .await;
}

/// Without the setting, the command is the framework's.
#[laravel::test(app = unchanged_app)]
async fn migrate_fresh_is_the_frameworks_unless_asked(app: Application) {
    app.command("migrate:fresh --help")
        .await
        .assert_output_missing("--keep-tenants");
}
