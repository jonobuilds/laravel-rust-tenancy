//! A provisioning run that fails after creating the tenant's database leaves nothing open and
//! nothing that blocks the next run (0.2.0-beta.8). Demo step 0 on Neon found the opposite: role
//! creation failed, the error said "nothing was made", and the new database (its identity
//! stored, open to `PUBLIC`) stayed, so the next run refused it.
//!
//! Each test injects one failure, at the database, and checks what's left: the database, the
//! identity on the tenant's row, the tenant's accounts and credentials row, and `PUBLIC`'s
//! privileges. PostgreSQL tests with per-tenant roles need `TENANCY_TEST_ROLES_URL`, and those
//! that take `CREATEROLE` away or hold a session the admin can't end need
//! `TENANCY_TEST_POSTGRES_SUPERUSER_URL` (CI sets both). MySQL tests need the MySQL user CI
//! makes. Only `tenancy_test_` databases and `tenancy_test_u…` accounts are made.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::large_futures,
    clippy::too_many_lines,
    missing_docs
)]

mod support;

use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};

use laravel::Application;
use laravel::db::AssertSqlSafe;
use laravel::testing::MakesConsoleRequests as _;
use laravel_rust_tenancy::database::{AnyDatabaseManager, TenantDatabaseManager as _};
use laravel_rust_tenancy::migrations::TenantMigrations;
use laravel_rust_tenancy::resolvers::{IdentityWrite, TenantFinder};
use laravel_rust_tenancy::{StoredIdentity, Tenant, TenantKey, Tenants, tenant_migration};
use support::{PREFIX, TestDriver, database_builder_on, driver, process_key, with_database_name};

/// Per-tenant roles' name prefix: the sweep drops leftover `tenancy_test_u…` roles.
const ROLE_PREFIX: &str = "tenancy_test_u";
const ROLES_VAR: &str = "TENANCY_TEST_ROLES_URL";
const SUPERUSER_VAR: &str = "TENANCY_TEST_POSTGRES_SUPERUSER_URL";

/// One test at a time: some change the admin role's attributes, which the whole server sees.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

// The tenants: a key and the identity its row stores, as an application's table would. --------

static ROWS: LazyLock<Mutex<HashMap<String, Option<String>>>> = LazyLock::new(Mutex::default);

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

fn shop(key: &str) -> Shop {
    Shop {
        key: key.to_owned(),
        identity: rows().get(key).cloned().flatten(),
    }
}

struct Shops;

impl TenantFinder for Shops {
    type Tenant = Shop;

    async fn find(&self, key: &TenantKey) -> laravel::Result<Option<Shop>> {
        Ok(rows().get(key.as_str()).cloned().map(|identity| Shop {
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

// The tenant migrations, and the failure the next run's last one injects. ----------------------

/// What the last tenant migration does: [`PASS`], [`FAIL`], [`FAIL_HELD`] (fail with a session
/// the admin can't end left on the database), or [`DEFINER`] (make an unpinned SECURITY DEFINER
/// routine, which the grant run refuses).
static MIGRATION: AtomicU8 = AtomicU8::new(PASS);
const PASS: u8 = 0;
const FAIL: u8 = 1;
const FAIL_HELD: u8 = 2;
const DEFINER: u8 = 3;

/// The superuser's session [`FAIL_HELD`] leaves on the new database.
static HELD: tokio::sync::Mutex<Option<support::Raw>> = tokio::sync::Mutex::const_new(None);

async fn create_notes(tx: &mut laravel::db::Transaction<'_>) -> laravel::Result<()> {
    tx.query(support::q(
        "CREATE TABLE notes (id BIGINT PRIMARY KEY, body TEXT NOT NULL)",
    ))
    .statement()
    .await?;
    Ok(())
}

async fn last(tx: &mut laravel::db::Transaction<'_>) -> laravel::Result<()> {
    match MIGRATION.load(Ordering::SeqCst) {
        FAIL => Err(laravel::Error::msg("injected: the last migration fails")),
        FAIL_HELD => {
            let database = tx
                .query(support::q("SELECT current_database()::text"))
                .scalar::<String>()
                .await?
                .unwrap_or_default();
            let superuser = std::env::var(SUPERUSER_VAR).unwrap_or_default();
            let session = support::Raw::connect(&with_database_name(&superuser, &database))
                .await
                .map_err(laravel::Error::msg)?;
            *HELD.lock().await = Some(session);
            Err(laravel::Error::msg("injected: the last migration fails"))
        }
        DEFINER => {
            tx.query(support::q(
                "CREATE FUNCTION bump() RETURNS void LANGUAGE plpgsql SECURITY DEFINER AS \
                 $f$ BEGIN PERFORM 1; END $f$",
            ))
            .statement()
            .await?;
            Ok(())
        }
        _ => Ok(()),
    }
}

fn migrations() -> TenantMigrations {
    TenantMigrations::new()
        .add("2026_12_08_000001_notes", tenant_migration!(create_notes))
        .add("2026_12_08_000002_last", tenant_migration!(last))
}

// Applications. -----------------------------------------------------------------------------------

/// The server's URL for these tests: `TENANCY_TEST_ROLES_URL` on PostgreSQL (roles on), the
/// database URL on MySQL (users on). `None` skips.
fn server_url(test: &str) -> Option<String> {
    match driver() {
        TestDriver::Postgres => match std::env::var(ROLES_VAR) {
            Ok(url) if !url.is_empty() => Some(url),
            _ if std::env::var("CI").as_deref() == Ok("true") => {
                panic!("{ROLES_VAR} must be set when CI=true; `{test}` needs it")
            }
            _ => {
                eprintln!("SKIPPED {test}: set {ROLES_VAR}");
                None
            }
        },
        TestDriver::MySql => support::database_url(test),
        TestDriver::Sqlite => None,
    }
}

fn superuser_url(test: &str) -> Option<String> {
    match std::env::var(SUPERUSER_VAR) {
        Ok(url) if !url.is_empty() => Some(url),
        _ if std::env::var("CI").as_deref() == Ok("true") => {
            panic!("{SUPERUSER_VAR} must be set when CI=true; `{test}` needs it")
        }
        _ => {
            eprintln!("SKIPPED {test}: set {SUPERUSER_VAR}");
            None
        }
    }
}

fn central_for(label: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("fp_{label}")))
}

/// A database-per-tenant application with per-tenant accounts on, its central database
/// `central_for(label)`, tracked tenants ([`Shops`]), and [`migrations`].
fn app_for(label: &'static str, pool: usize, accounts: bool) -> Application {
    let url = match driver() {
        TestDriver::Postgres => std::env::var(ROLES_VAR).ok().filter(|url| !url.is_empty()),
        TestDriver::MySql => std::env::var(support::URL_VAR)
            .ok()
            .filter(|url| !url.is_empty()),
        TestDriver::Sqlite => None,
    };
    let on = url.is_some();
    let url = url.unwrap_or_else(support::unreachable_url);
    database_builder_on(
        &url,
        &with_database_name(&url, &central_for(label)),
        move |config| {
            config.tenant_database_users = on && accounts;
            config.tenant_user_prefix = ROLE_PREFIX.into();
            // MySQL refuses pending databases at boot.
            config.pending_pool_size = if driver() == TestDriver::MySql {
                0
            } else {
                pool
            };
            if pool > 0 && driver() != TestDriver::MySql {
                // Neither prefix may start with the other.
                config.database_prefix = format!("{PREFIX}t_");
                config.pending_database_prefix = format!("{PREFIX}p_");
            }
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
    .with_services(|app| {
        app.instance(Tenants::new(Shops));
        app.instance(migrations());
    })
    .create()
}

async fn tenants() -> laravel::container::Inject<Tenants> {
    laravel::resolve::<Tenants>().await.unwrap()
}

// What's left. ------------------------------------------------------------------------------------

/// One text value from the central connection, as the admin account.
async fn central_text(sql: &str) -> String {
    laravel::db::connection(support::CENTRAL)
        .unwrap()
        .query(AssertSqlSafe(sql.to_owned()))
        .scalar::<String>()
        .await
        .unwrap()
        .unwrap_or_default()
}

async fn central_run(sql: &str) {
    laravel::db::connection(support::CENTRAL)
        .unwrap()
        .query(AssertSqlSafe(sql.to_owned()))
        .unprepared()
        .await
        .unwrap();
}

fn tenant_database(key: &str) -> String {
    let config = laravel::config();
    support::database_name(config.section::<laravel_rust_tenancy::TenancyConfig>(), key)
}

async fn database_exists(name: &str) -> bool {
    AnyDatabaseManager::from_config()
        .unwrap()
        .exists(name)
        .await
        .unwrap()
}

/// The tenant's credentials rows (0 or 1).
async fn credentials_rows(key: &str) -> String {
    central_text(&format!(
        "SELECT CAST(COUNT(*) AS CHAR(8)) FROM tenant_database_users WHERE tenant_key = '{key}'"
    ))
    .await
    .trim()
    .to_owned()
}

/// PostgreSQL: whether `PUBLIC` holds any privilege on `database`.
async fn public_on(database: &str) -> bool {
    central_text(&format!(
        "SELECT CASE WHEN EXISTS (SELECT 1 FROM pg_database d, \
         aclexplode(coalesce(d.datacl, acldefault('d', d.datdba))) a \
         WHERE d.datname = '{database}' AND a.grantee = 0) THEN 'yes' ELSE 'no' END"
    ))
    .await
        == "yes"
}

/// PostgreSQL: the roles named like the tests' that exist, comma-separated.
async fn test_roles() -> String {
    central_text(&format!(
        "SELECT coalesce(string_agg(rolname, ',' ORDER BY rolname), '') FROM pg_roles \
         WHERE rolname LIKE '{ROLE_PREFIX}%'"
    ))
    .await
}

/// MySQL: the per-tenant accounts named like the tests' that exist.
async fn test_users() -> String {
    let admin = laravel::db::connection(support::CENTRAL).unwrap();
    let mut users: Vec<String> = support::leftover_mysql_users(&admin)
        .await
        .into_iter()
        .map(|(user, _)| user)
        .collect();
    users.sort();
    users.join(",")
}

/// The tests' roles (PostgreSQL) or users (MySQL) that exist now, the other empty.
async fn accounts() -> (String, String) {
    if driver() == TestDriver::Postgres {
        (test_roles().await, String::new())
    } else {
        (String::new(), test_users().await)
    }
}

/// A superuser connection on `url`'s server, for changing the admin role.
async fn superuser(url: &str) -> support::Raw {
    support::Raw::connect(url).await.unwrap()
}

async fn as_superuser(connection: &mut support::Raw, sql: String) {
    connection.run(sql).await.unwrap();
}

/// Run `body` with `key` in the tenants' table and its database cleaned up after.
async fn with_shop<Fut: Future<Output = ()>>(url: &str, key: &str, body: Fut) {
    rows().insert(key.to_owned(), None);
    support::with_cleanup(url, &[key.to_owned()], body).await;
    rows().remove(key);
}

/// Assert the run failed, and left nothing: no database, no identity, no accounts.
async fn assert_nothing_left(key: &str, failed: &laravel::Result<impl std::fmt::Debug>) {
    let error = failed
        .as_ref()
        .expect_err("the run should fail")
        .to_string();
    assert!(
        !database_exists(&tenant_database(key)).await,
        "the database stayed: {error}"
    );
    assert_eq!(rows()[key], None, "the identity stayed: {error}");
    assert_eq!(credentials_rows(key).await, "0", "{error}");
    assert!(
        error.contains("was dropped"),
        "the error doesn't say the database went: {error}"
    );
    assert!(
        !error.contains("nothing was made"),
        "the error claims nothing was made: {error}"
    );
}

// The tests. --------------------------------------------------------------------------------------

/// Role creation fails (the admin has lost `CREATEROLE`, standing in for Neon's refusal of a
/// verifier): the new database goes, with its identity, and the next run succeeds.
fn roles_app() -> Application {
    app_for("roles", 0, true)
}

#[laravel::test(app = roles_app)]
async fn when_role_creation_fails_the_database_goes(app: Application) {
    let test = "when_role_creation_fails_the_database_goes";
    if driver() != TestDriver::Postgres {
        return;
    }
    let (Some(url), Some(superuser_url)) = (server_url(test), superuser_url(test)) else {
        return;
    };
    let _serial = SERIAL.lock().await;
    support::with_database(&url, &central_for("roles"), async {
        app.command("migrate").await.assert_successful();
        let key = process_key("fprole");
        with_shop(&url, &key, async {
            let roles_before = test_roles().await;
            let admin = central_text("SELECT current_user::text").await;
            let mut root = superuser(&superuser_url).await;
            as_superuser(&mut root, format!("ALTER ROLE \"{admin}\" NOCREATEROLE")).await;
            let failed = tenants().await.provision(&shop(&key)).await;
            as_superuser(&mut root, format!("ALTER ROLE \"{admin}\" CREATEROLE")).await;

            assert_nothing_left(&key, &failed).await;
            let error = failed.unwrap_err().to_string();
            assert!(error.contains("no role was made or left"), "{error}");
            assert!(
                error.contains("permission denied to create role"),
                "{error}"
            );
            assert_eq!(test_roles().await, roles_before);

            // Nothing blocks the next run.
            tenants().await.provision(&shop(&key)).await.unwrap();
            assert!(rows()[&key].is_some());
            assert!(!public_on(&tenant_database(&key)).await);
        })
        .await;
    })
    .await;
}

/// The credentials row can't be stored (a trigger refuses it): the roles go (as before), and now
/// the database and its identity too. On PostgreSQL and MySQL.
fn store_app() -> Application {
    app_for("store", 0, true)
}

#[laravel::test(app = store_app)]
async fn when_the_credentials_cant_be_stored_the_database_goes(app: Application) {
    let Some(url) = server_url("when_the_credentials_cant_be_stored_the_database_goes") else {
        return;
    };
    let _serial = SERIAL.lock().await;
    support::with_database(&url, &central_for("store"), async {
        app.command("migrate").await.assert_successful();
        if driver() == TestDriver::Postgres {
            central_run(
                "CREATE FUNCTION tenancy_test_refuse() RETURNS trigger LANGUAGE plpgsql AS \
                 $f$ BEGIN RAISE EXCEPTION 'injected: the credentials row is refused'; END $f$",
            )
            .await;
            central_run(
                "CREATE TRIGGER tenancy_test_refuse BEFORE INSERT ON tenant_database_users \
                 FOR EACH ROW EXECUTE FUNCTION tenancy_test_refuse()",
            )
            .await;
        } else {
            central_run(
                "CREATE TRIGGER tenancy_test_refuse BEFORE INSERT ON tenant_database_users \
                 FOR EACH ROW SIGNAL SQLSTATE '45000' \
                 SET MESSAGE_TEXT = 'injected: the credentials row is refused'",
            )
            .await;
        }
        let key = process_key("fpstore");
        with_shop(&url, &key, async {
            let (roles_before, users_before) = accounts().await;
            let failed = tenants().await.provision(&shop(&key)).await;
            assert_nothing_left(&key, &failed).await;
            assert!(
                failed.unwrap_err().to_string().contains("injected"),
                "the cause is reported"
            );
            if driver() == TestDriver::Postgres {
                assert_eq!(test_roles().await, roles_before);
            } else {
                assert_eq!(test_users().await, users_before);
            }
        })
        .await;
    })
    .await;
}

/// A tenant migration fails, or (PostgreSQL) the grant run refuses what one made: the database,
/// identity, accounts and credentials all go. On PostgreSQL and MySQL.
fn migrate_app() -> Application {
    app_for("migrate", 0, true)
}

#[laravel::test(app = migrate_app)]
async fn when_a_migration_or_grant_fails_the_database_goes(app: Application) {
    let Some(url) = server_url("when_a_migration_or_grant_fails_the_database_goes") else {
        return;
    };
    let _serial = SERIAL.lock().await;
    support::with_database(&url, &central_for("migrate"), async {
        app.command("migrate").await.assert_successful();
        let mut modes = vec![FAIL];
        if driver() == TestDriver::Postgres {
            modes.push(DEFINER);
        }
        for mode in modes {
            let key = process_key(&format!("fpmig{mode}"));
            with_shop(&url, &key, async {
                let (roles_before, users_before) = accounts().await;
                MIGRATION.store(mode, Ordering::SeqCst);
                let failed = tenants().await.provision(&shop(&key)).await;
                MIGRATION.store(PASS, Ordering::SeqCst);
                assert_nothing_left(&key, &failed).await;
                if driver() == TestDriver::Postgres {
                    assert_eq!(test_roles().await, roles_before);
                } else {
                    assert_eq!(test_users().await, users_before);
                }
                tenants().await.provision(&shop(&key)).await.unwrap();
            })
            .await;
        }
    })
    .await;
}

/// The cleanup itself fails: a superuser's session the admin can't end holds the new database.
/// It stays closed to `PUBLIC`, and the error says what remains and the statement that drops it.
fn held_app() -> Application {
    app_for("held", 0, true)
}

#[laravel::test(app = held_app)]
async fn when_the_cleanup_fails_the_error_lists_what_remains(app: Application) {
    let test = "when_the_cleanup_fails_the_error_lists_what_remains";
    if driver() != TestDriver::Postgres {
        return;
    }
    let (Some(url), Some(_)) = (server_url(test), superuser_url(test)) else {
        return;
    };
    let _serial = SERIAL.lock().await;
    support::with_database(&url, &central_for("held"), async {
        app.command("migrate").await.assert_successful();
        let key = process_key("fpheld");
        with_shop(&url, &key, async {
            MIGRATION.store(FAIL_HELD, Ordering::SeqCst);
            let failed = tenants().await.provision(&shop(&key)).await;
            MIGRATION.store(PASS, Ordering::SeqCst);
            let database = tenant_database(&key);
            let error = failed.expect_err("the run should fail").to_string();
            assert!(error.contains("COULDN'T BE DROPPED"), "{error}");
            assert!(
                error.contains(&format!("DROP DATABASE \"{database}\" WITH (FORCE)")),
                "{error}"
            );
            assert!(
                error.contains("the tenant's row no longer stores its identity"),
                "{error}"
            );
            assert!(!error.contains("nothing was made"), "{error}");
            assert!(database_exists(&database).await);
            assert!(!public_on(&database).await, "left open to PUBLIC");
            assert_eq!(rows()[&key], None);
            // The tenant's roles go after its database, never before it, so they're still there.
            assert_eq!(credentials_rows(&key).await, "1");
            if let Some(session) = HELD.lock().await.take() {
                // Marked `dropping` under the migration lock before the run let go of it, so no
                // other run continues it (as one would, for an untracked tenant, before the
                // cleanup dropped it).
                let status = session
                    .text("SELECT status FROM public.tenant_provisioning")
                    .await
                    .unwrap();
                assert_eq!(status.as_deref(), Some("dropping"));
                session.close().await;
            }
            // Once it's dropped by hand, the next run finishes the tenant with those roles.
            let manager = AnyDatabaseManager::from_config().unwrap();
            manager.drop(&database).await.unwrap();
            let report = tenants().await.provision(&shop(&key)).await.unwrap();
            assert!(report.created && report.ready, "{report:?}");
            assert_eq!(credentials_rows(&key).await, "1");
            let user = laravel_rust_tenancy::tenancy::run(&shop(&key), async {
                support::scalar("SELECT current_user::text").await
            })
            .await
            .unwrap();
            assert!(user.starts_with(ROLE_PREFIX), "{user}");
        })
        .await;
    })
    .await;
}

/// A pending database's claim fails at role creation: the database it was renamed to goes, and
/// the identity stored for it.
fn pending_app() -> Application {
    app_for("pending", 1, true)
}

#[laravel::test(app = pending_app)]
async fn when_a_claim_fails_at_role_creation_the_database_goes(app: Application) {
    let test = "when_a_claim_fails_at_role_creation_the_database_goes";
    if driver() != TestDriver::Postgres {
        return;
    }
    let (Some(url), Some(superuser_url)) = (server_url(test), superuser_url(test)) else {
        return;
    };
    let _serial = SERIAL.lock().await;
    support::with_database(&url, &central_for("pending"), async {
        app.command("migrate").await.assert_successful();
        app.command("tenants:pending-create 1")
            .await
            .assert_successful();
        let pending = central_text(
            "SELECT coalesce(string_agg(name, ','), '') FROM tenant_pending_databases",
        )
        .await;
        assert_ne!(pending, "", "no pending database was made");
        assert!(
            !public_on(&pending).await,
            "a pending database is open to PUBLIC"
        );
        let key = process_key("fpclaim");
        with_shop(&url, &key, async {
            let roles_before = test_roles().await;
            let admin = central_text("SELECT current_user::text").await;
            let mut root = superuser(&superuser_url).await;
            as_superuser(&mut root, format!("ALTER ROLE \"{admin}\" NOCREATEROLE")).await;
            let failed = tenants().await.provision_from_pending(&shop(&key)).await;
            as_superuser(&mut root, format!("ALTER ROLE \"{admin}\" CREATEROLE")).await;
            let error = failed.expect_err("the claim should fail").to_string();
            assert!(error.contains("was dropped"), "{error}");
            assert!(!database_exists(&tenant_database(&key)).await, "{error}");
            assert!(!database_exists(&pending).await, "{error}");
            assert_eq!(rows()[&key], None, "{error}");
            assert_eq!(test_roles().await, roles_before);
        })
        .await;
        app.command("tenants:pending-clear").await;
    })
    .await;
}

/// Every new tenant database is closed to `PUBLIC` as soon as it's made, with per-tenant roles
/// or without; without them, tenant connections (the template's role) still work.
fn closed_app() -> Application {
    app_for("closed", 0, false)
}

#[laravel::test(app = closed_app)]
async fn a_new_database_is_closed_to_public(app: Application) {
    if driver() != TestDriver::Postgres {
        return;
    }
    let Some(url) = server_url("a_new_database_is_closed_to_public") else {
        return;
    };
    let _serial = SERIAL.lock().await;
    support::with_database(&url, &central_for("closed"), async {
        app.command("migrate").await.assert_successful();
        let key = process_key("fpclosed");
        with_shop(&url, &key, async {
            tenants().await.provision(&shop(&key)).await.unwrap();
            assert!(!public_on(&tenant_database(&key)).await);
            let entered = laravel_rust_tenancy::tenancy::run(&shop(&key), async {
                laravel::db::default_connection()?
                    .query("SELECT count(*)::text FROM notes")
                    .scalar::<String>()
                    .await
            })
            .await
            .unwrap()
            .unwrap();
            assert_eq!(entered.as_deref(), Some("0"));
        })
        .await;
    })
    .await;
}

/// With per-tenant roles, provisioning closes the central database to them: `PUBLIC` loses
/// `CONNECT`, and the admin account (and central connection) keep it.
fn central_app() -> Application {
    app_for("central", 0, true)
}

#[laravel::test(app = central_app)]
async fn provisioning_closes_the_central_database(app: Application) {
    if driver() != TestDriver::Postgres {
        return;
    }
    let Some(url) = server_url("provisioning_closes_the_central_database") else {
        return;
    };
    let _serial = SERIAL.lock().await;
    let central = central_for("central");
    support::with_database(&url, &central, async {
        app.command("migrate").await.assert_successful();
        // A fresh database: open to PUBLIC until the first tenant's roles are made.
        central_run(&format!(
            "GRANT CONNECT ON DATABASE \"{central}\" TO PUBLIC"
        ))
        .await;
        assert!(public_on(&central).await);
        let key = process_key("fpcentral");
        with_shop(&url, &key, async {
            tenants().await.provision(&shop(&key)).await.unwrap();
            assert!(
                !public_on(&central).await,
                "the central database is still open"
            );
            assert_eq!(
                central_text(&format!(
                    "SELECT has_database_privilege(current_user, '{central}', 'CONNECT')::text"
                ))
                .await,
                "true"
            );
            // A tenant role can't reach it.
            let login = central_text(&format!(
                "SELECT username FROM tenant_database_users WHERE tenant_key = '{key}'"
            ))
            .await;
            assert_eq!(
                central_text(&format!(
                    "SELECT has_database_privilege('{login}', '{central}', 'CONNECT')::text"
                ))
                .await,
                "false"
            );
        })
        .await;
    })
    .await;
}
