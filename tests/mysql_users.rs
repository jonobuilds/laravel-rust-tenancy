//! A MySQL user per tenant database (0.1.0-beta.4, `mysql_tenant_users`).
//!
//! The settings' refusals run on every driver. The rest runs on MySQL only, and needs the test
//! user to hold `CREATE USER` and `GRANT OPTION` on `tenancy\_test\_%` (see CI and
//! `tests/support/mod.rs`); on other drivers it returns early. Users the tests make are named
//! `tenancy_test_u…` with host `%`, and dropped by deprovisioning or, if a test dies, by the next
//! run's sweep.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(
    clippy::unused_async,
    clippy::large_futures,
    clippy::too_many_lines,
    missing_docs
)]

mod support;

use laravel::Application;
use laravel::config::database::ConnectionConfig;
use laravel::db::sqlx::AssertSqlSafe;
use laravel::testing::MakesConsoleRequests as _;
use laravel_rust_tenancy::resolvers::find_with;
use laravel_rust_tenancy::{Mode, TenancyConfig, TenancyError, TenantKey, Tenants, tenancy};
use support::{
    PREFIX, Team, TestDriver, database_builder_on, database_url, driver, execute, process_key,
    url_or_unreachable, with_database, with_database_name,
};

fn is(error: &laravel::Error, expected: fn(&TenancyError) -> bool) -> bool {
    error.downcast_ref::<TenancyError>().is_some_and(expected)
}

fn users_error(error: &laravel::Error) -> bool {
    is(error, |error| {
        matches!(error, TenancyError::MySqlTenantUsers { .. })
    })
}

fn app_with(configure: impl FnOnce(&mut TenancyConfig) + 'static) -> Application {
    let url = url_or_unreachable();
    database_builder_on(&url, &url, configure).create()
}

/// Where the settings can't hold, the application doesn't boot.
#[laravel::test]
async fn the_settings_are_refused_where_they_cannot_hold() {
    // The backstop off without per-tenant users: on every driver.
    let error = app_with(|config| config.sql_backstop = false)
        .boot()
        .await
        .unwrap_err();
    assert!(users_error(&error), "{error}");

    // Single-database mode has no tenant connections.
    let error = app_with(|config| {
        config.mode = Mode::SingleDatabase;
        config.tenant_database_users = true;
    })
    .boot()
    .await
    .unwrap_err();
    assert!(users_error(&error), "{error}");

    if driver() == TestDriver::MySql {
        // A prefix that leaves no room in MySQL's 32 characters.
        let error = app_with(|config| {
            config.tenant_database_users = true;
            config.tenant_user_prefix = "a_prefix_that_is_much_too_long_".into();
        })
        .boot()
        .await
        .unwrap_err();
        assert!(users_error(&error), "{error}");
        let error = app_with(|config| {
            config.tenant_database_users = true;
            config.mysql_tenant_user_host = "x' OR '1".into();
        })
        .boot()
        .await
        .unwrap_err();
        assert!(users_error(&error), "{error}");
    } else {
        // Not MySQL: the deprecated MySQL-only switch is refused.
        #[allow(deprecated)]
        let error = app_with(|config| config.mysql_tenant_users = true)
            .boot()
            .await
            .unwrap_err();
        assert!(users_error(&error), "{error}");
    }
}

fn central_for(label: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("myu_{label}")))
}

fn users_app(label: &'static str) -> Application {
    let url = url_or_unreachable();
    database_builder_on(
        &url,
        &with_database_name(&url, &central_for(label)),
        |config| {
            config.tenant_database_users = driver() == TestDriver::MySql;
            config.tenant_user_prefix = format!("{PREFIX}u");
            config.mysql_tenant_user_host = "%".into();
            // The server is the boundary: R4-7 must hold without the package's SQL backstop.
            config.sql_backstop = driver() != TestDriver::MySql;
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
    .with_services(|app| {
        app.instance(Tenants::new(find_with(|key: TenantKey| async move {
            Ok(Some(Team(key.into())))
        })));
    })
    .create()
}

async fn tenants() -> laravel::container::Inject<Tenants> {
    laravel::resolve::<Tenants>().await.unwrap()
}

async fn read(sql: String) -> laravel::Result<Option<String>> {
    laravel::db::default_connection()?
        .query(AssertSqlSafe(sql))
        .scalar::<String>()
        .await
}

async fn run_sql(sql: String) -> laravel::Result<()> {
    laravel::db::default_connection()?
        .query(AssertSqlSafe(sql))
        .statement()
        .await
        .map(drop)
}

/// A user's stored credentials, read as the central user.
async fn stored_user(key: &str) -> Option<String> {
    laravel::db::connection(support::CENTRAL)
        .unwrap()
        .query("SELECT username FROM tenant_database_users WHERE tenant_key = ?")
        .bind(key)
        .scalar::<String>()
        .await
        .unwrap()
}

/// Whether `user`/`password` can log in to `database`.
async fn logs_in(url: &str, user: &str, password: &str, database: &str) -> bool {
    login(url, user, password, database).await.is_ok()
}

/// `user`/`password` logging in to `database`: `Err` holds what failed.
async fn login(url: &str, user: &str, password: &str, database: &str) -> Result<(), String> {
    let connection = laravel::db::manager()
        .connect(ConnectionConfig::new(support::url_logging_in(
            url, database, user, password,
        )))
        .unwrap();
    let result = connection
        .query("SELECT 1")
        .scalar::<i64>()
        .await
        .map(drop)
        .map_err(|error| format!("{error:?}"));
    connection.close().await;
    result
}

/// Assert `user`/`password` logs in to `database`, saying why not.
async fn assert_logs_in(url: &str, user: &str, password: &str, database: &str, what: &str) {
    if let Err(error) = login(url, user, password, database).await {
        panic!("{what}: `{user}` didn't log in to `{database}`: {error}");
    }
}

/// R4-7 closed by the server: with `sql_backstop` off, tenant A's connection can't read or
/// write tenant B's database or the central one by any qualified name.
fn reach_app() -> Application {
    users_app("reach")
}

fn central() -> String {
    central_for("reach")
}

#[laravel::test(app = reach_app)]
async fn r4_7_a_tenant_user_reaches_no_other_database(app: Application) {
    if driver() != TestDriver::MySql {
        return;
    }
    let Some(url) = database_url("r4_7_a_tenant_user_reaches_no_other_database") else {
        return;
    };
    let (a, b) = (process_key("myua"), process_key("myub"));
    with_database(&url, &central(), async {
        app.command("migrate").await.assert_successful();
        execute("CREATE TABLE central_secrets (id BIGINT PRIMARY KEY, body TEXT NOT NULL)").await;
        execute("INSERT INTO central_secrets VALUES (1, 'central secret')").await;
        support::with_cleanup(&url, &[a.clone(), b.clone()], async {
            let (team_a, team_b) = (Team(a.clone()), Team(b.clone()));
            tenants().await.provision(&team_a).await.unwrap();
            tenants().await.provision(&team_b).await.unwrap();
            let user_a = stored_user(&a).await.expect("a user for A");
            let user_a_name = user_a.clone();
            assert!(user_a.starts_with(&format!("{PREFIX}u")), "{user_a}");
            assert_ne!(stored_user(&b).await, Some(user_a.clone()));

            Box::pin(tenancy::run(&team_b, async {
                execute("CREATE TABLE notes (id BIGINT PRIMARY KEY, body TEXT NOT NULL)").await;
                execute("INSERT INTO notes VALUES (1, 'b secret')").await;
            }))
            .await
            .unwrap();

            let b_db = format!("{PREFIX}{b}");
            let central_db = central();
            let attempts: Vec<(String, bool)> = Box::pin(tenancy::run(&team_a, async move {
                // Logged in as its own user.
                let current = read("SELECT CURRENT_USER()".to_owned()).await.unwrap().unwrap();
                assert!(current.starts_with(&user_a), "{current}");

                // The backstop is off: a statement only it refuses runs.
                laravel::db::default_connection()
                    .unwrap()
                    .query("PREPARE probe FROM 'SELECT 1'")
                    .unprepared()
                    .await
                    .expect("the backstop is off, so PREPARE runs");

                let mut attempts = Vec::new();
                for sql in [
                    format!("SELECT body FROM `{b_db}`.notes"),
                    format!("SELECT body FROM {b_db}.notes"),
                    format!("SELECT body FROM `{}`.notes", b_db.to_uppercase()),
                    format!("SELECT body FROM /* x */ `{b_db}` . `notes`"),
                    format!("SELECT body FROM `{central_db}`.central_secrets"),
                    format!("TABLE `{b_db}`.notes"),
                    "SELECT body FROM mysql.user".to_owned(),
                ] {
                    let leaked = read(sql.clone()).await.is_ok();
                    attempts.push((sql, leaked));
                }
                for sql in [
                    format!("INSERT INTO `{b_db}`.notes VALUES (2, 'written by a')"),
                    format!("UPDATE `{b_db}`.notes SET body = 'changed by a'"),
                    format!("DELETE FROM `{b_db}`.notes"),
                    format!("DROP TABLE `{b_db}`.notes"),
                    format!("CREATE TABLE `{b_db}`.planted (id INT)"),
                    format!("USE `{b_db}`"),
                    format!("DROP DATABASE `{b_db}`"),
                    "CREATE DATABASE tenancy_test_planted".to_owned(),
                    format!("GRANT SELECT ON `{b_db}`.* TO CURRENT_USER"),
                ] {
                    let done = run_sql(sql.clone()).await.is_ok();
                    attempts.push((sql, done));
                }
                // The catalog shows only its own database.
                let visible = read(format!(
                    "SELECT CAST(COUNT(*) AS CHAR) FROM information_schema.SCHEMATA WHERE SCHEMA_NAME IN ('{b_db}', '{central_db}')"
                ))
                .await
                .unwrap()
                .unwrap_or_default();
                attempts.push(("SCHEMATA lists B or central".to_owned(), visible != "0"));
                attempts
            }))
            .await
            .unwrap();

            let reached: Vec<_> = attempts.iter().filter(|(_, ok)| *ok).collect();
            assert!(reached.is_empty(), "tenant A reached outside its database: {reached:#?}");

            let b_rows = Box::pin(tenancy::run(&team_b, async {
                support::scalar("SELECT GROUP_CONCAT(body) FROM notes").await
            }))
            .await
            .unwrap();
            assert_eq!(b_rows, "b secret");

            // Deprovisioning drops the users with the databases; `with_cleanup` alone would
            // drop only the databases.
            tenants().await.deprovision(&team_a).await.unwrap();
            tenants().await.deprovision(&team_b).await.unwrap();
            let admin = laravel::db::connection(support::CENTRAL).unwrap();
            let left: Vec<String> = support::leftover_mysql_users(&admin)
                .await
                .into_iter()
                .map(|(user, _)| user)
                .filter(|user| *user == user_a_name)
                .collect();
            assert!(left.is_empty(), "{left:?}");
        })
        .await;
    })
    .await;
}

/// Every statement a query listener is given, as an application's query log would see it.
static HEARD: std::sync::LazyLock<std::sync::Mutex<Vec<String>>> =
    std::sync::LazyLock::new(std::sync::Mutex::default);

fn heard_containing(secret: &str) -> usize {
    HEARD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .filter(|sql| sql.contains(secret))
        .count()
}

/// The user's lifecycle: made by provisioning, rotated with the old password kept until
/// discarded, dropped by deprovisioning; and made later for a tenant that predates the setting.
/// A query listener registered throughout never sees a password (R5-8).
fn lifecycle_app() -> Application {
    users_app("life")
}

#[laravel::test(app = lifecycle_app)]
async fn tenant_users_are_created_rotated_and_dropped(app: Application) {
    let central = || central_for("life");
    if driver() != TestDriver::MySql {
        return;
    }
    let Some(url) = database_url("tenant_users_are_created_rotated_and_dropped") else {
        return;
    };
    let (key, older) = (process_key("myurot"), process_key("myuold"));
    with_database(&url, &central(), async {
        let _ = app.command("migrate").await;
        laravel::db::listen(|query| {
            HEARD
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(query.sql.clone());
        });
        support::with_cleanup(&url, &[key.clone(), older.clone()], async {
            let team = Team(key.clone());
            let database = format!("{PREFIX}{key}");
            tenants().await.provision(&team).await.unwrap();
            let user = stored_user(&key).await.unwrap();
            let password = |key: String| async move {
                let encrypted = laravel::db::connection(support::CENTRAL)
                    .unwrap()
                    .query("SELECT password FROM tenant_database_users WHERE tenant_key = ?")
                    .bind(key)
                    .scalar::<String>()
                    .await
                    .unwrap()
                    .unwrap();
                laravel::crypt::decrypt_string(&encrypted).unwrap()
            };
            let first = password(key.clone()).await;
            assert_logs_in(&url, &user, &first, &database, "after provisioning").await;
            assert!(
                !logs_in(&url, &user, &first, &central()).await,
                "the central database"
            );

            // Rotate: both passwords work until the old one is discarded.
            app.command(&format!("tenants:db-users --tenant={key} --rotate"))
                .await
                .assert_successful();
            let second = password(key.clone()).await;
            assert_ne!(first, second);
            assert_logs_in(
                &url,
                &user,
                &second,
                &database,
                "the new password after --rotate",
            )
            .await;
            assert_logs_in(
                &url,
                &user,
                &first,
                &database,
                "the old password after --rotate",
            )
            .await;
            assert_eq!(
                Box::pin(tenancy::run(&team, async { tenancy::require_key() }))
                    .await
                    .unwrap()
                    .unwrap(),
                key
            );
            app.command(&format!("tenants:db-users --tenant={key} --discard-old"))
                .await
                .assert_successful();
            assert!(!logs_in(&url, &user, &first, &database).await);
            assert_logs_in(
                &url,
                &user,
                &second,
                &database,
                "the new password after --discard-old",
            )
            .await;
            assert!(
                !HEARD
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .is_empty(),
                "the listener heard nothing"
            );
            assert_eq!(
                (heard_containing(&first), heard_containing(&second)),
                (0, 0),
                "a query listener was given a tenant's database password"
            );

            // Deprovisioning drops the user and its credentials.
            tenants().await.deprovision(&team).await.unwrap();
            assert_eq!(stored_user(&key).await, None);
            assert!(!logs_in(&url, &user, &second, &format!("{PREFIX}{older}")).await);

            // A tenant whose database predates the setting has no user: refused, not served as
            // the central user, until `tenants:db-users` makes one.
            let old_database = format!("{PREFIX}{older}");
            let (manager, admin) = support::admin_manager(&url);
            laravel_rust_tenancy::database::TenantDatabaseManager::create(&manager, &old_database)
                .await
                .unwrap();
            if let Some(admin) = admin {
                admin.close().await;
            }
            support::mark_ready(&url, &old_database).await;
            let old_team = Team(older.clone());
            let error = Box::pin(tenancy::run(&old_team, async {}))
                .await
                .unwrap_err();
            assert!(users_error(&error), "{error}");
            app.command(&format!("tenants:db-users --tenant={older}"))
                .await
                .assert_successful()
                .assert_output_contains("created its user");
            Box::pin(tenancy::run(&old_team, async {})).await.unwrap();
            tenants().await.deprovision(&old_team).await.unwrap();
        })
        .await;
    })
    .await;
}

fn leftover_app() -> Application {
    users_app("left")
}

/// R5-9: deprovisioning drops the account whether or not its password decrypts; and when the
/// account can't be dropped after the database was, it says so, `tenants:doctor` lists the
/// account, and deprovisioning again drops it.
#[laravel::test(app = leftover_app)]
async fn an_account_that_cannot_be_dropped_is_reported_and_listed(app: Application) {
    if driver() != TestDriver::MySql {
        return;
    }
    let Some(url) = database_url("an_account_that_cannot_be_dropped_is_reported_and_listed") else {
        return;
    };
    let central = central_for("left");
    let key = process_key("myuleft");
    with_database(&url, &central, async {
        let _ = app.command("migrate").await;
        support::with_cleanup(&url, std::slice::from_ref(&key), async {
            let team = Team(key.clone());
            let set = |column: &'static str, value: String| {
                let key = key.clone();
                async move {
                    laravel::db::connection(support::CENTRAL)
                        .unwrap()
                        .query(AssertSqlSafe(format!(
                            "UPDATE tenant_database_users SET {column} = ? WHERE tenant_key = ?"
                        )))
                        .bind(value)
                        .bind(key)
                        .statement()
                        .await
                        .unwrap();
                }
            };

            // A password that doesn't decrypt: the account is dropped all the same.
            tenants().await.provision(&team).await.unwrap();
            let user = stored_user(&key).await.unwrap();
            set("password", "lost with the old key".into()).await;
            let report = tenants().await.deprovision(&team).await.unwrap();
            assert_eq!(report.mysql_user_left, None);
            assert_eq!(stored_user(&key).await, None);
            let admin = laravel::db::connection(support::CENTRAL).unwrap();
            assert!(
                !support::leftover_mysql_users(&admin)
                    .await
                    .iter()
                    .any(|(name, _)| *name == user)
            );

            // A user name the package wouldn't make (here, one that would break out of the
            // statement): not put in SQL, the drop is reported, and the doctor lists it.
            tenants().await.provision(&team).await.unwrap();
            let user = stored_user(&key).await.unwrap();
            set("username", format!("{user}'x")).await;
            let report = tenants().await.deprovision(&team).await.unwrap();
            assert!(report.dropped);
            assert!(report.mysql_user_left.is_some(), "{report}");
            assert!(report.to_string().contains("NOT dropped"), "{report}");
            app.command("tenants:doctor")
                .await
                .assert_exit_code(1)
                .assert_output_contains("Leftover MySQL account")
                .assert_output_contains(&key);

            // Repaired, deprovisioning again drops it, and the doctor is quiet about it.
            set("username", user.clone()).await;
            let report = tenants().await.deprovision(&team).await.unwrap();
            assert_eq!(report.mysql_user_left, None);
            assert_eq!(stored_user(&key).await, None);
            app.command("tenants:doctor")
                .await
                .assert_output_missing("Leftover MySQL account");
            assert!(
                !support::leftover_mysql_users(&admin)
                    .await
                    .iter()
                    .any(|(name, _)| *name == user)
            );
        })
        .await;
    })
    .await;
}

async fn add_notes(tx: &mut laravel::db::AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query("CREATE TABLE notes (id BIGINT PRIMARY KEY)")
        .statement()
        .await?;
    Ok(())
}

fn locks_app() -> Application {
    let url = url_or_unreachable();
    database_builder_on(
        &url,
        &with_database_name(&url, &central_for("locks")),
        |config| {
            config.tenant_database_users = driver() == TestDriver::MySql;
            config.tenant_user_prefix = format!("{PREFIX}u");
            config.mysql_tenant_user_host = "%".into();
            config.migration_lock_timeout = std::time::Duration::from_secs(2);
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
    .with_services(|app| {
        app.instance(Tenants::new(find_with(|key: TenantKey| async move {
            Ok(Some(Team(key.into())))
        })));
        app.instance(
            laravel_rust_tenancy::migrations::TenantMigrations::new().add(
                "2026_12_05_000001_add_notes",
                laravel_rust_tenancy::tenant_migration!(add_notes),
            ),
        );
    })
    .create()
}

/// A native MySQL connection to `database` as `user`, kept open.
async fn native(
    url: &str,
    database: &str,
    user: Option<(&str, &str)>,
) -> laravel::db::sqlx::MySqlConnection {
    use laravel::db::sqlx::Connection as _;
    let url = match user {
        Some((user, password)) => support::url_logging_in(url, database, user, password),
        None => with_database_name(url, database),
    };
    laravel::db::sqlx::MySqlConnection::connect(&url)
        .await
        .unwrap()
}

async fn on(connection: &mut laravel::db::sqlx::MySqlConnection, sql: &str) -> Result<(), String> {
    laravel::db::sqlx::raw_sql(AssertSqlSafe(sql.to_owned()))
        .execute(connection)
        .await
        .map(drop)
        .map_err(|error| error.to_string())
}

/// R7-5 on MySQL: with per-tenant users, the migration lock and the tenant's account lock are
/// rows of the central `tenant_database_user_locks`, which a tenant user can't read or lock; the
/// old `GET_LOCK` name, which any account can take, no longer blocks a migration. A row held by
/// another session ends the wait at `migration_lock_timeout`, changing nothing; deprovisioning
/// removes the tenant's rows.
#[laravel::test(app = locks_app)]
async fn the_central_locks_hold_against_tenant_users(app: Application) {
    if driver() != TestDriver::MySql {
        return;
    }
    let Some(url) = database_url("the_central_locks_hold_against_tenant_users") else {
        return;
    };
    let central = central_for("locks");
    let key = process_key("myulk");
    with_database(&url, &central, async {
        app.command("migrate").await.assert_successful();
        support::with_cleanup(&url, std::slice::from_ref(&key), async {
            let team = Team(key.clone());
            let database = format!("{PREFIX}{key}");
            tenants().await.provision(&team).await.unwrap();
            let user = stored_user(&key).await.unwrap();
            let encrypted = laravel::db::connection(support::CENTRAL)
                .unwrap()
                .query("SELECT password FROM tenant_database_users WHERE tenant_key = ?")
                .bind(key.clone())
                .scalar::<String>()
                .await
                .unwrap()
                .unwrap();
            let password = laravel::crypt::decrypt_string(&encrypted).unwrap();

            // The tenant user takes the old `GET_LOCK` name: the migration doesn't wait for it.
            let mut tenant = native(&url, &database, Some((&user, &password))).await;
            on(
                &mut tenant,
                "SELECT GET_LOCK(CONCAT('tenancy_migrate:', LEFT(SHA2(DATABASE(), 256), 40)), 0)",
            )
            .await
            .unwrap();
            let started = std::time::Instant::now();
            app.command(&format!("tenants:migrate --tenant={key}"))
                .await
                .assert_successful();
            assert!(started.elapsed() < std::time::Duration::from_secs(2));
            // It can't reach the lock table.
            let reached = on(
                &mut tenant,
                &format!("SELECT name FROM `{central}`.tenant_database_user_locks FOR UPDATE"),
            )
            .await;
            assert!(reached.is_err(), "a tenant user read the central lock table");
            let _ = laravel::db::sqlx::Connection::close(tenant).await;

            // Another session holds the tenant's migration row, then its account row.
            for (row, command) in [
                (format!("migrate:{database}"), format!("tenants:migrate --tenant={key}")),
                (format!("roles:{key}"), format!("tenants:db-users --rotate --tenant={key}")),
            ] {
                let mut holder = native(&url, &central, None).await;
                on(&mut holder, "START TRANSACTION").await.unwrap();
                on(
                    &mut holder,
                    &format!("INSERT IGNORE INTO tenant_database_user_locks (name) VALUES ('{row}')"),
                )
                .await
                .unwrap();
                on(
                    &mut holder,
                    &format!("SELECT name FROM tenant_database_user_locks WHERE name = '{row}' FOR UPDATE"),
                )
                .await
                .unwrap();
                let started = std::time::Instant::now();
                let ran = app.command(&command).await;
                let took = started.elapsed();
                let said = format!("{}{}", ran.output(), ran.error_output());
                let _ = on(&mut holder, "COMMIT").await;
                let _ = laravel::db::sqlx::Connection::close(holder).await;
                assert_ne!(ran.exit_code(), 0, "`{command}`: {said}");
                assert!(took < std::time::Duration::from_secs(8), "`{command}` waited {took:?}");
                assert!(said.contains("held by"), "`{command}`: {said}");
            }
            assert!(logs_in(&url, &user, &password, &database).await, "the account changed");

            // A rotation makes the account row; deprovisioning removes both rows.
            app.command(&format!("tenants:db-users --rotate --tenant={key}"))
                .await
                .assert_successful();
            let rows = format!(
                "SELECT CAST(COUNT(*) AS CHAR) FROM tenant_database_user_locks \
                 WHERE name IN ('roles:{key}', 'migrate:{database}')"
            );
            let count = |sql: String| async move {
                laravel::db::connection(support::CENTRAL)
                    .unwrap()
                    .query(AssertSqlSafe(sql))
                    .scalar::<String>()
                    .await
                    .unwrap()
                    .unwrap()
            };
            assert_eq!(count(rows.clone()).await, "2");
            tenants().await.deprovision(&team).await.unwrap();
            assert_eq!(count(rows).await, "0", "the lock rows outlived the tenant");
        })
        .await;
    })
    .await;
}

fn unmigrated_app() -> Application {
    let url = url_or_unreachable();
    database_builder_on(
        &url,
        &with_database_name(&url, &central_for("unmig")),
        |config| {
            config.tenant_database_users = driver() == TestDriver::MySql;
            config.tenant_user_prefix = format!("{PREFIX}u");
            config.mysql_tenant_user_host = "%".into();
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
    .with_services(|app| {
        app.instance(Tenants::new(find_with(|key: TenantKey| async move {
            Ok(Some(Team(key.into())))
        })));
        app.instance(
            laravel_rust_tenancy::migrations::TenantMigrations::new().add(
                "2026_12_05_000001_add_notes",
                laravel_rust_tenancy::tenant_migration!(add_notes),
            ),
        );
    })
    .create()
}

/// An install upgraded to 0.1.0-beta.7 that hasn't run `migrate`: the central
/// `tenant_database_user_locks` table is missing. Tenants are refused with an error that says to
/// run `migrate`, and nothing that changes accounts or databases starts: not migrations,
/// rotation, provisioning or deprovisioning. After `migrate`, all of it works.
#[laravel::test(app = unmigrated_app)]
async fn without_the_lock_table_tenants_are_refused_until_migrate(app: Application) {
    if driver() != TestDriver::MySql {
        return;
    }
    let Some(url) = database_url("without_the_lock_table_tenants_are_refused_until_migrate") else {
        return;
    };
    let central = central_for("unmig");
    let (a, c, d) = (
        process_key("myuma"),
        process_key("myumc"),
        process_key("myumd"),
    );
    with_database(&url, &central, async {
        app.command("migrate").await.assert_successful();
        support::with_cleanup(&url, &[a.clone(), c.clone(), d.clone()], async {
            let team_a = Team(a.clone());
            tenants().await.provision(&team_a).await.unwrap();

            // Before the upgrade's `migrate`: no lock table, and no record of it.
            execute("DROP TABLE tenant_database_user_locks").await;
            execute(
                "DELETE FROM migrations WHERE migration LIKE '%create_tenant_database_user_locks_table'",
            )
            .await;
            // A tenant this process hasn't connected to: its own database, account and
            // credentials row.
            let database_c = format!("{PREFIX}{c}");
            let user_c = format!("{PREFIX}u{c}");
            let password_c = "Unmigrated0Password0Unmigrated";
            execute(&format!("CREATE DATABASE `{database_c}`")).await;
            support::mark_ready(&url, &database_c).await;
            execute(&format!(
                "CREATE USER '{user_c}'@'%' IDENTIFIED BY '{password_c}'"
            ))
            .await;
            // `_` escaped, as the package grants: unescaped it's a pattern.
            execute(&format!(
                "GRANT ALL PRIVILEGES ON `{}`.* TO '{user_c}'@'%'",
                database_c.replace('_', "\\_")
            ))
            .await;
            laravel::db::connection(support::CENTRAL)
                .unwrap()
                .query(
                    "INSERT INTO tenant_database_users (tenant_key, username, password, created_at) \
                     VALUES (?, ?, ?, CURRENT_TIMESTAMP)",
                )
                .bind(c.clone())
                .bind(user_c.clone())
                .bind(laravel::crypt::encrypt_string(password_c).unwrap())
                .statement()
                .await
                .unwrap();

            let says_migrate = |what: &str, text: &str| {
                assert!(
                    text.contains("tenant_database_user_locks") && text.contains("`migrate`"),
                    "{what}: {text}"
                );
            };
            let served = Box::pin(tenancy::run(&Team(c.clone()), async {
                support::scalar("SELECT DATABASE()").await
            }))
            .await;
            match &served {
                Ok(database) => panic!("tenant C was served ({database}) without the lock table"),
                Err(error) => says_migrate("a request", &error.to_string()),
            }
            for command in [
                format!("tenants:migrate --tenant={a}"),
                format!("tenants:db-users --rotate --tenant={a}"),
            ] {
                let ran = app.command(&command).await;
                assert_ne!(ran.exit_code(), 0, "`{command}` succeeded");
                says_migrate(&command, &format!("{}{}", ran.output(), ran.error_output()));
            }
            let provisioned = tenants().await.provision(&Team(d.clone())).await;
            says_migrate("provisioning", &provisioned.unwrap_err().to_string());
            assert!(stored_user(&d).await.is_none(), "provisioning made a user");
            let deprovisioned = tenants().await.deprovision(&team_a).await;
            says_migrate("deprovisioning", &deprovisioned.unwrap_err().to_string());
            assert_eq!(
                support::scalar(&format!(
                    "SELECT CAST(COUNT(*) AS CHAR) FROM information_schema.SCHEMATA \
                     WHERE SCHEMA_NAME IN ('{PREFIX}{a}', '{PREFIX}{d}')"
                ))
                .await,
                "1",
                "deprovisioning dropped A's database, or provisioning made D's"
            );

            // After `migrate`, everything works again.
            app.command("migrate").await.assert_successful();
            assert_eq!(
                Box::pin(tenancy::run(&Team(c.clone()), async {
                    support::scalar("SELECT DATABASE()").await
                }))
                .await
                .unwrap(),
                database_c
            );
            app.command(&format!("tenants:db-users --rotate --tenant={a}"))
                .await
                .assert_successful();
            tenants().await.deprovision(&Team(c.clone())).await.unwrap();
            tenants().await.deprovision(&team_a).await.unwrap();
            assert_eq!(stored_user(&c).await, None);
        })
        .await;
    })
    .await;
}

/// The tests' own login helpers keep a generated password as it is. MySQL's generated passwords
/// hold punctuation, `%` included; put in a URL by `Url::set_password` alone, `%41` reached the
/// server as `A`, and about one run in forty failed a login the package had just proved. Here the
/// password holds `%41` on purpose.
#[laravel::test(app = lifecycle_app)]
async fn the_login_helpers_keep_a_percent_in_a_password(_app: Application) {
    if driver() != TestDriver::MySql {
        return;
    }
    let Some(url) = database_url("the_login_helpers_keep_a_percent_in_a_password") else {
        return;
    };
    // After the one-time sweep of leftover `tenancy_test_u…` accounts, which would drop this one.
    support::sweep(&url).await;
    let (_, admin) = support::admin_manager(&url);
    let admin = admin.unwrap();
    let user = format!("{PREFIX}u{}", process_key("pct"));
    let password = "Pw%41x%zz%%9?#@:/";
    let run = |sql: String| {
        let admin = admin.clone();
        async move { admin.query(AssertSqlSafe(sql)).unprepared().await.unwrap() }
    };
    run(format!(
        "CREATE USER '{user}'@'%' IDENTIFIED BY '{password}'"
    ))
    .await;
    // Both helpers' ways in, checked after the account is dropped, so a failure leaves none.
    let logged_in = login(&url, &user, password, "information_schema").await;
    let native_ok =
        match <laravel::db::sqlx::MySqlConnection as laravel::db::sqlx::Connection>::connect(
            &support::url_logging_in(&url, "information_schema", &user, password),
        )
        .await
        {
            Ok(connection) => {
                let _ = laravel::db::sqlx::Connection::close(connection).await;
                Ok(())
            }
            Err(error) => Err(error.to_string()),
        };
    run(format!("DROP USER '{user}'@'%'")).await;
    admin.close().await;
    logged_in.unwrap();
    native_ok.unwrap();
}
