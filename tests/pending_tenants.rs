//! Pending tenant databases (`laravel_rust_tenancy::pending`), on real servers: made ahead of
//! time by `tenants:pending-create`, claimed by `Tenants::provision_from_pending`.
//!
//! The tests with per-tenant
//! roles need `TENANCY_TEST_ROLES_URL` (as `tests/review7.rs` does) and are skipped without it.
//! Tenant databases are named `tenancy_test_t_…` and pending ones `tenancy_test_p_…`, so neither
//! prefix starts with the other and both stay under the suite's `tenancy_test_` prefix.

#![allow(
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::large_futures,
    missing_docs
)]

mod support;

use std::io::Write as _;
use std::num::NonZeroUsize;
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use laravel::Application;
use laravel::config::database::ConnectionConfig;
use laravel::db::AssertSqlSafe;
use laravel::event::Event;
use laravel::testing::MakesConsoleRequests as _;
use laravel_rust_tenancy::database::TenantDatabaseManager as _;
use laravel_rust_tenancy::deletion::TenantDeletions;
use laravel_rust_tenancy::migrations::TenantMigrations;
use laravel_rust_tenancy::pending::PendingDatabaseDiscarded;
use laravel_rust_tenancy::provisioning::IfReady;
use laravel_rust_tenancy::{
    StoredIdentity, TenancyConfig, TenancyError, Tenant, TenantKey, Tenants, tenancy,
    tenant_migration,
};
use support::{PREFIX, TestDriver, database_builder_on, driver, process_key, with_database_name};

const ROLES_VAR: &str = "TENANCY_TEST_ROLES_URL";
const TENANT_PREFIX: &str = "tenancy_test_t_";
const PENDING_PREFIX: &str = "tenancy_test_p_";

/// One test at a time: they share the pool's prefix, and clean up everything under it.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The tenants the scheduled-deletion handler deleted.
static DELETED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Every `PendingDatabaseDiscarded` seen, as `database|reason`.
static DISCARDED: Mutex<Vec<String>> = Mutex::new(Vec::new());

// Tenants ---------------------------------------------------------------------------------------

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

static ROWS: LazyLock<Mutex<std::collections::BTreeMap<String, Option<String>>>> =
    LazyLock::new(Mutex::default);

fn rows() -> MutexGuard<'static, std::collections::BTreeMap<String, Option<String>>> {
    ROWS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn shop(key: &str) -> Shop {
    let identity = rows().entry(key.to_owned()).or_default().clone();
    Shop {
        key: key.to_owned(),
        identity,
    }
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
    ) -> laravel::Result<laravel_rust_tenancy::resolvers::IdentityWrite> {
        use laravel_rust_tenancy::resolvers::IdentityWrite;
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

// Tenant migrations -----------------------------------------------------------------------------

async fn create_notes(tx: &mut laravel::db::Transaction<'_>) -> laravel::Result<()> {
    tx.query(support::q(
        "CREATE TABLE notes (id BIGINT PRIMARY KEY, body TEXT NOT NULL)",
    ))
    .statement()
    .await?;
    // A claim on MySQL moves the tables: a foreign key between two of them goes along.
    tx.query(support::q(
        "CREATE TABLE comments (id BIGINT PRIMARY KEY, note_id BIGINT NOT NULL, \
         FOREIGN KEY (note_id) REFERENCES notes (id))",
    ))
    .statement()
    .await?;
    Ok(())
}

/// A view, which MySQL can't move to another database.
async fn make_view(tx: &mut laravel::db::Transaction<'_>) -> laravel::Result<()> {
    tx.query(support::q(
        "CREATE VIEW recent AS SELECT id FROM notes WHERE id > 10",
    ))
    .statement()
    .await?;
    Ok(())
}

/// Needs a tenant: fails outside a tenant scope, as a pending database's build is.
async fn needs_a_tenant(tx: &mut laravel::db::Transaction<'_>) -> laravel::Result<()> {
    let key = tenancy::require_key()?;
    tx.query(support::q("CREATE TABLE owner (key TEXT)"))
        .statement()
        .await?;
    let _ = key;
    Ok(())
}

/// An unpinned `SECURITY DEFINER` routine (PostgreSQL only).
async fn unpinned_definer(tx: &mut laravel::db::Transaction<'_>) -> laravel::Result<()> {
    tx.query(support::q(
        "CREATE FUNCTION bump() RETURNS void LANGUAGE plpgsql SECURITY DEFINER AS \
         $f$ BEGIN PERFORM 1; END $f$",
    ))
    .statement()
    .await?;
    Ok(())
}

/// Ignores its transaction and writes through the central connection.
async fn writes_centrally(_tx: &mut laravel::db::Transaction<'_>) -> laravel::Result<()> {
    laravel::db::connection(support::CENTRAL)?
        .query(support::q("CREATE TABLE tenancy_probe (id INT)"))
        .statement()
        .await?;
    Ok(())
}

// Applications ----------------------------------------------------------------------------------

/// The server for a test, or `None` (after saying why) to skip it. With `roles`, PostgreSQL's
/// `TENANCY_TEST_ROLES_URL`.
fn url_for(test: &str, roles: bool) -> Option<String> {
    match (driver(), roles) {
        (TestDriver::MySql | TestDriver::Sqlite, true) => None,
        (TestDriver::Postgres, true) => match std::env::var(ROLES_VAR) {
            Ok(url) if !url.is_empty() => Some(url),
            _ => {
                let _ = writeln!(std::io::stderr(), "SKIPPED {test}: set {ROLES_VAR}");
                None
            }
        },
        _ => support::database_url(test),
    }
}

fn central_for(label: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("pd{label}")))
}

/// What the tenant migrations are.
#[derive(Clone, Copy)]
enum Set {
    Notes,
    NeedsTenant,
    WritesCentrally,
    UnpinnedDefiner,
    View,
}

fn pool_app(label: &str, roles: bool, set: Set) -> Application {
    // Without the roles server the test skips; boot without roles, which would connect to it.
    let roles = roles && std::env::var(ROLES_VAR).is_ok_and(|url| !url.is_empty());
    let url = match (driver(), roles) {
        (TestDriver::Postgres, true) => std::env::var(ROLES_VAR)
            .ok()
            .filter(|url| !url.is_empty())
            .unwrap_or_else(support::unreachable_url),
        _ => support::url_or_unreachable(),
    };
    database_builder_on(
        &url,
        &with_database_name(&url, &central_for(label)),
        move |config: &mut TenancyConfig| {
            config.database_prefix = TENANT_PREFIX.into();
            config.pending_database_prefix = PENDING_PREFIX.into();
            config.pending_pool_size = 2;
            config.tenant_database_users = roles && driver() == TestDriver::Postgres;
            config.tenant_user_prefix = "tenancy_test_u".into();
            config.migration_lock_timeout = Duration::from_secs(10);
        },
    )
    .replace_env(laravel::config::Env::from_iter([
        ("APP_ENV", "testing"),
        (
            "APP_KEY",
            "base64:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=",
        ),
    ]))
    .with_migrations(laravel_rust_tenancy::tenant_users::migrations())
    .with_migrations(laravel_rust_tenancy::pending::migrations())
    .with_migrations(laravel_rust_tenancy::settings::migrations())
    .with_migrations(laravel_rust_tenancy::deletion::migrations())
    .with_events(|events, _config| {
        events.listen(async |event: Event<PendingDatabaseDiscarded>| {
            DISCARDED
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(format!("{}|{}", event.database, event.reason));
        });
    })
    .with_services(move |app| {
        app.instance(Tenants::new(Shops));
        app.instance(TenantDeletions::new(|key: TenantKey| async move {
            DELETED
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(key.to_string());
            rows().remove(key.as_str());
            Ok(())
        }));
        let migrations =
            TenantMigrations::new().add("2026_12_06_000001_notes", tenant_migration!(create_notes));
        app.instance(match set {
            Set::Notes => migrations,
            Set::NeedsTenant => {
                migrations.add("2026_12_06_000002_owner", tenant_migration!(needs_a_tenant))
            }
            Set::UnpinnedDefiner => migrations.add(
                "2026_12_06_000002_bump",
                tenant_migration!(unpinned_definer),
            ),
            Set::View => migrations.add("2026_12_06_000002_recent", tenant_migration!(make_view)),
            Set::WritesCentrally => migrations.add(
                "2026_12_06_000002_probe",
                tenant_migration!(writes_centrally),
            ),
        });
    })
    .create()
}

async fn tenants() -> laravel::container::Inject<Tenants> {
    laravel::resolve::<Tenants>().await.unwrap()
}

/// A connection to `database` as `url`'s user, outside every pool.
fn direct(url: &str, database: &str) -> laravel::db::Connection {
    let target = if driver() == TestDriver::Sqlite {
        format!(
            "sqlite://{}/{database}.sqlite",
            support::sqlite_dir().display()
        )
    } else {
        with_database_name(url, database)
    };
    laravel::db::manager()
        .connect(ConnectionConfig::new(target))
        .unwrap()
}

/// Every database under the pending prefix, as the server or the directory lists them.
async fn pending_on_server(url: &str) -> Vec<String> {
    let mut names: Vec<String> = if driver() == TestDriver::Sqlite {
        std::fs::read_dir(support::sqlite_dir())
            .unwrap()
            .filter_map(|entry| {
                let name = entry.ok()?.file_name().into_string().ok()?;
                name.strip_suffix(".sqlite").map(str::to_owned)
            })
            .filter(|name| name.starts_with(PENDING_PREFIX))
            .collect()
    } else {
        let (database, sql) = if driver() == TestDriver::MySql {
            (
                "information_schema",
                "SELECT SCHEMA_NAME AS name FROM information_schema.SCHEMATA \
                 WHERE SCHEMA_NAME LIKE 'tenancy\\_test\\_p\\_%'",
            )
        } else {
            (
                "postgres",
                "SELECT datname AS name FROM pg_database WHERE datname LIKE 'tenancy\\_test\\_p\\_%'",
            )
        };
        let admin = direct(url, database);
        let found = admin
            .query(support::q(sql))
            .select()
            .await
            .unwrap()
            .iter()
            .map(|row| row.try_get::<String>("name").unwrap())
            .collect();
        admin.close().await;
        found
    };
    names.sort();
    names
}

/// The pool's rows as `name|state`, oldest first.
async fn pool_rows() -> Vec<(String, String)> {
    laravel::db::connection(support::CENTRAL)
        .unwrap()
        .query(support::q(
            "SELECT name, state FROM tenant_pending_databases ORDER BY id",
        ))
        .select()
        .await
        .unwrap()
        .iter()
        .map(|row| {
            (
                row.try_get::<String>("name").unwrap(),
                row.try_get::<String>("state").unwrap(),
            )
        })
        .collect()
}

async fn run(app: &Application, command: &str) -> (u8, String) {
    let ran = app.command(command).await;
    (
        ran.exit_code(),
        format!("{}{}", ran.output(), ran.error_output()),
    )
}

/// A tenant's database name.
fn tenant_database(key: &str) -> String {
    format!("{TENANT_PREFIX}{key}")
}

/// Set up `label`'s central database, run `body`, then drop every pending database, the
/// tenants' databases (with their roles) and the central database, whatever `body` did.
async fn with_pool<Fut: Future<Output = ()>>(
    url: &str,
    label: &str,
    app: &Application,
    keys: &[String],
    body: impl FnOnce() -> Fut,
) {
    let _serial = SERIAL.lock().await;
    DISCARDED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clear();
    support::with_database(url, &central_for(label), async {
        app.command("migrate").await.assert_successful();
        let outcome = {
            use futures_util::FutureExt as _;
            std::panic::AssertUnwindSafe(Box::pin(body()))
                .catch_unwind()
                .await
        };
        for key in keys {
            let _ = tenants().await.deprovision(&shop(key)).await;
        }
        let (manager, admin) = support::admin_manager(url);
        for key in keys {
            let name = tenant_database(key);
            if manager.exists(&name).await.unwrap_or(false) {
                let _ = manager.drop(&name).await;
            }
        }
        for name in pending_on_server(url).await {
            let _ = manager.drop(&name).await;
        }
        if let Some(admin) = admin {
            admin.close().await;
        }
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    })
    .await;
}

fn discarded() -> Vec<String> {
    DISCARDED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

// Tests -----------------------------------------------------------------------------------------

fn claim_app() -> Application {
    pool_app("claim", false, Set::Notes)
}

fn claim_roles_app() -> Application {
    pool_app("claimroles", true, Set::Notes)
}

fn race_app() -> Application {
    pool_app("race", false, Set::Notes)
}

fn spoiled_app() -> Application {
    pool_app("spoiled", false, Set::Notes)
}

fn stale_app() -> Application {
    pool_app("stale", false, Set::Notes)
}

fn exists_app() -> Application {
    pool_app("exists", false, Set::Notes)
}

fn needs_app() -> Application {
    pool_app("needs", false, Set::NeedsTenant)
}

fn probe_app() -> Application {
    pool_app("probe", false, Set::WritesCentrally)
}

fn marker_app() -> Application {
    pool_app("marker", false, Set::Notes)
}

fn doctor_app() -> Application {
    pool_app("doctor", false, Set::Notes)
}

fn definer_app() -> Application {
    pool_app("definer", true, Set::UnpinnedDefiner)
}

fn view_app() -> Application {
    pool_app("view", false, Set::View)
}

/// With roles: `PUBLIC` can't connect to any of `made`, and no tenant has an account yet.
async fn assert_pool_closed(url: &str, made: &[String]) {
    let admin = direct(url, "postgres");
    for name in made {
        let connect = admin
            .query(AssertSqlSafe(format!(
                "SELECT has_database_privilege('public', '{name}', 'CONNECT')::text"
            )))
            .scalar::<String>()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(connect, "false", "PUBLIC may connect to {name}");
    }
    admin.close().await;
    let accounts = laravel::db::connection(support::CENTRAL)
        .unwrap()
        .query(support::q("SELECT COUNT(*) FROM tenant_database_users"))
        .scalar::<i64>()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(accounts, 0, "a pending database has no tenant roles");
}

/// With roles: `key` has a stored login role, and its queries run as it.
async fn assert_logs_in_as_its_role(key: &str) {
    let login = laravel::db::connection(support::CENTRAL)
        .unwrap()
        .query(support::q(
            "SELECT username FROM tenant_database_users WHERE tenant_key = $1",
        ))
        .bind(key)
        .scalar::<String>()
        .await
        .unwrap()
        .unwrap();
    assert!(login.starts_with("tenancy_test_u"), "{login}");
    let user = tenancy::run(&shop(key), async {
        support::query("SELECT current_user::text")
            .scalar::<String>()
            .await
    })
    .await
    .unwrap()
    .unwrap()
    .unwrap();
    assert_eq!(user, login, "the tenant's requests log in as its own role");
}

async fn claims_a_migrated_database(app: &Application, roles: bool, test: &str) {
    let Some(url) = url_for(test, roles) else {
        return;
    };
    let label = if roles { "claimroles" } else { "claim" };
    let keys: Vec<String> = ["tracked_a", "plain_b", "tracked_c"]
        .iter()
        .map(|key| support::unique_key(key))
        .collect();
    let (url, keys_ref) = (&url, &keys);
    with_pool(url, label, app, &keys, || async move {
        let (code, said) = run(app, "tenants:pending-create --fill").await;
        assert_eq!(code, 0, "{said}");
        let made = pending_on_server(url).await;
        assert_eq!(made.len(), 2, "{made:?}");
        if driver() == TestDriver::Sqlite {
            for name in &made {
                assert!(
                    support::sqlite_file_is_wal(name),
                    "{name} isn't in WAL mode"
                );
            }
        }
        let (_, listed) = run(app, "tenants:pending-list").await;
        assert!(listed.contains("2 available"), "{listed}");
        // A second top-up has nothing to do.
        let (code, said) = run(app, "tenants:pending-create --fill").await;
        assert_eq!(code, 0, "{said}");
        assert_eq!(pending_on_server(url).await.len(), 2);

        if roles {
            assert_pool_closed(url, &made).await;
        }

        // A tracked tenant: from the pool, migrated, ready, with a new identity stored.
        let tracked = shop(&keys_ref[0]);
        let report = tenants()
            .await
            .provision_from_pending(&tracked)
            .await
            .unwrap();
        assert!(report.from_pool, "{report}; discarded: {:?}", discarded());
        assert!(report.ready);
        assert!(report.to_string().contains("claimed a pending database"));
        let identity = report.identity.clone().unwrap();
        assert_eq!(
            rows().get(&keys_ref[0]).cloned().flatten(),
            Some(identity.clone())
        );
        assert!(!made.contains(&identity));
        assert_eq!(pending_on_server(url).await.len(), 1);
        let notes = tenancy::run(&shop(&keys_ref[0]), async {
            support::query("SELECT COUNT(*) FROM notes")
                .scalar::<i64>()
                .await
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(notes, Some(0));
        if roles {
            assert_logs_in_as_its_role(&keys_ref[0]).await;
        }

        // An untracked tenant takes the last one.
        let report = tenants()
            .await
            .provision_from_pending(&shop(&keys_ref[1]))
            .await
            .unwrap();
        assert!(report.from_pool);
        assert_eq!(pending_on_server(url).await, Vec::<String>::new());
        assert_eq!(pool_rows().await, Vec::<(String, String)>::new());

        // An empty pool falls back to ordinary provisioning.
        let report = tenants()
            .await
            .provision_from_pending(&shop(&keys_ref[2]))
            .await
            .unwrap();
        assert!(!report.from_pool, "{report}");
        assert!(report.ready);
        assert!(rows().get(&keys_ref[2]).cloned().flatten().is_some());

        // A tenant that has an identity isn't new.
        let error = tenants()
            .await
            .provision_from_pending(&shop(&keys_ref[0]))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("isn't new"), "{error}");
    })
    .await;
}

#[laravel::test(app = claim_app)]
async fn a_claimed_database_is_migrated_and_carries_a_new_identity(app: Application) {
    claims_a_migrated_database(
        &app,
        false,
        "a_claimed_database_is_migrated_and_carries_a_new_identity",
    )
    .await;
}

#[laravel::test(app = claim_roles_app)]
async fn with_roles_a_claim_makes_the_tenants_roles_and_closes_the_pool(app: Application) {
    claims_a_migrated_database(
        &app,
        true,
        "with_roles_a_claim_makes_the_tenants_roles_and_closes_the_pool",
    )
    .await;
}

#[laravel::test(app = race_app)]
async fn concurrent_claims_get_different_databases(app: Application) {
    let Some(url) = url_for("concurrent_claims_get_different_databases", false) else {
        return;
    };
    let keys: Vec<String> = (0..4).map(|_| support::unique_key("race")).collect();
    let (app, url, keys_ref) = (&app, &url, &keys);
    with_pool(url, "race", app, &keys, || async move {
        let (code, said) = run(app, "tenants:pending-create 3").await;
        assert_eq!(code, 0, "{said}");
        let all = tenants().await;
        let claims = futures_util::future::join_all(keys_ref.iter().map(|key| {
            let tenant = shop(key);
            let all = &all;
            async move { all.provision_from_pending(&tenant).await }
        }))
        .await;
        let mut from_pool = 0;
        for claim in claims {
            let report = claim.unwrap();
            assert!(report.ready);
            from_pool += usize::from(report.from_pool);
        }
        assert_eq!(from_pool, 3, "three pending databases, four tenants");
        assert_eq!(pending_on_server(url).await, Vec::<String>::new());
        assert_eq!(pool_rows().await, Vec::<(String, String)>::new());
        for key in keys_ref {
            let notes = tenancy::run(&shop(key), async {
                support::query("SELECT COUNT(*) FROM notes")
                    .scalar::<i64>()
                    .await
            })
            .await
            .unwrap()
            .unwrap();
            assert_eq!(notes, Some(0), "{key}");
        }
    })
    .await;
}

#[laravel::test(app = spoiled_app)]
async fn a_spoiled_candidate_is_dropped_with_an_event(app: Application) {
    let Some(url) = url_for("a_spoiled_candidate_is_dropped_with_an_event", false) else {
        return;
    };
    let keys = vec![support::unique_key("tracked_spoil")];
    let (app, url, keys_ref) = (&app, &url, &keys);
    with_pool(url, "spoiled", app, &keys, || async move {
        let (code, said) = run(app, "tenants:pending-create 1").await;
        assert_eq!(code, 0, "{said}");
        let name = pending_on_server(url).await.remove(0);
        let pending = direct(url, &name);
        pending
            .query(support::q(
                "UPDATE tenant_provisioning SET identity = 'someone else'",
            ))
            .statement()
            .await
            .unwrap();
        pending.close().await;

        let report = tenants()
            .await
            .provision_from_pending(&shop(&keys_ref[0]))
            .await
            .unwrap();
        assert!(!report.from_pool, "a spoiled candidate isn't claimed");
        assert!(report.ready);
        assert_eq!(
            pending_on_server(url).await,
            Vec::<String>::new(),
            "it's dropped"
        );
        assert_eq!(pool_rows().await, Vec::<(String, String)>::new());
        let seen = discarded();
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert!(seen[0].starts_with(&format!("{name}|spoiled")), "{seen:?}");
    })
    .await;
}

#[laravel::test(app = stale_app)]
async fn a_stale_candidate_is_dropped(app: Application) {
    let Some(url) = url_for("a_stale_candidate_is_dropped", false) else {
        return;
    };
    let keys = vec![support::unique_key("plain_stale")];
    let (app, url, keys_ref) = (&app, &url, &keys);
    with_pool(url, "stale", app, &keys, || async move {
        let (code, said) = run(app, "tenants:pending-create 1").await;
        assert_eq!(code, 0, "{said}");
        // As if it was built with a migration that has since been removed.
        laravel::db::connection(support::CENTRAL)
            .unwrap()
            .query(support::q(
                "UPDATE tenant_pending_databases SET migrations = 'a_removed_migration'",
            ))
            .statement()
            .await
            .unwrap();
        let (_, doctor) = run(app, "tenants:doctor").await;
        assert!(doctor.contains("stale"), "{doctor}");
        assert!(!doctor.contains("Orphaned database"), "{doctor}");

        let report = tenants()
            .await
            .provision_from_pending(&shop(&keys_ref[0]))
            .await
            .unwrap();
        assert!(!report.from_pool);
        assert_eq!(pending_on_server(url).await, Vec::<String>::new());
        let seen = discarded();
        assert!(seen.len() == 1 && seen[0].contains("|stale"), "{seen:?}");
    })
    .await;
}

#[laravel::test(app = exists_app)]
async fn an_existing_target_is_refused_and_never_adopted(app: Application) {
    let Some(url) = url_for("an_existing_target_is_refused_and_never_adopted", false) else {
        return;
    };
    let keys = vec![support::unique_key("tracked_exists")];
    let (app, url, keys_ref) = (&app, &url, &keys);
    with_pool(url, "exists", app, &keys, || async move {
        let (code, said) = run(app, "tenants:pending-create 1").await;
        assert_eq!(code, 0, "{said}");
        let (manager, admin) = support::admin_manager(url);
        manager
            .create(&tenant_database(&keys_ref[0]))
            .await
            .unwrap();
        if let Some(admin) = admin {
            admin.close().await;
        }

        let error = tenants()
            .await
            .provision_from_pending(&shop(&keys_ref[0]))
            .await
            .unwrap_err();
        assert!(
            matches!(
                error.downcast_ref::<TenancyError>(),
                Some(TenancyError::DatabaseExists { .. })
            ),
            "{error}"
        );
        assert_eq!(rows().get(&keys_ref[0]).cloned().flatten(), None);
        assert_eq!(
            pool_rows()
                .await
                .into_iter()
                .map(|(_, state)| state)
                .collect::<Vec<_>>(),
            ["available"],
            "the pool is untouched"
        );
    })
    .await;
}

#[laravel::test(app = needs_app)]
async fn a_migration_that_needs_a_tenant_refuses_the_pool(app: Application) {
    let Some(url) = url_for("a_migration_that_needs_a_tenant_refuses_the_pool", false) else {
        return;
    };
    let (app_ref, url_ref) = (&app, &url);
    with_pool(&url, "needs", &app, &[], || async move {
        let (code, said) = run(app_ref, "tenants:pending-create 1").await;
        assert_ne!(code, 0);
        assert!(said.contains("needs a tenant"), "{said}");
        assert_eq!(pending_on_server(url_ref).await, Vec::<String>::new());
        assert_eq!(pool_rows().await, Vec::<(String, String)>::new());
    })
    .await;
}

#[laravel::test(app = probe_app)]
async fn a_migration_cant_reach_another_connection_while_a_pending_database_is_built(
    app: Application,
) {
    let Some(url) = url_for(
        "a_migration_cant_reach_another_connection_while_a_pending_database_is_built",
        false,
    ) else {
        return;
    };
    let (app_ref, url_ref) = (&app, &url);
    with_pool(&url, "probe", &app, &[], || async move {
        let (code, said) = run(app_ref, "tenants:pending-create 1").await;
        assert_ne!(code, 0);
        assert!(
            said.contains("while a pending database was built"),
            "{said}"
        );
        assert!(!support::table_exists("tenancy_probe").await);
        assert_eq!(pending_on_server(url_ref).await, Vec::<String>::new());
        assert_eq!(pool_rows().await, Vec::<(String, String)>::new());
    })
    .await;
}

/// With roles, the checks a grant run makes first run on a pending database once it's migrated:
/// an unpinned `SECURITY DEFINER` routine refuses the pool.
#[laravel::test(app = definer_app)]
async fn with_roles_an_unpinned_definer_refuses_the_pool(app: Application) {
    let Some(url) = url_for("with_roles_an_unpinned_definer_refuses_the_pool", true) else {
        return;
    };
    let (app_ref, url_ref) = (&app, &url);
    with_pool(&url, "definer", &app, &[], || async move {
        let (code, said) = run(app_ref, "tenants:pending-create 1").await;
        assert_ne!(code, 0);
        assert!(
            said.contains("SECURITY DEFINER") && said.contains("bump()"),
            "{said}"
        );
        assert_eq!(pending_on_server(url_ref).await, Vec::<String>::new());
        assert_eq!(pool_rows().await, Vec::<(String, String)>::new());
    })
    .await;
}

/// A pending database renamed to a tenant's by hand, bypassing the claim, is never served and
/// never made ready.
#[laravel::test(app = marker_app)]
async fn a_pending_marker_is_never_ready(app: Application) {
    let Some(url) = url_for("a_pending_marker_is_never_ready", false) else {
        return;
    };
    let keys = vec![support::unique_key("plain_marker")];
    let (app, url, keys_ref) = (&app, &url, &keys);
    with_pool(url, "marker", app, &keys, || async move {
        let (code, said) = run(app, "tenants:pending-create 1").await;
        assert_eq!(code, 0, "{said}");
        let name = pending_on_server(url).await.remove(0);
        let target = tenant_database(&keys_ref[0]);
        if driver() == TestDriver::Sqlite {
            let dir = support::sqlite_dir();
            std::fs::rename(
                dir.join(format!("{name}.sqlite")),
                dir.join(format!("{target}.sqlite")),
            )
            .unwrap();
        } else if driver() == TestDriver::MySql {
            let (manager, _admin) = support::admin_manager(url);
            manager.create(&target).await.unwrap();
            move_tables(&name, &target).await;
            manager.drop(&name).await.unwrap();
        } else {
            let admin = direct(url, "postgres");
            admin
                .query(AssertSqlSafe(format!(
                    "ALTER DATABASE \"{name}\" RENAME TO \"{target}\""
                )))
                .statement()
                .await
                .unwrap();
            admin.close().await;
        }
        let key = &keys_ref[0];
        let _ = shop(key);

        let served = tenancy::run(&shop(key), async {
            support::query("SELECT COUNT(*) FROM notes")
                .scalar::<i64>()
                .await
        })
        .await;
        assert!(
            matches!(&served, Err(error) if error.to_string().contains("pending")
                || matches!(error.downcast_ref::<TenancyError>(), Some(TenancyError::TenantNotReady { .. }))),
            "{served:?}"
        );
        let (code, said) = run(app, &format!("tenants:migrate --tenant={key}")).await;
        assert_ne!(code, 0, "{said}");
        let (code, said) = run(app, &format!("tenants:mark-ready --tenant={key}")).await;
        assert_ne!(code, 0, "{said}");
        let resumed = tenants()
            .await
            .resume_provisioning(&shop(key), IfReady::Migrate)
            .await;
        assert!(resumed.is_err(), "{resumed:?}");
        let marker = direct(url, &target);
        let status = marker
            .query(support::q("SELECT status FROM tenant_provisioning"))
            .scalar::<String>()
            .await
            .unwrap()
            .unwrap();
        marker.close().await;
        assert_eq!(status, "pending");
    })
    .await;
}

#[laravel::test(app = doctor_app)]
async fn doctor_lists_the_pool_by_state_and_clear_empties_it(app: Application) {
    let Some(url) = url_for("doctor_lists_the_pool_by_state_and_clear_empties_it", false) else {
        return;
    };
    let (app_ref, url_ref) = (&app, &url);
    with_pool(&url, "doctor", &app, &[], || async move {
        let (code, said) = run(app_ref, "tenants:pending-create --fill").await;
        assert_eq!(code, 0, "{said}");
        let (_, doctor) = run(app_ref, "tenants:doctor").await;
        assert!(
            doctor.contains("Pending databases: 2 available"),
            "{doctor}"
        );
        assert!(!doctor.contains("Orphaned database"), "{doctor}");

        // A database under the pending prefix that no row records.
        let (manager, admin) = support::admin_manager(url_ref);
        let stray = format!("{PENDING_PREFIX}stray");
        if driver() == TestDriver::MySql {
            manager.create(&stray).await.unwrap();
        } else if let Some(admin) = admin {
            admin
                .query(AssertSqlSafe(format!("CREATE DATABASE \"{stray}\"")))
                .statement()
                .await
                .unwrap();
            admin.close().await;
        } else {
            std::fs::File::create(support::sqlite_dir().join(format!("{stray}.sqlite"))).unwrap();
        }
        let (_, doctor) = run(app_ref, "tenants:doctor").await;
        assert!(doctor.contains(&stray), "{doctor}");

        let (code, said) = run(app_ref, "tenants:pending-clear").await;
        assert_eq!(code, 0, "{said}");
        assert_eq!(pool_rows().await, Vec::<(String, String)>::new());
        assert_eq!(
            pending_on_server(url_ref).await,
            std::slice::from_ref(&stray)
        );
        // A pending database whose row was lost: unrecorded, and its marker says `pending`.
        let (code, said) = run(app_ref, "tenants:pending-create 1").await;
        assert_eq!(code, 0, "{said}");
        laravel::db::connection(support::CENTRAL)
            .unwrap()
            .query(support::q("DELETE FROM tenant_pending_databases"))
            .statement()
            .await
            .unwrap();
        assert_eq!(pending_on_server(url_ref).await.len(), 2);

        // `--unrecorded` drops it, and leaves the stray, which has only the prefix (R8-11).
        let (code, said) = run(app_ref, "tenants:pending-clear --unrecorded").await;
        assert_eq!(code, 1, "{said}");
        assert!(
            said.contains(&format!("{stray}: left as it is"))
                && said.contains("isn't a pending database"),
            "{said}"
        );
        assert_eq!(
            pending_on_server(url_ref).await,
            std::slice::from_ref(&stray)
        );
        let (manager, admin) = support::admin_manager(url_ref);
        manager.drop(&stray).await.unwrap();
        if let Some(admin) = admin {
            admin.close().await;
        }
        assert_eq!(pending_on_server(url_ref).await, Vec::<String>::new());
    })
    .await;
}

/// PostgreSQL and SQLite rename the database, view and all. MySQL moves tables, so a pool whose
/// databases hold a view is refused, and the database made for it is gone.
#[laravel::test(app = view_app)]
async fn a_view_refuses_the_pool_on_mysql_only(app: Application) {
    let Some(url) = url_for("a_view_refuses_the_pool_on_mysql_only", false) else {
        return;
    };
    let (app, url) = (&app, &url);
    with_pool(url, "view", app, &[], || async move {
        let (code, said) = run(app, "tenants:pending-create 1").await;
        let made = pending_on_server(url).await.len();
        if driver() == TestDriver::MySql {
            assert_ne!(code, 0);
            assert!(said.contains("can't move the view recent"), "{said}");
            assert_eq!(made, 0);
        } else {
            assert_eq!(code, 0, "{said}");
            assert_eq!(made, 1);
        }
    })
    .await;
}

fn stopped_app() -> Application {
    pool_app("stopped", false, Set::Notes)
}

/// Move every table of `from` to `to`, on MySQL.
async fn move_tables(from: &str, to: &str) {
    let moves: Vec<String> = support::query(&format!(
        "SELECT TABLE_NAME AS name FROM information_schema.TABLES WHERE TABLE_SCHEMA = '{from}'"
    ))
    .select()
    .await
    .unwrap()
    .iter()
    .map(|row| {
        let table = row.try_get::<String>("name").unwrap();
        format!("`{from}`.`{table}` TO `{to}`.`{table}`")
    })
    .collect();
    support::execute(&format!("RENAME TABLE {}", moves.join(", "))).await;
}

/// A MySQL claim killed part-way leaves one of its two databases empty. Clearing the pool drops
/// the empty one, whichever it is, and never one that holds tables under the tenant's name.
#[laravel::test(app = stopped_app)]
async fn a_mysql_claim_stopped_part_way_is_cleared(app: Application) {
    if driver() != TestDriver::MySql {
        return;
    }
    let Some(url) = url_for("a_mysql_claim_stopped_part_way_is_cleared", false) else {
        return;
    };
    let keys = vec![support::unique_key("before"), support::unique_key("after")];
    let (app, url, keys_ref) = (&app, &url, &keys);
    with_pool(url, "stopped", app, &keys, || async move {
        let (code, said) = run(app, "tenants:pending-create --fill").await;
        assert_eq!(code, 0, "{said}");
        let names: Vec<String> = pool_rows()
            .await
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        let (manager, _admin) = support::admin_manager(url);
        for (name, key) in names.iter().zip(keys_ref) {
            support::execute(&format!(
                "UPDATE tenant_pending_databases SET state = 'claiming', claimed_by = '{key}', \
                 claimed_at = '2020-01-01 00:00:00' WHERE name = '{name}'"
            ))
            .await;
            manager.create(&tenant_database(key)).await.unwrap();
        }
        // The second's tables had moved.
        let to = tenant_database(&keys_ref[1]);
        move_tables(&names[1], &to).await;

        let (code, said) = run(app, "tenants:pending-clear --stale=1").await;
        assert_eq!(code, 0, "{said}");
        assert!(said.contains("before its rename"), "{said}");
        assert!(said.contains("after its rename"), "{said}");
        assert_eq!(pending_on_server(url).await, Vec::<String>::new());
        assert!(
            !manager
                .exists(&tenant_database(&keys_ref[0]))
                .await
                .unwrap()
        );
        assert!(manager.exists(&to).await.unwrap());
    })
    .await;
}

fn cas_app() -> Application {
    pool_app("cas", false, Set::Notes)
}

fn cas_roles_app() -> Application {
    pool_app("casroles", true, Set::Notes)
}

/// V5-1 in the pool: a claim stores the tenant's identity by compare-and-set against what the
/// tenant was loaded with. When another run changed the row first, the claim takes nothing: the
/// candidate stays in the pool, no database is renamed, and with roles on no role or account is
/// made. A run loaded afresh then claims it, which also shows the tenant's lock was let go.
async fn a_claim_whose_row_changed_takes_nothing(app: &Application, roles: bool, test: &str) {
    let Some(url) = url_for(test, roles) else {
        return;
    };
    let label = if roles { "casroles" } else { "cas" };
    let keys = vec![support::unique_key("tracked_cas")];
    let (url, key) = (&url, &keys[0]);
    with_pool(url, label, app, &keys, || async move {
        let (code, said) = run(app, "tenants:pending-create 1").await;
        assert_eq!(code, 0, "{said}");

        let stale = shop(key);
        // Another run stored its identity meanwhile.
        rows().insert(key.clone(), Some("stored-by-another-run".to_owned()));
        let error = tenants()
            .await
            .provision_from_pending(&stale)
            .await
            .unwrap_err();
        assert!(
            matches!(
                error.downcast_ref::<TenancyError>(),
                Some(TenancyError::IdentityConflict { .. })
            ),
            "{error}"
        );
        assert_eq!(
            rows().get(key).cloned().flatten().as_deref(),
            Some("stored-by-another-run"),
            "the other run's identity is left alone"
        );
        assert_eq!(
            pool_rows()
                .await
                .into_iter()
                .map(|(_, state)| state)
                .collect::<Vec<_>>(),
            ["available"],
            "the candidate went back to the pool"
        );
        let (manager, admin) = support::admin_manager(url);
        assert!(
            !manager.exists(&tenant_database(key)).await.unwrap(),
            "nothing was renamed to the tenant's database"
        );
        if let Some(admin) = admin {
            admin.close().await;
        }
        if roles {
            let accounts = laravel::db::connection(support::CENTRAL)
                .unwrap()
                .query(support::q(
                    "SELECT COUNT(*) FROM tenant_database_users WHERE tenant_key = $1",
                ))
                .bind(key.as_str())
                .scalar::<i64>()
                .await
                .unwrap()
                .unwrap_or_default();
            assert_eq!(accounts, 0, "no account was made for the losing claim");
        }

        // Loaded again with what the row holds now, after the other run gave up.
        rows().insert(key.clone(), None);
        let report = tenants()
            .await
            .provision_from_pending(&shop(key))
            .await
            .unwrap();
        assert!(report.from_pool, "the candidate is claimed by the next run");
        if roles {
            assert_logs_in_as_its_role(key).await;
        }
    })
    .await;
}

#[laravel::test(app = cas_app)]
async fn a_claim_whose_row_changed_meanwhile_takes_nothing(app: Application) {
    a_claim_whose_row_changed_takes_nothing(
        &app,
        false,
        "a_claim_whose_row_changed_meanwhile_takes_nothing",
    )
    .await;
}

#[laravel::test(app = cas_roles_app)]
async fn with_roles_a_claim_whose_row_changed_makes_no_roles(app: Application) {
    a_claim_whose_row_changed_takes_nothing(
        &app,
        true,
        "with_roles_a_claim_whose_row_changed_makes_no_roles",
    )
    .await;
}

fn beta2_app() -> Application {
    pool_app("beta2", false, Set::Notes)
}

/// `command --json`: standard output is one JSON array.
async fn json_array(app: &Application, command: &str) -> Vec<serde_json::Value> {
    let ran = app.command(&format!("{command} --json")).await;
    ran.assert_successful();
    let listed: serde_json::Value = serde_json::from_str(ran.output())
        .unwrap_or_else(|error| panic!("not JSON ({error}): {:?}", ran.output()));
    listed.as_array().expect("a JSON array").clone()
}

/// What 0.2.0-beta.2 added, beside a full pool: `tenants:list` and `tenants:usage` list the
/// tenant made from a pending database and none of the pool's; its settings work; and scheduled
/// deletion drops its database and leaves every pending one, and the pool's rows, alone.
#[laravel::test(app = beta2_app)]
async fn list_usage_settings_and_scheduled_deletion_leave_the_pool_alone(app: Application) {
    let Some(url) = url_for(
        "list_usage_settings_and_scheduled_deletion_leave_the_pool_alone",
        false,
    ) else {
        return;
    };
    let key = support::unique_key("tracked_del");
    let keys = [key.clone()];
    let (url, key, app) = (&url, &key, &app);
    with_pool(url, "beta2", app, &keys, || async move {
        let (code, said) = run(app, "tenants:pending-create --fill").await;
        assert_eq!(code, 0, "{said}");
        let report = tenants()
            .await
            .provision_from_pending(&shop(key))
            .await
            .unwrap();
        assert!(report.from_pool, "{report}");
        // The pool full again: two pending databases beside the tenant's.
        let (code, said) = run(app, "tenants:pending-create --fill").await;
        assert_eq!(code, 0, "{said}");
        let pool = pending_on_server(url).await;
        assert_eq!(pool.len(), 2, "{pool:?}");
        let database = tenant_database(key);

        // Settings, for the tenant whose database was a pending one.
        let read = tenancy::run(&shop(key), async {
            laravel_rust_tenancy::settings::set("plan", "pro")
                .unwrap()
                .await
                .unwrap();
            laravel_rust_tenancy::settings::get::<String>("plan")
                .await
                .unwrap()
        })
        .await
        .unwrap();
        assert_eq!(read.as_deref(), Some("pro"));

        // The tenant, and nothing of the pool's. Other tests' tenants are in the directory too,
        // without databases; every database listed is a tenant's, none a pending one.
        let listed = json_array(app, "tenants:list").await;
        let measured = json_array(app, "tenants:usage").await;
        let mine = |found: &[serde_json::Value]| {
            found
                .iter()
                .find(|tenant| tenant["key"] == key.as_str())
                .cloned()
                .unwrap_or_else(|| panic!("{key} isn't listed: {found:?}"))
        };
        let tenant = mine(&listed);
        assert_eq!(tenant["database"], database.as_str());
        assert_eq!(tenant["database_exists"], true);
        let tenant = mine(&measured);
        assert_eq!(tenant["database"], database.as_str());
        assert!(
            tenant["database_bytes"]
                .as_u64()
                .is_some_and(|bytes| bytes > 0),
            "{tenant}"
        );
        assert_eq!(listed.len(), measured.len());
        for tenant in listed.iter().chain(&measured) {
            let name = tenant["database"].as_str().unwrap();
            assert!(
                name.starts_with(TENANT_PREFIX) && !name.starts_with(PENDING_PREFIX),
                "not a tenant's database: {tenant}"
            );
            assert!(!pool.iter().any(|pending| pending == name), "{tenant}");
        }

        // Scheduled deletion, due at once: the tenant's database goes, the pool stays.
        DELETED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        let (code, said) = run(app, &format!("tenants:schedule-deletion --tenant={key}")).await;
        assert_eq!(code, 0, "{said}");
        let (code, said) = run(app, "tenants:delete-due").await;
        assert_eq!(code, 0, "{said}");
        assert_eq!(
            *DELETED.lock().unwrap_or_else(PoisonError::into_inner),
            vec![key.clone()]
        );
        let (manager, admin) = support::admin_manager(url);
        assert!(
            !manager.exists(&database).await.unwrap(),
            "the tenant's database is left"
        );
        if let Some(admin) = admin {
            admin.close().await;
        }
        assert_eq!(pending_on_server(url).await, pool);
        let states: Vec<String> = pool_rows()
            .await
            .into_iter()
            .map(|(_, state)| state)
            .collect();
        assert_eq!(states, ["available", "available"]);
        assert_eq!(discarded(), Vec::<String>::new());
    })
    .await;
}
