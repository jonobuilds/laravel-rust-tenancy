//! Creating, migrating, claiming and dropping tenants while the database's replies are lost.
//!
//! Laravel Rust 0.5 sends a statement once more after a lost connection, unless it's in a
//! transaction. A statement that had already run then runs twice: `CREATE DATABASE` finds its own
//! database, a compare-and-set finds the value it wrote itself, and so on.
//!
//! The sweeps lose one reply per run, and do a run for every statement there is, so a statement
//! added later is covered too. Whatever was lost, a run that succeeds has done all of its work,
//! and one that fails leaves nothing that running it again doesn't finish.
//!
//! On the driver `TENANCY_TEST_DRIVER` selects; skips without `TENANCY_TEST_DATABASE_URL`. SQLite
//! has no connection to lose: there each sweep is one plain run. The tests with a PostgreSQL role
//! per tenant need `TENANCY_TEST_ROLES_URL`, a server whose test role has `CREATEROLE`.

#![cfg(feature = "default-tenant")]
// Tests stay async so `#[laravel::test]` runs them inside the application's context. Their
// futures hold the framework's query futures, which are large; boxing them would only add noise.
#![allow(
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::large_futures,
    missing_docs
)]

#[path = "support/lossy_proxy.rs"]
mod lossy_proxy;
mod support;

use std::io::Write as _;
use std::time::{Duration, Instant};

use laravel::Application;
use laravel::testing::MakesConsoleRequests as _;
use laravel_rust_tenancy::database::TenantDatabaseManager as _;
use laravel_rust_tenancy::default_tenant::{self, TenantRecord, TenantRecords};
use laravel_rust_tenancy::migrations::{LOCK_KEY, TenantMigrations};
use laravel_rust_tenancy::provisioning::IfReady;
use laravel_rust_tenancy::resolvers::{TenantFinder as _, find_with};
use laravel_rust_tenancy::{
    StoredIdentity, TenancyConfig, Tenant as _, TenantKey, Tenants, tenancy, tenant_migration,
};
use lossy_proxy::{Lose, LossyProxy};
use support::{
    CENTRAL, PREFIX, Team, TestDriver, database_builder_on, database_url, driver, process_key,
    unique_key, url_or_unreachable, with_database, with_database_name,
};

/// The prefixes of a test's tenant and pending databases: its own, since tests run side by side.
fn prefixes(test: &str) -> [String; 2] {
    [format!("{PREFIX}t_{test}_"), format!("{PREFIX}p_{test}_")]
}

/// The server whose test role may create roles.
const ROLES_VAR: &str = "TENANCY_TEST_ROLES_URL";

/// Whether `test` gives each tenant a PostgreSQL role: those named `roles_…`.
fn has_roles(test: &str) -> bool {
    test.starts_with("roles_")
}

/// The server `test` runs on, or `None` when it's skipped.
fn server_of(test: &str) -> Option<String> {
    if !has_roles(test) {
        return database_url(test);
    }
    if driver() != TestDriver::Postgres {
        return None;
    }
    match std::env::var(ROLES_VAR) {
        Ok(url) if !url.is_empty() => Some(url),
        _ if std::env::var("CI").as_deref() == Ok("true") => {
            panic!("{ROLES_VAR} must be set when CI=true; `{test}` needs it")
        }
        _ => {
            // Written to stderr directly, so the test harness doesn't capture it.
            let _ = writeln!(std::io::stderr(), "SKIPPED {test}: set {ROLES_VAR}");
            None
        }
    }
}

/// An account per tenant, for the tests that have them.
fn with_accounts(config: &mut TenancyConfig, test: &str) {
    config.tenant_database_users = true;
    config.tenant_user_prefix = user_prefix(test);
    config.mysql_tenant_user_host = "%".into();
}

async fn create_notes(tx: &mut laravel::db::Transaction<'_>) -> laravel::Result<()> {
    tx.query(support::q(
        "CREATE TABLE notes (id BIGINT PRIMARY KEY, body VARCHAR(100) NOT NULL)",
    ))
    .statement()
    .await?;
    Ok(())
}

async fn create_tags(tx: &mut laravel::db::Transaction<'_>) -> laravel::Result<()> {
    tx.query(support::q("CREATE TABLE tags (id BIGINT PRIMARY KEY)"))
        .statement()
        .await?;
    Ok(())
}

/// Run `body` in a database-per-tenant application whose connections all go through a proxy, on a
/// central database of its own, then drop every database it left.
async fn with_app(
    test: &'static str,
    untracked: bool,
    configure: impl FnOnce(&mut TenancyConfig) + 'static,
    body: impl AsyncFnOnce(&Application, &LossyProxy),
) {
    let Some(url) = server_of(test) else {
        return;
    };
    let name = format!("{PREFIX}{}", process_key(&format!("ll_{test}")));
    let proxy = LossyProxy::start(&url);
    let server = proxy.url(&url);
    let app = database_builder_on(
        &server,
        &with_database_name(&server, &name),
        move |config| {
            [config.database_prefix, config.pending_database_prefix] = prefixes(test);
            config.migration_lock_timeout = Duration::from_secs(10);
            configure(config);
        },
    )
    .replace_env(laravel::config::Env::from_iter([
        ("APP_ENV", "testing"),
        (
            "APP_KEY",
            "base64:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=",
        ),
    ]))
    .with_migrations(default_tenant::migrations())
    .with_migrations(laravel_rust_tenancy::tenant_users::migrations())
    .with_migrations(laravel_rust_tenancy::pending::migrations())
    .with_services(move |app| {
        app.instance(if untracked {
            Tenants::new(find_with(|key: TenantKey| async move {
                Ok(Some(Team(key.into())))
            }))
        } else {
            Tenants::new(TenantRecords)
        });
        app.instance(
            TenantMigrations::new()
                .add("create_notes", tenant_migration!(create_notes))
                .add("create_tags", tenant_migration!(create_tags)),
        );
    })
    .create();
    let running = app.clone();
    app.scope(async move || {
        with_database(&url, &name, async {
            running.command("migrate").await.assert_successful();
            let outcome = {
                use futures_util::FutureExt as _;
                std::panic::AssertUnwindSafe(Box::pin(body(&running, &proxy)))
                    .catch_unwind()
                    .await
            };
            proxy.let_go();
            let left = databases(test).await;
            let users = accounts(test).await;
            let (manager, admin) = support::admin_manager(&url);
            for name in left {
                let _ = manager.drop(&name).await;
            }
            if let Some(admin) = admin {
                let kind = if has_roles(test) { "ROLE" } else { "USER" };
                for account in users {
                    let _ = admin
                        .query(support::q(&format!("DROP {kind} {account}")))
                        .unprepared()
                        .await;
                }
                admin.close().await;
            }
            if let Err(panic) = outcome {
                std::panic::resume_unwind(panic);
            }
        })
        .await;
    })
    .await;
}

/// The tenant and pending databases `test` has on the server.
async fn databases(test: &str) -> Vec<String> {
    let starts = prefixes(test);
    let names: Vec<String> = if driver() == TestDriver::Sqlite {
        std::fs::read_dir(support::sqlite_dir())
            .unwrap()
            .filter_map(|entry| entry.unwrap().file_name().into_string().ok())
            .filter_map(|file| file.strip_suffix(".sqlite").map(str::to_owned))
            .collect()
    } else {
        let admin = admin_of(test);
        let list = match driver() {
            TestDriver::Postgres => "SELECT datname::text AS name FROM pg_database",
            _ => "SELECT SCHEMA_NAME AS name FROM information_schema.SCHEMATA",
        };
        let names = admin.query(list).select().await.unwrap();
        admin.close().await;
        names
            .iter()
            .map(|row| row.try_get::<String>("name").unwrap())
            .collect()
    };
    names
        .into_iter()
        .filter(|name| starts.iter().any(|start| name.starts_with(start)))
        .collect()
}

/// A connection of its own to `test`'s server, not through the proxy.
fn admin_of(test: &str) -> laravel::db::Connection {
    let url = server_of(test).expect("a test that runs has a server");
    support::admin_manager(&url).1.unwrap()
}

/// The start of `test`'s account names: its own. By the whole name, since a test drops every
/// account that starts like its own when it ends, and others run beside it.
fn user_prefix(test: &str) -> String {
    let number = test.bytes().fold(0_u32, |number, byte| {
        number.wrapping_mul(31).wrapping_add(u32::from(byte))
    });
    let prefix = format!("{PREFIX}u{:04x}", number % 0x1_0000);
    // The most PostgreSQL's roles may have, checked on MySQL too: many runs have no such roles.
    assert!(prefix.len() <= 18, "{prefix}");
    prefix
}

/// The accounts `test`'s tenants have on the server, as SQL names them: MySQL users, or
/// PostgreSQL roles, login roles first.
async fn accounts(test: &str) -> Vec<String> {
    if has_roles(test) {
        let admin = admin_of(test);
        let roles = admin
            .query(
                "SELECT rolname::text AS name FROM pg_roles WHERE starts_with(rolname, $1::text) \
                 ORDER BY length(rolname) DESC, rolname",
            )
            .bind(user_prefix(test))
            .select()
            .await
            .unwrap();
        admin.close().await;
        return roles
            .iter()
            .map(|row| format!("\"{}\"", row.try_get::<String>("name").unwrap()))
            .collect();
    }
    if driver() != TestDriver::MySql {
        return Vec::new();
    }
    let admin = admin_of(test);
    let users = support::leftover_mysql_users(&admin).await;
    admin.close().await;
    users
        .into_iter()
        .filter(|(user, _)| user.starts_with(&user_prefix(test)))
        .map(|(user, host)| format!("'{user}'@'{host}'"))
        .collect()
}

fn tenant_database(key: &str) -> String {
    support::database_name(laravel::config().section::<TenancyConfig>(), key)
}

async fn tenants() -> laravel::container::Inject<Tenants> {
    laravel::resolve::<Tenants>().await.unwrap()
}

async fn record(key: &str) -> TenantRecord {
    TenantRecords
        .find(&TenantKey::parse(key).unwrap())
        .await
        .unwrap()
        .unwrap()
}

/// The tenant serves requests, and has every table.
async fn assert_serves<T: laravel_rust_tenancy::Tenant + Clone>(tenant: &T, after: &str) {
    let counted = Box::pin(tenancy::run(tenant, async {
        for table in ["notes", "tags"] {
            laravel::db::table(table).count().await?;
        }
        Ok::<_, laravel::Error>(())
    }))
    .await;
    assert!(
        matches!(counted, Ok(Ok(()))),
        "after losing `{after}`: {counted:?}"
    );
}

/// On PostgreSQL, a tenant's database never stays open to every role.
async fn assert_closed(url_database: &str, after: &str) {
    if driver() != TestDriver::Postgres {
        return;
    }
    let open = laravel::db::connection(CENTRAL)
        .unwrap()
        .query(
            "SELECT count(*) FROM pg_database d, \
             aclexplode(coalesce(d.datacl, acldefault('d', d.datdba))) AS granted \
             WHERE d.datname = $1::text AND granted.grantee = 0",
        )
        .bind(url_database)
        .scalar::<i64>()
        .await
        .unwrap();
    assert_eq!(
        open,
        Some(0),
        "after losing `{after}`, `{url_database}` is open to PUBLIC"
    );
}

/// What each run of a sweep did: the statement whose reply was lost, and the error if it failed.
#[derive(Default)]
struct Sweep(Vec<(String, Option<String>)>);

impl Sweep {
    fn ran<T>(&mut self, lost: &str, result: &laravel::Result<T>) {
        self.0.push((
            lost.to_owned(),
            result.as_ref().err().map(ToString::to_string),
        ));
    }

    /// Every run whose lost statement contains one of `needles` succeeded, and each needle was
    /// lost at least once.
    #[track_caller]
    fn assert_succeeded(&self, needles: &[&str]) {
        if driver() == TestDriver::Sqlite {
            return;
        }
        let mut wrong = Vec::new();
        for needle in needles {
            let mut runs = self
                .0
                .iter()
                .filter(|(lost, _)| lost.contains(needle))
                .peekable();
            if runs.peek().is_none() {
                wrong.push(format!("`{needle}` was never lost"));
            }
            wrong.extend(runs.filter_map(|(lost, error)| {
                error.as_ref().map(|error| format!("`{lost}`: {error}"))
            }));
        }
        assert!(wrong.is_empty(), "{wrong:#?}\n{}", self.report());
    }

    fn report(&self) -> String {
        self.0
            .iter()
            .enumerate()
            .map(|(n, (lost, error))| {
                let lost: String = lost.chars().take(110).collect();
                let error = error.as_deref().map_or("ok".to_owned(), |error| {
                    format!("FAILED: {}", error.chars().take(260).collect::<String>())
                });
                format!("{n:3} {lost}\n      {error}")
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl Drop for Sweep {
    fn drop(&mut self) {
        // Captured: shown when the test fails.
        println!("{}", self.report());
    }
}

#[tokio::test]
async fn provisioning_survives_every_lost_reply() {
    provisioning("provision").await;
}

#[tokio::test]
async fn provisioning_with_postgres_roles_survives_every_lost_reply() {
    provisioning("roles_provision").await;
}

async fn provisioning(test: &'static str) {
    with_app(
        test,
        false,
        move |config| {
            if has_roles(test) {
                with_accounts(config, test);
            }
        },
        async |_app, proxy| {
            let mut sweep = Sweep::default();
            for n in 0.. {
                let key = unique_key("p");
                let tenant = TenantRecord::register(&key, "Acme").await.unwrap();
                proxy.take_lost();
                proxy.lose_nth(Lose::Reply, n);
                let result = Box::pin(tenants().await.provision(&tenant)).await;
                let lost = proxy.take_lost();
                let after = lost.as_deref().unwrap_or("nothing");
                sweep.ran(after, &result);
                match result {
                    Ok(report) => {
                        assert!(
                            report.created && report.ready,
                            "after `{after}`: {report:?}"
                        );
                        assert_eq!(
                            StoredIdentity::from_column(report.identity),
                            record(&key).await.database_identity(),
                            "after `{after}`"
                        );
                    }
                    Err(error) => {
                        // Nothing is left, so the same call works the next time.
                        assert!(
                            !databases(test).await.contains(&tenant_database(&key)),
                            "after `{after}`, a database was left: {error}"
                        );
                        assert_eq!(
                            accounts(test).await,
                            Vec::<String>::new(),
                            "after `{after}`, roles were left: {error}"
                        );
                        assert_eq!(
                            record(&key).await.database_identity(),
                            StoredIdentity::NotStored,
                            "after `{after}`"
                        );
                        Box::pin(tenants().await.provision(&record(&key).await))
                            .await
                            .unwrap_or_else(|error| panic!("again, after `{after}`: {error}"));
                    }
                }
                assert_closed(&tenant_database(&key), after).await;
                assert_serves(&record(&key).await, after).await;
                Box::pin(tenants().await.deprovision(&record(&key).await))
                    .await
                    .unwrap();
                assert_eq!(
                    accounts(test).await,
                    Vec::<String>::new(),
                    "after `{after}`"
                );
                if lost.is_none() {
                    break;
                }
            }
            sweep.assert_succeeded(
                &[
                    "create database",
                    "update tenants set",
                    "into tenant_provisioning",
                    "into public.tenant_provisioning",
                ]
                .into_iter()
                .filter(|needle| {
                    needle.contains("public.") == (driver() == TestDriver::Postgres)
                        || !needle.contains("tenant_provisioning")
                })
                .collect::<Vec<_>>(),
            );
        },
    )
    .await;
}

/// A tenant without an identity on its row: whose database an existing one is can't be told, so a
/// lost `CREATE DATABASE` may fail, but never leaves anything resuming doesn't finish.
#[tokio::test]
async fn provisioning_an_untracked_tenant_survives_every_lost_reply() {
    with_app(
        "untracked",
        true,
        |_| {},
        async |_app, proxy| {
            let mut sweep = Sweep::default();
            for n in 0.. {
                let tenant = Team(unique_key("u"));
                proxy.take_lost();
                proxy.lose_nth(Lose::Reply, n);
                let result = Box::pin(tenants().await.provision(&tenant)).await;
                let lost = proxy.take_lost();
                let after = lost.as_deref().unwrap_or("nothing");
                sweep.ran(after, &result);
                let name = tenant_database(&tenant.0);
                assert_closed(&name, after).await;
                if result.is_err() {
                    Box::pin(
                        tenants()
                            .await
                            .resume_provisioning(&tenant, IfReady::Refuse),
                    )
                    .await
                    .unwrap_or_else(|error| panic!("resumed after `{after}`: {error}"));
                }
                assert_closed(&name, after).await;
                assert_serves(&tenant, after).await;
                Box::pin(tenants().await.deprovision(&tenant))
                    .await
                    .unwrap();
                if lost.is_none() {
                    break;
                }
            }
        },
    )
    .await;
}

#[tokio::test]
async fn deprovisioning_survives_every_lost_reply() {
    deprovisioning("deprovision").await;
}

#[tokio::test]
async fn deprovisioning_with_postgres_roles_survives_every_lost_reply() {
    deprovisioning("roles_deprovision").await;
}

#[tokio::test]
async fn deprovisioning_with_mysql_users_survives_every_lost_reply() {
    if driver() == TestDriver::MySql {
        deprovisioning("accounts_deprovision").await;
    }
}

async fn deprovisioning(test: &'static str) {
    with_app(
        test,
        false,
        move |config| {
            if has_roles(test) || test == "accounts_deprovision" {
                with_accounts(config, test);
            }
        },
        async |_app, proxy| {
            let mut sweep = Sweep::default();
            for n in 0.. {
                let key = unique_key("d");
                let tenant = TenantRecord::register(&key, "Acme").await.unwrap();
                Box::pin(tenants().await.provision(&tenant)).await.unwrap();
                let tenant = record(&key).await;
                proxy.take_lost();
                proxy.lose_nth(Lose::Reply, n);
                let result = Box::pin(tenants().await.deprovision(&tenant)).await;
                let lost = proxy.take_lost();
                let after = lost.as_deref().unwrap_or("nothing");
                sweep.ran(after, &result);
                match result {
                    Ok(report) => {
                        assert!(report.dropped, "after `{after}`: {report:?}");
                        if let Some(why) = report.mysql_user_left {
                            // Said, and the next removal drops it: the account's lock or a
                            // connection for it couldn't be had. Never once it's under way.
                            assert!(
                                test == "accounts_deprovision"
                                    && ["select @@", "set ", "select name from"]
                                        .iter()
                                        .any(|taking| after.starts_with(taking)),
                                "after `{after}`: {why}"
                            );
                            Box::pin(tenants().await.deprovision(&record(&key).await))
                                .await
                                .unwrap_or_else(|error| panic!("again, after `{after}`: {error}"));
                        }
                    }
                    Err(_) => {
                        Box::pin(tenants().await.deprovision(&record(&key).await))
                            .await
                            .unwrap_or_else(|error| panic!("again, after `{after}`: {error}"));
                    }
                }
                assert!(!databases(test).await.contains(&tenant_database(&key)));
                assert_eq!(
                    accounts(test).await,
                    Vec::<String>::new(),
                    "after `{after}`"
                );
                assert_eq!(
                    record(&key).await.database_identity(),
                    StoredIdentity::NotStored,
                    "after `{after}`"
                );
                if lost.is_none() {
                    break;
                }
            }
            sweep.assert_succeeded(&["drop database"]);
        },
    )
    .await;
}

#[tokio::test]
async fn migrating_survives_every_lost_reply() {
    with_app(
        "migrate",
        false,
        |_| {},
        async |app, proxy| {
            let mut sweep = Sweep::default();
            let key = unique_key("m");
            let tenant = TenantRecord::register(&key, "Acme").await.unwrap();
            Box::pin(tenants().await.provision(&tenant)).await.unwrap();
            for n in 0.. {
                Box::pin(tenancy::run(&record(&key).await, async {
                    for sql in [
                        "DROP TABLE notes",
                        "DROP TABLE tags",
                        "DELETE FROM tenant_migrations",
                    ] {
                        support::execute(sql).await;
                    }
                }))
                .await
                .unwrap();
                proxy.take_lost();
                proxy.lose_nth(Lose::Reply, n);
                let ran = app
                    .command(&format!("tenants:migrate --tenant={key}"))
                    .await;
                let lost = proxy.take_lost();
                let after = lost.as_deref().unwrap_or("nothing");
                let result = if ran.exit_code() == 0 {
                    Ok(())
                } else {
                    Err(laravel::Error::msg(format!(
                        "{}{}",
                        ran.output(),
                        ran.error_output()
                    )))
                };
                sweep.ran(after, &result);
                if result.is_err() {
                    let partial = Box::pin(tenancy::run(
                        &record(&key).await,
                        support::partially_applied(),
                    ))
                    .await
                    .unwrap();
                    if partial.is_empty() {
                        app.command(&format!("tenants:migrate --tenant={key}"))
                            .await
                            .assert_successful();
                    } else {
                        // MySQL commits a schema change at once, so a migration cut off part-way is
                        // left for a person, as documented. Only its own statements can cause it.
                        assert_eq!(driver(), TestDriver::MySql);
                        assert!(
                            after.starts_with("create table notes")
                                || after.starts_with("create table tags")
                                || after.starts_with("update tenant_migrations"),
                            "after `{after}`, {partial:?} is reported as partially applied"
                        );
                        Box::pin(tenancy::run(&record(&key).await, async {
                            support::forget_partial_migrations().await;
                            for table in ["notes", "tags"] {
                                support::execute(&format!("DROP TABLE IF EXISTS {table}")).await;
                            }
                            support::execute("DELETE FROM tenant_migrations").await;
                        }))
                        .await
                        .unwrap();
                        app.command(&format!("tenants:migrate --tenant={key}"))
                            .await
                            .assert_successful();
                    }
                }
                assert_serves(&record(&key).await, after).await;
                if lost.is_none() {
                    break;
                }
            }
            if driver() == TestDriver::MySql {
                sweep.assert_succeeded(&["insert into tenant_migrations"]);
            }
        },
    )
    .await;
}

/// The migration lock waits at most `migration_lock_timeout`, even when the session it was set on
/// is lost while waiting.
#[tokio::test]
async fn a_migration_lock_still_times_out_after_its_session_is_lost() {
    with_app(
        "lock",
        false,
        |config| config.migration_lock_timeout = Duration::from_secs(3),
        async |app, proxy| {
            if driver() == TestDriver::Sqlite {
                return;
            }
            let key = unique_key("l");
            let tenant = TenantRecord::register(&key, "Acme").await.unwrap();
            Box::pin(tenants().await.provision(&tenant)).await.unwrap();
            // Another process migrating: a run of its own, held by a session of the test's.
            let url = with_database_name(&url_or_unreachable(), &tenant_database(&key));
            let holder = support::Raw::connect(&url).await.unwrap();
            let (take, needle) = if driver() == TestDriver::Postgres {
                (
                    format!("SELECT pg_advisory_lock({LOCK_KEY})"),
                    "pg_advisory_lock",
                )
            } else {
                (
                    "SELECT GET_LOCK(CONCAT('tenancy_migrate:', \
                     LEFT(SHA2(DATABASE(), 256), 40)), 5)"
                        .to_owned(),
                    "get_lock",
                )
            };
            holder.rows(take).await.unwrap();
            for lose in [Lose::Request, Lose::Reply] {
                proxy.lose(lose, needle);
                let started = Instant::now();
                let ran = tokio::time::timeout(
                    Duration::from_secs(15),
                    app.command(&format!("tenants:migrate --tenant={key}")),
                )
                .await
                .unwrap_or_else(|_| panic!("{lose:?}: still waiting after 15 seconds"));
                let output = format!("{}{}", ran.output(), ran.error_output());
                assert_ne!(ran.exit_code(), 0, "{lose:?}: {output}");
                assert!(output.contains("lock"), "{lose:?}: {output}");
                // Once over, not once for each session.
                assert!(
                    started.elapsed() < Duration::from_millis(5500),
                    "{lose:?}: waited {:?}",
                    started.elapsed()
                );
            }
            holder.close().await;
            app.command(&format!("tenants:migrate --tenant={key}"))
                .await
                .assert_successful();
        },
    )
    .await;
}

/// The migration lock of the database `lock` is connected to, by driver: take it, let it go, and
/// say whether it's free.
fn migration_lock() -> [String; 3] {
    if driver() == TestDriver::Postgres {
        let key = laravel_rust_tenancy::migrations::LOCK_KEY;
        [
            format!("SELECT CAST(pg_try_advisory_lock({key}) AS TEXT)"),
            format!("SELECT CAST(pg_advisory_unlock({key}) AS TEXT)"),
            format!(
                "SELECT CASE WHEN pg_try_advisory_lock({key}) AND pg_advisory_unlock({key}) \
                 THEN 'true' ELSE 'false' END"
            ),
        ]
    } else {
        let name = "CONCAT('tenancy_migrate:', LEFT(SHA2(DATABASE(), 256), 40))";
        ["GET_LOCK({}, 1)", "RELEASE_LOCK({})", "IS_FREE_LOCK({})"].map(|call| {
            let call = call.replace("{}", name);
            format!("SELECT IF({call} = 1, 'true', 'false')")
        })
    }
}

/// The connection drops while it waits for the lock. Still held, it times out when it would have.
/// Let go meanwhile, the migration runs. Either way nothing keeps the lock.
#[tokio::test]
async fn a_migration_lock_wait_cut_half_way_ends_on_time() {
    if driver() == TestDriver::Sqlite {
        return;
    }
    with_app(
        "cutwait",
        false,
        |config| config.migration_lock_timeout = Duration::from_secs(3),
        async |app, proxy| {
            let key = unique_key("w");
            let tenant = TenantRecord::register(&key, "Acme").await.unwrap();
            Box::pin(tenants().await.provision(&tenant)).await.unwrap();
            let url = with_database_name(&url_or_unreachable(), &tenant_database(&key));
            let holder = support::Raw::connect(&url).await.unwrap();
            let ask = async |sql: &str| holder.text(sql).await.unwrap().as_deref() == Some("true");
            let [take, release, is_free] = migration_lock();
            for released in [false, true] {
                assert!(ask(&take).await);
                let started = Instant::now();
                let migrating = {
                    let (app, key) = (app.clone(), key.clone());
                    tokio::spawn(async move {
                        let command = format!("tenants:migrate --tenant={key}");
                        let ran = app.command(&command).await;
                        let said = format!("{}{}", ran.output(), ran.error_output());
                        (ran.exit_code() == 0, said)
                    })
                };
                tokio::time::sleep(Duration::from_millis(1300)).await;
                proxy.cut();
                if released {
                    assert!(ask(&release).await);
                }
                let (migrated, said) = migrating.await.unwrap();
                assert_eq!(migrated, released, "{said}");
                let took = started.elapsed();
                assert!(took < Duration::from_millis(4800), "{took:?}: {said}");
                if !released {
                    assert!(ask(&release).await);
                }
                // The server ends the lost session when it notices.
                let mut free = false;
                for _ in 0..50 {
                    free = ask(&is_free).await;
                    if free {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                assert!(free, "released {released}: something keeps the lock");
            }
            drop(holder);
        },
    )
    .await;
}

/// With per-tenant MySQL users the lock is a central row. Its wait is the session's own setting,
/// which must be set on the session that waits, also when the first one is lost.
#[tokio::test]
async fn a_central_lock_still_times_out_after_its_session_is_lost() {
    if driver() != TestDriver::MySql {
        return;
    }
    with_app(
        "central",
        false,
        |config| {
            config.migration_lock_timeout = Duration::from_secs(2);
            config.tenant_database_users = true;
            config.tenant_user_prefix = user_prefix("central");
            config.mysql_tenant_user_host = "%".into();
        },
        async |app, proxy| {
            let key = unique_key("l");
            let tenant = TenantRecord::register(&key, "Acme").await.unwrap();
            Box::pin(tenants().await.provision(&tenant)).await.unwrap();
            let holder = laravel::db::connection(CENTRAL).unwrap();
            let mut held = holder.begin().await.unwrap();
            held.query("SELECT name FROM tenant_database_user_locks WHERE name = ? FOR UPDATE")
                .bind(format!("migrate:{}", tenant_database(&key)))
                .select_one()
                .await
                .unwrap()
                .expect("provisioning took the lock");
            for skip in 0..3 {
                proxy.take_lost();
                proxy.lose_after(Lose::Request, "begin", skip);
                let started = Instant::now();
                let ran = tokio::time::timeout(
                    Duration::from_secs(15),
                    app.command(&format!("tenants:migrate --tenant={key}")),
                )
                .await
                .unwrap_or_else(|_| panic!("losing `begin` {skip}: still waiting"));
                let output = format!("{}{}", ran.output(), ran.error_output());
                assert_ne!(ran.exit_code(), 0, "{output}");
                assert!(started.elapsed() < Duration::from_secs(6), "{output}");
                if proxy.take_lost().is_none() {
                    assert!(skip > 0, "no lock began a transaction");
                    break;
                }
            }
            held.rollback().await.unwrap();
        },
    )
    .await;
}

/// The pool's rows, as `name state`.
async fn pool() -> Vec<String> {
    laravel::db::connection(CENTRAL)
        .unwrap()
        .query("SELECT name, state FROM tenant_pending_databases ORDER BY name")
        .select()
        .await
        .unwrap()
        .iter()
        .map(|row| {
            format!(
                "{} {}",
                row.try_get::<String>("name").unwrap(),
                row.try_get::<String>("state").unwrap()
            )
        })
        .collect()
}

#[tokio::test]
async fn making_a_pending_database_survives_every_lost_reply() {
    if driver() == TestDriver::MySql {
        return; // MySQL has no pending databases.
    }
    with_app(
        "pool",
        false,
        |config| config.pending_pool_size = 1,
        async |app, proxy| {
            let mut sweep = Sweep::default();
            for n in 0.. {
                proxy.take_lost();
                proxy.lose_nth(Lose::Reply, n);
                let ran = app.command("tenants:pending-create 1").await;
                let lost = proxy.take_lost();
                let after = lost.as_deref().unwrap_or("nothing");
                let result = if ran.exit_code() == 0 {
                    Ok(())
                } else {
                    Err(laravel::Error::msg(ran.error_output()))
                };
                sweep.ran(after, &result);
                let rows = pool().await;
                let made = databases("pool").await;
                if result.is_ok() {
                    assert_eq!(rows.len(), 1, "after `{after}`: {rows:?}");
                    assert!(rows[0].ends_with(" available"), "after `{after}`: {rows:?}");
                }
                // A row for every database, so clearing the pool finds them all.
                for name in &made {
                    assert!(
                        rows.iter().any(|row| row.starts_with(name.as_str())),
                        "after `{after}`, no row records {name}"
                    );
                    assert_closed(name, after).await;
                }
                app.command("tenants:pending-clear")
                    .await
                    .assert_successful();
                assert_eq!(pool().await, Vec::<String>::new());
                assert_eq!(databases("pool").await, Vec::<String>::new());
                if lost.is_none() {
                    break;
                }
            }
            sweep.assert_succeeded(&[
                "create database",
                "into tenant_pending_databases",
                "into public.tenant_provisioning",
            ]);
        },
    )
    .await;
}

#[tokio::test]
async fn claiming_a_pending_database_survives_every_lost_reply() {
    claiming("claim").await;
}

#[tokio::test]
async fn claiming_with_postgres_roles_survives_every_lost_reply() {
    claiming("roles_claim").await;
}

async fn claiming(test: &'static str) {
    if driver() == TestDriver::MySql {
        return; // MySQL has no pending databases.
    }
    with_app(
        test,
        false,
        move |config| {
            config.pending_pool_size = 1;
            if has_roles(test) {
                with_accounts(config, test);
            }
        },
        async |app, proxy| {
            let mut sweep = Sweep::default();
            for n in 0.. {
                app.command("tenants:pending-create 1")
                    .await
                    .assert_successful();
                let key = unique_key("c");
                let tenant = TenantRecord::register(&key, "Acme").await.unwrap();
                proxy.take_lost();
                proxy.lose_nth(Lose::Reply, n);
                let result = Box::pin(tenants().await.provision_from_pending(&tenant)).await;
                let lost = proxy.take_lost();
                let after = lost.as_deref().unwrap_or("nothing");
                // Falling back to an ordinary database means the claimed one was given up.
                let claimed = result.and_then(|report| {
                    if report.from_pool {
                        Ok(())
                    } else {
                        Err(laravel::Error::msg("fell back to a new database"))
                    }
                });
                sweep.ran(after, &claimed);
                let rows = pool().await;
                assert!(
                    rows.iter().all(|row| row.ends_with(" available")),
                    "after `{after}`: {rows:?}"
                );
                let row = record(&key).await;
                let serves = Box::pin(tenancy::run(&row, async {})).await;
                if serves.is_err() {
                    let name = tenant_database(&key);
                    let made = databases(test).await;
                    let again = if made.contains(&name) {
                        Box::pin(tenants().await.resume_provisioning(&row, IfReady::Refuse)).await
                    } else {
                        Box::pin(tenants().await.provision(&row)).await
                    };
                    again.unwrap_or_else(|error| panic!("again, after `{after}`: {error}"));
                }
                assert_closed(&tenant_database(&key), after).await;
                assert_serves(&record(&key).await, after).await;
                Box::pin(tenants().await.deprovision(&record(&key).await))
                    .await
                    .unwrap();
                assert_eq!(
                    accounts(test).await,
                    Vec::<String>::new(),
                    "after `{after}`"
                );
                app.command("tenants:pending-clear")
                    .await
                    .assert_successful();
                if lost.is_none() {
                    break;
                }
            }
            sweep.assert_succeeded(&[
                "update tenant_pending_databases",
                "update tenants set",
                "update public.tenant_provisioning",
                "alter database",
                "delete from tenant_pending_databases",
            ]);
        },
    )
    .await;
}

/// A password rotation keeps the old password working until every process has the new one. Run
/// twice, it would throw away the password the others still use.
#[tokio::test]
async fn rotating_a_mysql_password_survives_every_lost_reply() {
    if driver() != TestDriver::MySql {
        return;
    }
    with_app(
        "rotate",
        false,
        |config| with_accounts(config, "rotate"),
        async |app, proxy| {
            let mut sweep = Sweep::default();
            let key = unique_key("r");
            let tenant = TenantRecord::register(&key, "Acme").await.unwrap();
            Box::pin(tenants().await.provision(&tenant)).await.unwrap();
            let tenant = record(&key).await;
            let url = url_or_unreachable();
            for n in 0.. {
                let (user, before) = credentials(&key).await;
                proxy.take_lost();
                proxy.lose_nth(Lose::Reply, n);
                let ran = app
                    .command(&format!("tenants:db-users --rotate --tenant={key}"))
                    .await;
                let lost = proxy.take_lost();
                let after = lost.as_deref().unwrap_or("nothing");
                let result = if ran.exit_code() == 0 {
                    Ok(())
                } else {
                    Err(laravel::Error::msg(format!(
                        "{}{}",
                        ran.output(),
                        ran.error_output()
                    )))
                };
                sweep.ran(after, &result);
                assert!(
                    logs_in(&url, &user, &before, &tenant_database(&key)).await,
                    "after `{after}`, the password other processes hold no longer logs in"
                );
                assert_serves(&tenant, after).await;
                let (user, now) = credentials(&key).await;
                assert!(logs_in(&url, &user, &now, &tenant_database(&key)).await);
                assert_eq!(result.is_ok(), now != before, "after `{after}`");
                if lost.is_none() {
                    break;
                }
            }
            Box::pin(tenants().await.deprovision(&tenant))
                .await
                .unwrap();
        },
    )
    .await;
}

/// The reply to the rotation is lost, and then the connection the stored password is put back on.
/// The stored password still logs in, as the retained one: the tenant should be served.
#[tokio::test]
async fn a_rotation_that_loses_two_connections_leaves_the_tenant_served() {
    if driver() != TestDriver::MySql {
        return;
    }
    with_app(
        "zrotate",
        false,
        |config| with_accounts(config, "zrotate"),
        async |app, proxy| {
            let key = unique_key("r");
            let tenant = TenantRecord::register(&key, "Acme").await.unwrap();
            Box::pin(tenants().await.provision(&tenant)).await.unwrap();
            let (user, before) = credentials(&key).await;
            let url = url_or_unreachable();
            assert!(logs_in(&url, &user, &before, &tenant_database(&key)).await);
            proxy.take_lost();
            proxy.lose(Lose::Reply, "retain current password");
            proxy.lose(Lose::Request, "prepare tenancy_restore");
            let ran = app
                .command(&format!("tenants:db-users --rotate --tenant={key}"))
                .await;
            assert_ne!(ran.exit_code(), 0);
            proxy.assert_lost(2);
            let works = logs_in(&url, &user, &before, &tenant_database(&key)).await;
            let said = format!("{}{}", ran.output(), ran.error_output());
            assert!(works, "the tenant's account is locked: {said}");
            let again = app
                .command(&format!("tenants:db-users --rotate --tenant={key}"))
                .await;
            again.assert_successful();
            assert_serves(&record(&key).await, "a second rotation").await;
            Box::pin(tenants().await.deprovision(&record(&key).await))
                .await
                .unwrap();
        },
    )
    .await;
}

/// A trigger with the wrong definer is made again with its table locked, so no row is written
/// without it. The lock goes with the connection: a `DROP TRIGGER` must never be sent without it.
#[tokio::test]
async fn a_trigger_made_again_keeps_its_table_locked() {
    if driver() != TestDriver::MySql {
        return;
    }
    with_app(
        "trigger",
        false,
        |config| with_accounts(config, "trigger"),
        async |app, proxy| {
            let (key, admin) = with_a_trigger().await;
            let (user, _) = credentials(&key).await;
            for (lose, needle) in [
                (Lose::Reply, "lock tables notes write"),
                (Lose::Request, "drop trigger"),
                (Lose::Reply, "drop trigger"),
                (Lose::Request, "create trigger tidy before"),
                (Lose::Reply, "create trigger tidy before"),
            ] {
                let case = format!("{lose:?} of `{needle}`");
                make_trigger(&admin).await;
                proxy.take_lost();
                proxy.lose(lose, needle);
                let ran = app
                    .command(&format!("tenants:db-users --tenant={key}"))
                    .await;
                let said = format!("{}{}", ran.output(), ran.error_output());
                assert_eq!(ran.exit_code(), 0, "{case}: {said}");
                assert_eq!(proxy.sent("lock tables notes write"), 2, "{case}");
                let definer = definer(&admin).await;
                assert_eq!(definer, Some(format!("{user}@%")), "{case}");
                assert!(proxy.take_lost().is_some(), "{case}: nothing was lost");
            }
            Box::pin(tenants().await.deprovision(&record(&key).await))
                .await
                .unwrap();
        },
    )
    .await;
}

/// The trigger is dropped, and then both tries to make it lose their connection. Until it's made,
/// no row is written without it, the doctor names it, and the same command makes it.
#[tokio::test]
async fn a_trigger_that_couldnt_be_made_again_keeps_rows_out_until_it_is() {
    if driver() != TestDriver::MySql {
        return;
    }
    with_app(
        "gone",
        false,
        |config| with_accounts(config, "gone"),
        async |app, proxy| {
            let (key, admin) = with_a_trigger().await;
            let (user, _) = credentials(&key).await;
            proxy.lose_times(Lose::Request, "create trigger tidy before", 2);
            let command = format!("tenants:db-users --tenant={key}");
            let ran = app.command(&command).await;
            let said = format!("{}{}", ran.output(), ran.error_output());
            assert_ne!(ran.exit_code(), 0, "{said}");
            assert_eq!(definer(&admin).await, None, "it's there: change the text");
            assert!(said.contains("MISSING"), "{said}");
            assert!(said.contains(&command), "{said}");
            assert!(said.contains("SET NEW.body = TRIM(NEW.body)"), "{said}");
            let refused = admin.run("INSERT INTO notes VALUES (1, '  x  ')").await;
            assert!(refused.is_err(), "a row missed the trigger");
            let doctor = app.command("tenants:doctor").await;
            let doctor = (
                doctor.exit_code(),
                format!("{}{}", doctor.output(), doctor.error_output()),
            );
            assert_ne!(doctor.0, 0, "{}", doctor.1);
            assert!(doctor.1.contains("trigger `tidy`"), "{}", doctor.1);
            let ran = app.command(&command).await;
            let said = format!("{}{}", ran.output(), ran.error_output());
            assert_eq!(ran.exit_code(), 0, "{said}");
            assert_eq!(definer(&admin).await, Some(format!("{user}@%")));
            admin
                .run("INSERT INTO notes VALUES (1, '  x  ')")
                .await
                .unwrap();
            let body = admin.text("SELECT body FROM notes").await.unwrap();
            assert_eq!(body.as_deref(), Some("x"));
            let triggers = admin
                .text(
                    "SELECT CAST(COUNT(*) AS CHAR) FROM information_schema.TRIGGERS \
                     WHERE TRIGGER_SCHEMA = DATABASE()",
                )
                .await
                .unwrap();
            assert_eq!(triggers.as_deref(), Some("1"));
        },
    )
    .await;
}

/// A row that waits for the table while its trigger is made again, whose connection is lost once
/// the trigger is dropped: the lock goes with it, and MySQL lets the row in before the next try
/// has the table. It's refused, or touched by the trigger, and never stored without it.
#[tokio::test]
async fn a_row_never_misses_a_trigger_whose_connection_is_lost() {
    if driver() != TestDriver::MySql {
        return;
    }
    with_app(
        "missed",
        false,
        |config| with_accounts(config, "missed"),
        async |app, proxy| {
            let (key, admin) = with_a_trigger().await;
            let url = with_database_name(&url_or_unreachable(), &tenant_database(&key));
            for lost in [false, true] {
                admin.run("DELETE FROM notes").await.unwrap();
                make_trigger(&admin).await;
                let held = proxy.hold("drop trigger if exists tidy");
                if lost {
                    proxy.lose(Lose::Request, "create trigger tidy before");
                }
                let making = {
                    let (app, command) = (app.clone(), format!("tenants:db-users --tenant={key}"));
                    tokio::spawn(async move { app.command(&command).await.exit_code() })
                };
                assert!(held.reached().await);
                let writer = support::Raw::connect(&url).await.unwrap();
                let writing = tokio::spawn(async move {
                    writer.run("INSERT INTO notes VALUES (1, '  x  ')").await
                });
                tokio::time::sleep(Duration::from_millis(200)).await;
                assert!(!writing.is_finished(), "the table isn't locked");
                held.release();
                assert_eq!(making.await.unwrap(), 0);
                let wrote = writing.await.unwrap();
                assert!(lost || wrote.is_ok(), "nothing was lost, and it's refused");
                let body = admin.text("SELECT body FROM notes").await.unwrap();
                let expected = wrote.is_ok().then_some("x");
                assert_eq!(body.as_deref(), expected, "lost {lost}");
            }
        },
    )
    .await;
}

/// A tenant with its own account, and a trigger on its notes that the admin account defined.
async fn with_a_trigger() -> (String, support::Raw) {
    let key = unique_key("t");
    let tenant = TenantRecord::register(&key, "Acme").await.unwrap();
    Box::pin(tenants().await.provision(&tenant)).await.unwrap();
    let url = with_database_name(&url_or_unreachable(), &tenant_database(&key));
    let admin = support::Raw::connect(&url).await.unwrap();
    make_trigger(&admin).await;
    (key, admin)
}

async fn make_trigger(admin: &support::Raw) {
    admin.run("DROP TRIGGER IF EXISTS tidy").await.unwrap();
    admin
        .run(
            "CREATE TRIGGER tidy BEFORE INSERT ON notes FOR EACH ROW \
             SET NEW.body = TRIM(NEW.body)",
        )
        .await
        .unwrap();
}

/// The trigger's definer, or `None` when there's no trigger.
async fn definer(admin: &support::Raw) -> Option<String> {
    admin
        .text(
            "SELECT DEFINER FROM information_schema.TRIGGERS \
             WHERE TRIGGER_SCHEMA = DATABASE() AND TRIGGER_NAME = 'tidy'",
        )
        .await
        .unwrap()
}

/// A rotation whose new password is stored, though the replies to both tries are lost, is a
/// rotation: with the old password put back, or the new one replaced, the tenant couldn't log in.
/// When reading the row back fails too, nothing more is changed, so whichever password is stored
/// logs in.
async fn rotating_unseen(test: &'static str) {
    if driver() == TestDriver::Sqlite {
        return;
    }
    with_app(
        test,
        false,
        move |config| with_accounts(config, test),
        async |app, proxy| {
            let key = unique_key("n");
            let tenant = TenantRecord::register(&key, "Acme").await.unwrap();
            Box::pin(tenants().await.provision(&tenant)).await.unwrap();
            let url = server_of(test).unwrap();
            let command = format!("tenants:db-users --rotate --tenant={key}");
            let store = "update tenant_database_users";
            let read = "select password from tenant_database_users";
            for (case, lose, unread, stored) in [
                ("stored, and read back", Lose::Reply, false, true),
                ("not stored, and read back", Lose::Request, false, false),
                ("stored, and not read back", Lose::Reply, true, true),
                ("not stored, and not read back", Lose::Request, true, false),
            ] {
                let (_, before) = credentials(&key).await;
                proxy.take_lost();
                proxy.lose_times(lose, store, 2);
                if unread {
                    // The rotation reads it before it changes anything too, once more on MySQL.
                    let before = if driver() == TestDriver::MySql { 2 } else { 1 };
                    proxy.lose_times_after(Lose::Reply, read, before, 2);
                }
                let ran = app.command(&command).await;
                let said = format!("{case}: {}{}", ran.output(), ran.error_output());
                proxy.assert_lost(if unread { 4 } else { 2 });
                proxy.take_lost();
                let (user, now) = credentials(&key).await;
                assert_eq!(now != before, stored, "{said}");
                assert!(
                    logs_in(&url, &user, &now, &tenant_database(&key)).await,
                    "the stored password doesn't log in: {said}"
                );
                assert_eq!(ran.exit_code() == 0, stored && !unread, "{said}");
                if unread {
                    assert!(said.contains("couldn't be checked"), "{said}");
                }
                assert_serves(&record(&key).await, case).await;
                app.command(&command).await.assert_successful();
                assert_serves(&record(&key).await, case).await;
            }
            Box::pin(tenants().await.deprovision(&record(&key).await))
                .await
                .unwrap();
            assert_eq!(accounts(test).await, Vec::<String>::new());
        },
    )
    .await;
}

#[tokio::test]
async fn a_mysql_rotation_stored_unseen_leaves_the_tenant_served() {
    if driver() == TestDriver::MySql {
        rotating_unseen("nrotate").await;
    }
}

#[tokio::test]
async fn a_postgres_rotation_stored_unseen_leaves_the_tenant_served() {
    rotating_unseen("roles_nrotate").await;
}

/// A rotation loses every connection, the one that holds the tenant's lock included, before or
/// after its new password is set. Before it's connected again another process rotates the
/// password. The first one's clean-up must then leave the account alone.
async fn rotating_with_the_lock_lost(test: &'static str) {
    with_app(
        test,
        false,
        move |config| with_accounts(config, test),
        async |app, proxy| {
            let key = unique_key("w");
            let tenant = TenantRecord::register(&key, "Acme").await.unwrap();
            Box::pin(tenants().await.provision(&tenant)).await.unwrap();
            let url = server_of(test).unwrap();
            let command = format!("tenants:db-users --rotate --tenant={key}");
            // The first statement of taking the tenant's lock.
            let locks = if has_roles(test) {
                "insert into tenant_database_user_locks"
            } else {
                "select 1 from tenant_database_user_locks"
            };
            for after in [false, true] {
                let case = format!("after its password was set: {after}");
                let (user, _) = credentials(&key).await;
                // What sets the new password, and what the clean-up sends about it.
                let (sets, undoes) = if has_roles(test) {
                    let idle = match user.strip_suffix("_1") {
                        Some(group) => format!("{group}_2"),
                        None => format!("{}_1", user.strip_suffix("_2").unwrap()),
                    };
                    let undoes = format!("alter role {idle} password '");
                    (format!("alter role {idle} login password '"), undoes)
                } else {
                    let undoes = "prepare tenancy_restore".to_owned();
                    ("retain current password".to_owned(), undoes)
                };
                let cut_at = proxy.hold(if after { &undoes } else { &sets });
                if after && has_roles(test) {
                    // Set each time, in a transaction the package sends once more by itself.
                    proxy.lose_times(Lose::CommitReply, &sets, 2);
                } else if after {
                    proxy.lose(Lose::Reply, &sets);
                }
                let first = {
                    let (app, command) = (app.clone(), command.clone());
                    tokio::spawn(async move {
                        let ran = app.command(&command).await;
                        format!(
                            "{}: {}{}",
                            ran.exit_code(),
                            ran.output(),
                            ran.error_output()
                        )
                    })
                };
                assert!(cut_at.reached().await, "{case}");
                proxy.lose_no_more();
                if after && !has_roles(test) {
                    // The framework sends that one again by itself, on a session that no longer
                    // has the password: it changes nothing.
                    proxy.hold(&undoes).release();
                }
                let (undoing, locking) = (proxy.hold(&undoes), proxy.hold(locks));
                proxy.cut();
                cut_at.release();
                let looked = tokio::select! {
                    true = undoing.reached() => false,
                    true = locking.reached() => true,
                    else => panic!("{case}: the first did neither"),
                };
                proxy.hold_no_more();
                let second = app.command(&command).await;
                let second = format!("{}{}", second.output(), second.error_output());
                let (user, stored) = credentials(&key).await;
                assert!(second.contains("rotated its password"), "{case}: {second}");
                undoing.release();
                locking.release();
                let first = first.await.unwrap();
                let (_, now) = credentials(&key).await;
                assert_eq!(now, stored, "{case}: {first}");
                assert!(
                    logs_in(&url, &user, &stored, &tenant_database(&key)).await,
                    "{case}: the stored password doesn't log in. The first said {first}"
                );
                assert!(looked, "{case}: it didn't look at the lock: {first}");
                assert!(
                    first.contains("another process has changed"),
                    "{case}: {first}"
                );
                assert_serves(&record(&key).await, &case).await;
            }
            Box::pin(tenants().await.deprovision(&record(&key).await))
                .await
                .unwrap();
            assert_eq!(accounts(test).await, Vec::<String>::new());
        },
    )
    .await;
}

#[tokio::test]
async fn a_mysql_rotation_that_lost_its_lock_leaves_the_next_ones_password() {
    if driver() == TestDriver::MySql {
        rotating_with_the_lock_lost("wrotate").await;
    }
}

#[tokio::test]
async fn a_postgres_rotation_that_lost_its_lock_leaves_the_next_ones_password() {
    if driver() == TestDriver::Postgres {
        rotating_with_the_lock_lost("roles_wrotate").await;
    }
}

/// The admin account's memberships in `test`'s roles that carry privileges: granted only around
/// ending their sessions and moving their large objects, never left.
async fn memberships(test: &str) -> i64 {
    let admin = admin_of(test);
    let held = admin
        .query(
            "SELECT count(*) FROM pg_auth_members m JOIN pg_roles r ON r.oid = m.roleid \
             WHERE starts_with(r.rolname, $1::text) AND (m.inherit_option OR m.set_option) \
             AND m.member = (SELECT oid FROM pg_roles WHERE rolname = current_user)",
        )
        .bind(user_prefix(test))
        .scalar::<i64>()
        .await
        .unwrap();
    admin.close().await;
    held.unwrap()
}

/// What a `tenants:db-users` run does to a login that worked before it.
#[derive(Clone, Copy, PartialEq)]
enum Login {
    Keeps,
    Ends,
}

/// Run `tenants:db-users` with `flags` once for every statement it sends, losing that one's reply,
/// each time after `prepare`, which returns a login and what the run should do to it. Whatever was
/// lost, a run that succeeds has done all of it, one that fails works the next time, the tenant's
/// stored role logs in, and the admin account keeps no privileges of a tenant's role.
async fn db_users(
    test: &'static str,
    flags: &'static str,
    prepare: impl AsyncFn(&Application, &str) -> (String, String, Login),
) {
    with_app(
        test,
        false,
        move |config| with_accounts(config, test),
        async |app, proxy| {
            let mut sweep = Sweep::default();
            let key = unique_key("k");
            let tenant = TenantRecord::register(&key, "Acme").await.unwrap();
            Box::pin(tenants().await.provision(&tenant)).await.unwrap();
            let url = server_of(test).unwrap();
            let database = tenant_database(&key);
            let command = format!("tenants:db-users {flags} --tenant={key}");
            for n in 0.. {
                let (mut role, mut password, login) = prepare(app, &key).await;
                proxy.take_lost();
                proxy.lose_nth(Lose::Reply, n);
                let ran = app.command(&command).await;
                let lost = proxy.take_lost();
                let after = lost.as_deref().unwrap_or("nothing");
                let result = if ran.exit_code() == 0 {
                    Ok(())
                } else {
                    Err(laravel::Error::msg(format!(
                        "{}{}",
                        ran.output(),
                        ran.error_output()
                    )))
                };
                sweep.ran(after, &result);
                if let Err(error) = &result {
                    // A repair that got as far as storing the new password has nothing to repair.
                    let (user, now) = credentials(&key).await;
                    if login == Login::Keeps {
                        assert!(
                            logs_in(&url, &role, &password, &database).await,
                            "after `{after}`, the failed run ended `{role}`'s login: {error}"
                        );
                        // If it had stored its password, the next run is a second rotation, which
                        // keeps the login the first one stored.
                        (role, password) = (user.clone(), now.clone());
                    }
                    if !flags.contains("--repair") || !logs_in(&url, &user, &now, &database).await {
                        let again = app.command(&command).await;
                        assert_eq!(
                            again.exit_code(),
                            0,
                            "again, after `{after}` ({error}): {}{}",
                            again.output(),
                            again.error_output()
                        );
                    }
                }
                let (user, now) = credentials(&key).await;
                assert!(
                    logs_in(&url, &user, &now, &database).await,
                    "after `{after}`, the stored role doesn't log in"
                );
                assert_serves(&record(&key).await, after).await;
                if login == Login::Keeps {
                    assert!(
                        logs_in(&url, &role, &password, &database).await,
                        "after `{after}`, `{role}` no longer logs in as other processes do"
                    );
                } else if result.is_ok() {
                    assert!(
                        !logs_in(&url, &role, &password, &database).await,
                        "after `{after}`, `{role}` still logs in"
                    );
                }
                assert_eq!(accounts(test).await.len(), 3, "after `{after}`");
                if result.is_ok() {
                    assert_eq!(memberships(test).await, 0, "after `{after}`");
                }
                if lost.is_none() {
                    break;
                }
            }
            Box::pin(tenants().await.deprovision(&record(&key).await))
                .await
                .unwrap();
            assert_eq!(accounts(test).await, Vec::<String>::new());
        },
    )
    .await;
}

/// `sql`, about the tenant's roles, as the admin account.
async fn on_roles(test: &str, sql: String) {
    let admin = admin_of(test);
    admin.query(support::q(&sql)).unprepared().await.unwrap();
    admin.close().await;
}

/// With a large object to move each time: the statements that lend the admin account the roles.
#[tokio::test]
async fn rotating_a_postgres_role_survives_every_lost_reply() {
    db_users("roles_rotate", "--rotate", async |_, key| {
        Box::pin(tenancy::run(&record(key).await, async {
            support::scalar("SELECT lo_create(0)::text").await;
        }))
        .await
        .unwrap();
        let (role, password) = credentials(key).await;
        (role, password, Login::Keeps)
    })
    .await;
}

#[tokio::test]
async fn discarding_a_postgres_role_survives_every_lost_reply() {
    db_users("roles_old", "--discard-old", async |app, key| {
        let (role, password) = credentials(key).await;
        app.command(&format!("tenants:db-users --rotate --tenant={key}"))
            .await
            .assert_successful();
        (role, password, Login::Ends)
    })
    .await;
}

#[tokio::test]
async fn repairing_a_postgres_role_survives_every_lost_reply() {
    db_users("roles_fix", "--rotate --repair", async |_, key| {
        let (role, _) = credentials(key).await;
        let changed = "changed-outside-the-package";
        on_roles(
            "roles_fix",
            format!("ALTER ROLE \"{role}\" PASSWORD '{changed}'"),
        )
        .await;
        (role, changed.to_owned(), Login::Ends)
    })
    .await;
}

#[tokio::test]
async fn making_a_missing_postgres_role_again_survives_every_lost_reply() {
    db_users("roles_missing", "", async |_, key| {
        let (role, password) = credentials(key).await;
        let idle = match role.strip_suffix("_1") {
            Some(group) => format!("{group}_2"),
            None => format!("{}_1", role.strip_suffix("_2").unwrap()),
        };
        on_roles("roles_missing", format!("DROP ROLE \"{idle}\"")).await;
        (role, password, Login::Keeps)
    })
    .await;
}

#[tokio::test]
async fn provisioning_with_a_mysql_user_survives_every_lost_reply() {
    if driver() != TestDriver::MySql {
        return;
    }
    with_app(
        "users",
        false,
        |config| with_accounts(config, "users"),
        async |_app, proxy| {
            let mut sweep = Sweep::default();
            for n in 0.. {
                let key = unique_key("s");
                let tenant = TenantRecord::register(&key, "Acme").await.unwrap();
                proxy.take_lost();
                proxy.lose_nth(Lose::Reply, n);
                let result = Box::pin(tenants().await.provision(&tenant)).await;
                let lost = proxy.take_lost();
                let after = lost.as_deref().unwrap_or("nothing");
                sweep.ran(after, &result);
                if let Err(error) = result {
                    assert_eq!(
                        accounts("users").await,
                        Vec::<String>::new(),
                        "after `{after}`, an account was left: {error}"
                    );
                    Box::pin(tenants().await.provision(&record(&key).await))
                        .await
                        .unwrap_or_else(|error| panic!("again, after `{after}`: {error}"));
                }
                assert_serves(&record(&key).await, after).await;
                Box::pin(tenants().await.deprovision(&record(&key).await))
                    .await
                    .unwrap();
                if lost.is_none() {
                    break;
                }
            }
        },
    )
    .await;
}

/// The stored user and password of `key`, as the package keeps them.
async fn credentials(key: &str) -> (String, String) {
    let row = laravel::db::connection(CENTRAL)
        .unwrap()
        .query(support::q(
            "SELECT username, password FROM tenant_database_users WHERE tenant_key = $1",
        ))
        .bind(key)
        .select_one()
        .await
        .unwrap()
        .unwrap();
    (
        row.try_get("username").unwrap(),
        laravel::crypt::decrypt_string(&row.try_get::<String>("password").unwrap()).unwrap(),
    )
}

async fn logs_in(url: &str, user: &str, password: &str, database: &str) -> bool {
    let connection = laravel::db::manager()
        .connect(laravel::config::database::ConnectionConfig::new(
            support::url_logging_in(url, database, user, password),
        ))
        .unwrap();
    let result = connection.query("SELECT 1").select().await;
    connection.close().await;
    result.is_ok()
}
