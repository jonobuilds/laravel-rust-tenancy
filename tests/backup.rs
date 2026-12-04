//! `tenants:backup` and `tenants:restore`, on the driver `TENANCY_TEST_DRIVER` selects.
//!
//! PostgreSQL and MySQL need their client tools: `pg_dump` and `pg_restore`, or `mysqldump` and
//! `mysql`, on the `PATH`, or in the directory `TENANCY_TEST_PG_BIN` or `TENANCY_TEST_MYSQL_BIN`
//! names. Without them these tests are skipped, except on CI, where they fail.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use std::io::Write as _;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use laravel::Application;
use laravel::testing::MakesConsoleRequests;
use laravel_rust_tenancy::backup::BackupTools;
use laravel_rust_tenancy::maintenance;
use laravel_rust_tenancy::resolvers::find_with;
use laravel_rust_tenancy::{Mode, TenantKey, Tenants, tenancy};
use support::{
    PREFIX, Team, TestDriver, database_builder, database_builder_on, database_url, driver,
    process_key, url_or_unreachable, with_database_name, with_keys,
};

/// The client tools from the test environment, or `None` (after saying why) to skip.
fn tools(test: &str) -> Option<BackupTools> {
    let (variable, names) = match driver() {
        TestDriver::Postgres => ("TENANCY_TEST_PG_BIN", ["pg_dump", "pg_restore"]),
        TestDriver::MySql => ("TENANCY_TEST_MYSQL_BIN", ["mysqldump", "mysql"]),
        TestDriver::Sqlite => return Some(BackupTools::default()),
    };
    let directory = std::env::var(variable).ok().map(PathBuf::from);
    let found = |name: &str| -> Option<PathBuf> {
        match &directory {
            Some(directory) => Some(directory.join(name)).filter(|path| path.is_file()),
            None => std::env::var_os("PATH").and_then(|paths| {
                std::env::split_paths(&paths)
                    .map(|path| path.join(name))
                    .find(|path| path.is_file())
            }),
        }
    };
    let (Some(first), Some(second)) = (found(names[0]), found(names[1])) else {
        assert!(
            std::env::var("CI").as_deref() != Ok("true"),
            "`{test}` needs {} and {}",
            names[0],
            names[1]
        );
        let _ = writeln!(
            std::io::stderr(),
            "SKIPPED {test}: {} and {} not found (set {variable})",
            names[0],
            names[1]
        );
        return None;
    };
    let mut tools = BackupTools::default();
    if driver() == TestDriver::Postgres {
        (tools.pg_dump, tools.pg_restore) = (first, second);
    } else {
        (tools.mysqldump, tools.mysql) = (first, second);
    }
    Some(tools)
}

/// A directory of exactly `keys`, enumerated in key order.
fn directory(mut keys: Vec<String>) -> Tenants {
    keys.sort();
    let keys = Arc::new(keys);
    let known = Arc::clone(&keys);
    Tenants::new(
        find_with(move |key: TenantKey| {
            let known = Arc::clone(&known);
            async move { Ok(known.contains(&key.to_string()).then(|| Team(key.into()))) }
        })
        .chunk_with(move |after: Option<TenantKey>, limit: NonZeroUsize| {
            let keys = Arc::clone(&keys);
            async move {
                Ok(keys
                    .iter()
                    .filter(|key| {
                        after
                            .as_ref()
                            .is_none_or(|after| key.as_str() > after.as_str())
                    })
                    .take(limit.get())
                    .map(|key| Team(key.clone()))
                    .collect())
            }
        }),
    )
}

/// The round trip's tenants.
fn keys() -> Vec<String> {
    ["backup_a", "backup_b"].map(process_key).to_vec()
}

/// The refusals' tenants: their own, since the tests run at the same time.
fn refusal_keys() -> Vec<String> {
    ["backup_refuse_a", "backup_refuse_b"]
        .map(process_key)
        .to_vec()
}

/// Manifests are sealed with the application's key.
const APP_KEY: &str = "base64:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";

fn backup_app() -> Application {
    backup_app_for(keys())
}

fn refusals_app() -> Application {
    backup_app_for(refusal_keys())
}

fn backup_app_for(listed: Vec<String>) -> Application {
    database_builder(&url_or_unreachable(), |_| {})
        .replace_env(laravel::config::Env::from_iter([
            ("APP_ENV", "testing"),
            ("APP_KEY", APP_KEY),
        ]))
        .with_config(|config, _env| {
            if let Some(tools) = tools("backup_app") {
                config.set(tools);
            }
        })
        .with_services(move |app| {
            app.instance(directory(listed));
        })
        .create()
}

/// A fresh directory for backups, its name never used before in this run (R8-14).
fn backup_dir(label: &str) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let directory = std::env::temp_dir().join(format!(
        "laravel_rust_tenancy_backups_{label}_{}_{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&directory);
    directory
}

fn extension() -> &'static str {
    match driver() {
        TestDriver::Postgres => "pgdump",
        TestDriver::MySql => "sql",
        TestDriver::Sqlite => "sqlite",
    }
}

async fn in_tenant(team: &Team, sql: &str) {
    let sql = sql.to_owned();
    tenancy::run(team, async move { support::execute(&sql).await })
        .await
        .unwrap();
}

/// The first note's body: a single row in every test.
async fn notes_in(team: &Team) -> String {
    tenancy::run(team, async {
        support::scalar("SELECT body FROM notes ORDER BY id LIMIT 1").await
    })
    .await
    .unwrap()
}

#[laravel::test(app = backup_app)]
async fn a_backup_restores_the_tenants_data(app: Application) {
    let test = "a_backup_restores_the_tenants_data";
    let (Some(url), Some(_)) = (database_url(test), tools(test)) else {
        return;
    };
    let dir = backup_dir("roundtrip");
    let inner = dir.clone();
    with_keys(&url, keys(), |teams| async move {
        let dir = inner;
        let (a, b) = (&teams[0], &teams[1]);
        for (team, body) in [(a, "kept"), (b, "other")] {
            in_tenant(
                team,
                "CREATE TABLE notes (id INTEGER PRIMARY KEY, body VARCHAR(100) NOT NULL)",
            )
            .await;
            in_tenant(
                team,
                &format!("INSERT INTO notes (id, body) VALUES (1, '{body}')"),
            )
            .await;
        }

        app.command(&format!("tenants:backup --to={}", dir.display()))
            .await
            .assert_successful()
            .assert_error_output_contains("Backed up 2 tenants, 0 failed.");
        let file = dir.join(format!("{}.{}", a.0, extension()));
        assert!(file.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            for path in [
                file.clone(),
                PathBuf::from(format!("{}.manifest", file.display())),
            ] {
                let mode = std::fs::metadata(&path).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o600, "{}", path.display());
            }
        }

        // On MySQL the marker table comes last, so it's loaded after everything else.
        if driver() == TestDriver::MySql {
            let dump = std::fs::read_to_string(&file).unwrap();
            let last = dump.rfind("CREATE TABLE").unwrap();
            assert!(
                dump[last..].starts_with("CREATE TABLE `tenant_provisioning`"),
                "{}",
                &dump[last..last + 60]
            );
        }

        // A's data changes, then the backup comes back; B is untouched. A was taken down first,
        // and stays down, though the backup was made while it was up.
        in_tenant(a, "DELETE FROM notes").await;
        in_tenant(a, "INSERT INTO notes (id, body) VALUES (2, 'lost')").await;
        app.command(&format!("tenants:down --tenant={}", a.0))
            .await
            .assert_successful();
        app.command(&format!(
            "tenants:restore --tenant={} --from={} --force",
            a.0,
            file.display()
        ))
        .await
        .assert_successful()
        .assert_error_output_contains("still down for maintenance");
        let tenants = laravel::resolve::<Tenants>().await.unwrap();
        let entry = tenants
            .find(&TenantKey::parse(&a.0).unwrap())
            .await
            .unwrap()
            .unwrap();
        assert!(maintenance::status(&entry).await.unwrap().is_some());
        app.command(&format!("tenants:up --tenant={}", a.0))
            .await
            .assert_successful();
        assert_eq!(notes_in(a).await, "kept");
        assert_eq!(notes_in(b).await, "other");

        // A backup is never overwritten.
        app.command(&format!(
            "tenants:backup --tenant={} --to={}",
            a.0,
            dir.display()
        ))
        .await
        .assert_exit_code(1)
        .assert_error_output_contains("never overwritten");
    })
    .await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[laravel::test(app = refusals_app)]
async fn restore_refuses_before_dropping_anything(app: Application) {
    let test = "restore_refuses_before_dropping_anything";
    let (Some(url), Some(_)) = (database_url(test), tools(test)) else {
        return;
    };
    let dir = backup_dir("refusals");
    let inner = dir.clone();
    with_keys(&url, refusal_keys(), |teams| async move {
        let dir = inner;
        let (a, b) = (&teams[0], &teams[1]);
        for team in [a, b] {
            in_tenant(
                team,
                "CREATE TABLE notes (id INTEGER PRIMARY KEY, body VARCHAR(100) NOT NULL)",
            )
            .await;
            in_tenant(
                team,
                &format!("INSERT INTO notes (id, body) VALUES (1, '{}')", team.0),
            )
            .await;
        }
        app.command(&format!("tenants:backup --to={}", dir.display()))
            .await
            .assert_successful();
        let file_a = dir.join(format!("{}.{}", a.0, extension()));
        let restore = |tenant: &str, file: &Path, extra: &str| {
            format!(
                "tenants:restore --tenant={tenant} --from={} {extra}",
                file.display()
            )
        };

        // Without --force.
        app.command(&restore(&a.0, &file_a, ""))
            .await
            .assert_exit_code(1)
            .assert_error_output_contains("without --force");
        // One tenant's backup for another.
        app.command(&restore(&b.0, &file_a, "--force"))
            .await
            .assert_exit_code(1)
            .assert_error_output_contains(&format!("the backup is tenant `{}`'s", a.0));
        // An altered file.
        let altered = dir.join(format!("altered.{}", extension()));
        let mut bytes = std::fs::read(&file_a).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        std::fs::write(&altered, bytes).unwrap();
        std::fs::copy(
            format!("{}.manifest", file_a.display()),
            format!("{}.manifest", altered.display()),
        )
        .unwrap();
        app.command(&restore(&a.0, &altered, "--force"))
            .await
            .assert_exit_code(1)
            .assert_error_output_contains("doesn't match its manifest");
        // A forged manifest.
        let forged = dir.join(format!("forged.{}", extension()));
        std::fs::copy(&file_a, &forged).unwrap();
        std::fs::write(
            format!("{}.manifest", forged.display()),
            "eyJpdiI6ImZvcmdlZCJ9",
        )
        .unwrap();
        app.command(&restore(&a.0, &forged, "--force"))
            .await
            .assert_exit_code(1)
            .assert_error_output_contains("wasn't made by this application");
        // No manifest.
        let bare = dir.join(format!("bare.{}", extension()));
        std::fs::copy(&file_a, &bare).unwrap();
        app.command(&restore(&a.0, &bare, "--force"))
            .await
            .assert_exit_code(1)
            .assert_error_output_contains("couldn't read the manifest");
        // An unknown tenant.
        app.command(&restore("nobody", &file_a, "--force"))
            .await
            .assert_exit_code(1)
            .assert_error_output_contains("no such tenant");

        // Nothing was dropped: both tenants still have their own rows.
        assert_eq!(notes_in(a).await, a.0);
        assert_eq!(notes_in(b).await, b.0);
    })
    .await;
    let _ = std::fs::remove_dir_all(&dir);
}

fn production_app() -> Application {
    database_builder(&url_or_unreachable(), |_| {})
        .replace_env(laravel::config::Env::from_iter([("APP_ENV", "production")]))
        .with_services(|app| {
            app.instance(directory(keys()));
        })
        .create()
}

#[laravel::test(app = production_app)]
async fn restore_needs_production_outside_local_and_testing(app: Application) {
    app.command("tenants:restore --tenant=anyone --from=/nonexistent --force")
        .await
        .assert_exit_code(1)
        .assert_error_output_contains("without --production");
}

fn single_app() -> Application {
    let url = url_or_unreachable();
    database_builder_on(
        &url,
        &with_database_name(&url, &format!("{PREFIX}{}", process_key("backup_single"))),
        |config| config.mode = Mode::SingleDatabase,
    )
    .with_services(|app| {
        app.instance(directory(keys()));
    })
    .create()
}

#[laravel::test(app = single_app)]
async fn single_database_mode_is_refused(app: Application) {
    app.command("tenants:backup --to=/nonexistent")
        .await
        .assert_failed()
        .assert_error_output_contains("database-per-tenant mode");
    app.command("tenants:restore --tenant=anyone --from=/nonexistent --force")
        .await
        .assert_failed()
        .assert_error_output_contains("database-per-tenant mode");
}

/// Per-tenant accounts on: on PostgreSQL through `TENANCY_TEST_ROLES_URL` (a role with
/// CREATEROLE), on MySQL through the test URL. SQLite has no accounts, and PostgreSQL without that
/// URL can't turn them on: there the flag stays off and the test skips.
fn accounts_on() -> Option<String> {
    match driver() {
        TestDriver::MySql => Some(url_or_unreachable()),
        TestDriver::Postgres => std::env::var("TENANCY_TEST_ROLES_URL")
            .ok()
            .filter(|url| !url.is_empty()),
        TestDriver::Sqlite => None,
    }
}

fn accounts_central() -> String {
    format!("{PREFIX}{}", process_key("backup_accounts"))
}

async fn create_notes(tx: &mut laravel::db::AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query(support::q(
        "CREATE TABLE notes (id BIGINT PRIMARY KEY, body VARCHAR(100) NOT NULL)",
    ))
    .statement()
    .await?;
    Ok(())
}

fn accounts_app() -> Application {
    let url = accounts_on();
    let on = url.is_some();
    let url = url.unwrap_or_else(url_or_unreachable);
    database_builder_on(
        &url,
        &with_database_name(&url, &accounts_central()),
        move |config| {
            config.tenant_database_users = on;
            config.mysql_tenant_user_prefix = format!("{PREFIX}u");
            config.mysql_tenant_user_host = "%".into();
            config.migration_lock_timeout = std::time::Duration::from_secs(2);
        },
    )
    .replace_env(laravel::config::Env::from_iter([
        ("APP_ENV", "testing"),
        ("APP_KEY", APP_KEY),
    ]))
    .with_config(|config, _env| {
        if let Some(tools) = tools("accounts_app") {
            config.set(tools);
        }
    })
    .with_migrations(laravel_rust_tenancy::mysql_users::migrations())
    .with_services(|app| {
        app.instance(directory(vec![process_key("backup_acct")]));
        app.instance(
            laravel_rust_tenancy::migrations::TenantMigrations::new().add(
                "2026_12_08_000001_notes",
                laravel_rust_tenancy::tenant_migration!(create_notes),
            ),
        );
    })
    .create()
}

/// A connection of its own to the central database holding the tenant's lock row
/// (`roles:{key}` in `tenant_database_user_locks`) in an open transaction, as another process
/// changing the tenant's account would.
enum LockHolder {
    Postgres(laravel::db::sqlx::PgConnection),
    MySql(laravel::db::sqlx::MySqlConnection),
}

impl LockHolder {
    async fn hold(url: &str, central: &str, key: &str) -> Self {
        use laravel::db::sqlx::{AssertSqlSafe, Connection as _};
        let central_url = with_database_name(url, central);
        let row = format!("roles:{key}");
        if driver() == TestDriver::Postgres {
            let mut connection = laravel::db::sqlx::PgConnection::connect(&central_url)
                .await
                .unwrap();
            laravel::db::sqlx::raw_sql(AssertSqlSafe(format!(
                "BEGIN; INSERT INTO tenant_database_user_locks (name) VALUES ('{row}') \
                 ON CONFLICT (name) DO NOTHING; \
                 SELECT name FROM tenant_database_user_locks WHERE name = '{row}' FOR UPDATE"
            )))
            .execute(&mut connection)
            .await
            .unwrap();
            Self::Postgres(connection)
        } else {
            let mut connection = laravel::db::sqlx::MySqlConnection::connect(&central_url)
                .await
                .unwrap();
            for sql in [
                "START TRANSACTION".to_owned(),
                format!("INSERT IGNORE INTO tenant_database_user_locks (name) VALUES ('{row}')"),
                format!(
                    "SELECT name FROM tenant_database_user_locks WHERE name = '{row}' FOR UPDATE"
                ),
            ] {
                laravel::db::sqlx::raw_sql(AssertSqlSafe(sql))
                    .execute(&mut connection)
                    .await
                    .unwrap();
            }
            Self::MySql(connection)
        }
    }

    async fn release(self) {
        use laravel::db::sqlx::Connection as _;
        match self {
            Self::Postgres(mut connection) => {
                laravel::db::sqlx::raw_sql("COMMIT")
                    .execute(&mut connection)
                    .await
                    .unwrap();
                connection.close().await.unwrap();
            }
            Self::MySql(mut connection) => {
                laravel::db::sqlx::raw_sql("COMMIT")
                    .execute(&mut connection)
                    .await
                    .unwrap();
                connection.close().await.unwrap();
            }
        }
    }
}

/// Run `sql` in the tenant's database as the admin account (the URL's), outside the package.
async fn as_admin(url: &str, database: &str, sql: &str) -> String {
    let connection = support::direct_connection(url, database);
    let value = connection
        .query(support::q(sql))
        .scalar::<String>()
        .await
        .unwrap();
    connection.close().await;
    value.unwrap_or_default()
}

/// Run the statement `sql` in the tenant's database as the admin account.
async fn admin_run(url: &str, database: &str, sql: &str) {
    let connection = support::direct_connection(url, database);
    connection.query(support::q(sql)).statement().await.unwrap();
    connection.close().await;
}

/// PostgreSQL, after a restore with roles: the backup's routine lost `PUBLIC`'s `EXECUTE` and
/// the group has it; then a backup with an unpinned `SECURITY DEFINER` routine is loaded but left
/// closed to the tenant, until it's pinned and `tenants:db-users` grants it.
async fn restored_routines_are_checked(
    app: &Application,
    url: &str,
    database: &str,
    team: &Team,
    dir: &Path,
) {
    let key = &team.0;
    // The backup's routine: `EXECUTE` taken from `PUBLIC`, given to the tenant's group.
    let acl = as_admin(
        url,
        database,
        "SELECT coalesce(proacl::text, 'unset') FROM pg_proc WHERE proname = 'plain'",
    )
    .await;
    assert!(
        !acl.contains("{=X") && !acl.contains(",=X"),
        "PUBLIC may execute: {acl}"
    );
    assert!(acl != "unset", "{acl}");
    let one = tenancy::run(team, async {
        support::scalar("SELECT plain()::text").await
    })
    .await
    .unwrap();
    assert_eq!(one, "1");

    // A backup with an unpinned SECURITY DEFINER routine of the admin account's: loaded,
    // refused by the grant run, closed to the tenant.
    admin_run(
        url,
        database,
        "CREATE FUNCTION risky() RETURNS int LANGUAGE sql SECURITY DEFINER AS 'SELECT 1'",
    )
    .await;
    let second = dir.join("second");
    app.command(&format!(
        "tenants:backup --tenant={key} --to={}",
        second.display()
    ))
    .await
    .assert_successful();
    app.command(&format!(
        "tenants:restore --tenant={key} --from={} --force",
        second.join(format!("{key}.{}", extension())).display()
    ))
    .await
    .assert_exit_code(1)
    .assert_error_output_contains("SECURITY DEFINER")
    .assert_error_output_contains(&format!("tenants:db-users --tenant={key}"));
    let refused = tenancy::run(team, async {
        Ok::<_, laravel::Error>(support::scalar("SELECT 1::text").await)
    })
    .await;
    assert!(refused.is_err(), "the tenant reached the refused database");
    let acl = as_admin(
        url,
        database,
        "SELECT coalesce(proacl::text, 'unset') FROM pg_proc WHERE proname = 'risky'",
    )
    .await;
    assert!(
        !acl.contains("{=X") && !acl.contains(",=X") && !acl.contains(&format!("{PREFIX}u")),
        "PUBLIC or a tenant role may execute risky(): {acl}"
    );
    let public_connect = as_admin(
        url,
        database,
        "SELECT has_database_privilege('public', current_database(), 'CONNECT')::text",
    )
    .await;
    assert_eq!(public_connect, "false");

    // Pinned, `tenants:db-users` grants it, and the tenant is back.
    admin_run(
        url,
        database,
        "ALTER FUNCTION risky() SET search_path = public, pg_temp",
    )
    .await;
    app.command(&format!("tenants:db-users --tenant={key}"))
        .await
        .assert_successful();
    assert_eq!(notes_in(team).await, "kept");
}

/// With an account per tenant (PostgreSQL roles, a MySQL user), `tenants:restore` takes the
/// tenant's lock before dropping anything and grants the restored database to the tenant's own
/// account under it. On PostgreSQL the grant run checks what the backup brought in: `EXECUTE`
/// is taken from `PUBLIC`, and a backup with an unpinned `SECURITY DEFINER` routine is loaded but
/// left closed to the tenant until `tenants:db-users` succeeds.
#[laravel::test(app = accounts_app)]
async fn restore_regrants_to_the_tenants_own_account_under_its_lock(app: Application) {
    let test = "restore_regrants_to_the_tenants_own_account_under_its_lock";
    let Some(url) = accounts_on() else {
        let _ = writeln!(
            std::io::stderr(),
            "SKIPPED {test}: no per-tenant accounts on {:?} (PostgreSQL needs \
             TENANCY_TEST_ROLES_URL)",
            driver()
        );
        return;
    };
    if tools(test).is_none() {
        return;
    }
    let postgres = driver() == TestDriver::Postgres;
    let central = accounts_central();
    let key = process_key("backup_acct");
    let dir = backup_dir("accounts");
    support::with_database(&url, &central, async {
        app.command("migrate").await.assert_successful();
        support::with_cleanup(&url, std::slice::from_ref(&key), async {
            let team = Team(key.clone());
            let tenants = laravel::resolve::<Tenants>().await.unwrap();
            tenants.provision(&team).await.unwrap();
            let database = {
                let config = laravel::config();
                support::database_name(config.section(), &key)
            };
            in_tenant(&team, "INSERT INTO notes (id, body) VALUES (1, 'kept')").await;
            if postgres {
                admin_run(
                    &url,
                    &database,
                    "CREATE FUNCTION plain() RETURNS int LANGUAGE sql AS 'SELECT 1'",
                )
                .await;
            }
            let first = dir.join("first");
            app.command(&format!(
                "tenants:backup --tenant={key} --to={}",
                first.display()
            ))
            .await
            .assert_successful();
            let file = first.join(format!("{key}.{}", extension()));
            in_tenant(&team, "DELETE FROM notes").await;
            in_tenant(&team, "INSERT INTO notes (id, body) VALUES (2, 'lost')").await;

            // Another process holds the tenant's lock: the restore waits for it, gives up at
            // `migration_lock_timeout`, and has dropped nothing.
            let holder = LockHolder::hold(&url, &central, &key).await;
            app.command(&format!(
                "tenants:restore --tenant={key} --from={} --force",
                file.display()
            ))
            .await
            .assert_exit_code(1)
            .assert_error_output_contains("another process is changing");
            holder.release().await;
            assert_eq!(notes_in(&team).await, "lost", "nothing was dropped");

            // Restored, and granted to the tenant's own account.
            app.command(&format!(
                "tenants:restore --tenant={key} --from={} --force",
                file.display()
            ))
            .await
            .assert_successful();
            assert_eq!(notes_in(&team).await, "kept");
            let user = tenancy::run(&team, async {
                support::scalar(if postgres {
                    "SELECT current_user::text"
                } else {
                    "SELECT SUBSTRING_INDEX(CURRENT_USER(), '@', 1)"
                })
                .await
            })
            .await
            .unwrap();
            assert!(
                user.starts_with(&format!("{PREFIX}u")),
                "connected as {user}"
            );
            if postgres {
                Box::pin(restored_routines_are_checked(
                    &app, &url, &database, &team, &dir,
                ))
                .await;
            }
        })
        .await;
        let tenants = laravel::resolve::<Tenants>().await.unwrap();
        let _ = tenants.deprovision(&Team(key.clone())).await;
    })
    .await;
    let _ = std::fs::remove_dir_all(&dir);
}
