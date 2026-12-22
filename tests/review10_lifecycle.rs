//! Review 10: creating and dropping tenants' databases when a connection is lost while another
//! process works. PostgreSQL and MySQL only: SQLite has no connection to lose.

#![cfg(feature = "default-tenant")]
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

#[path = "support/lossy_proxy.rs"]
mod lossy_proxy;
mod support;

use std::time::Duration;

use laravel::Application;
use laravel::testing::MakesConsoleRequests as _;
use laravel_rust_tenancy::backup::BackupTools;
use laravel_rust_tenancy::database::TenantDatabaseManager as _;
use laravel_rust_tenancy::default_tenant::{self, TenantRecord, TenantRecords};
use laravel_rust_tenancy::migrations::TenantMigrations;
use laravel_rust_tenancy::provisioning::IfReady;
use laravel_rust_tenancy::resolvers::TenantFinder as _;
use laravel_rust_tenancy::{TenantKey, Tenants, tenancy, tenant_migration};
use lossy_proxy::{Gate, Lose, LossyProxy};
use support::Raw as PgConnection;
use support::{
    PREFIX, TestDriver, database_builder_on, database_url, driver, process_key, unique_key,
    url_or_unreachable, with_database, with_database_name,
};

async fn create_notes(tx: &mut laravel::db::Transaction<'_>) -> laravel::Result<()> {
    tx.query(support::q(
        "CREATE TABLE notes (id BIGINT PRIMARY KEY, body VARCHAR(100) NOT NULL)",
    ))
    .statement()
    .await?;
    Ok(())
}

fn prefixes(test: &str) -> [String; 2] {
    [format!("{PREFIX}rt_{test}_"), format!("{PREFIX}rp_{test}_")]
}

/// The client tools `tenants:backup` runs, from `TENANCY_TEST_PG_BIN` or
/// `TENANCY_TEST_MYSQL_BIN`, or on the `PATH`; `None` without them.
fn backup_tools() -> Option<BackupTools> {
    let (variable, names) = match driver() {
        TestDriver::MySql => ("TENANCY_TEST_MYSQL_BIN", ["mysqldump", "mysql"]),
        _ => ("TENANCY_TEST_PG_BIN", ["pg_dump", "pg_restore"]),
    };
    let directories: Vec<std::path::PathBuf> = match std::env::var_os(variable) {
        Some(directory) => vec![directory.into()],
        None => std::env::split_paths(&std::env::var_os("PATH")?).collect(),
    };
    let found = |name: &str| {
        let mut paths = directories.iter().map(|directory| directory.join(name));
        paths.find(|path| path.is_file())
    };
    let (dump, load) = (found(names[0])?, found(names[1])?);
    let mut tools = BackupTools::default();
    if driver() == TestDriver::MySql {
        (tools.mysqldump, tools.mysql) = (dump, load);
    } else {
        (tools.pg_dump, tools.pg_restore) = (dump, load);
    }
    Some(tools)
}

/// One process of the application, reaching the server through `server`.
fn process(test: &'static str, server: &str, central: &str) -> Application {
    database_builder_on(
        server,
        &with_database_name(server, central),
        move |config| {
            [config.database_prefix, config.pending_database_prefix] = prefixes(test);
            config.migration_lock_timeout = Duration::from_secs(10);
            config.pending_pool_size = usize::from(test.starts_with("pool"));
        },
    )
    .replace_env(laravel::config::Env::from_iter([
        ("APP_ENV", "testing"),
        (
            "APP_KEY",
            "base64:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=",
        ),
    ]))
    .with_config(|config, _env| {
        config.set(backup_tools().unwrap_or_default());
    })
    .with_migrations(default_tenant::migrations())
    .with_migrations(laravel_rust_tenancy::tenant_users::migrations())
    .with_migrations(laravel_rust_tenancy::pending::migrations())
    .with_services(|app| {
        app.instance(Tenants::new(TenantRecords));
        app.instance(TenantMigrations::new().add("create_notes", tenant_migration!(create_notes)));
    })
    .create()
}

/// `ours` loses connections; `theirs` is another process, straight to the same server.
async fn with_processes(
    test: &'static str,
    body: impl AsyncFnOnce(&Application, &Application, &LossyProxy, &Gate),
) {
    if driver() == TestDriver::Sqlite {
        return;
    }
    let Some(url) = database_url(test) else {
        return;
    };
    let name = format!("{PREFIX}{}", process_key(&format!("r10l_{test}")));
    let proxy = LossyProxy::start(&url);
    let gate = Gate::start(&proxy);
    let ours = process(test, &gate.url(&proxy.url(&url_or_unreachable())), &name);
    let theirs = process(test, &url_or_unreachable(), &name);
    let (running, other) = (theirs.clone(), theirs.clone());
    other
        .scope(async move || {
            with_database(&url, &name, async {
                running.command("migrate").await.assert_successful();
                let outcome = {
                    use futures_util::FutureExt as _;
                    std::panic::AssertUnwindSafe(Box::pin(body(&ours, &running, &proxy, &gate)))
                        .catch_unwind()
                        .await
                };
                gate.open();
                ours.scope(async || {
                    laravel::db::connection(support::CENTRAL)
                        .unwrap()
                        .disconnect();
                })
                .await;
                let (manager, admin) = support::admin_manager(&url);
                for name in databases(test).await {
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
        })
        .await;
}

async fn databases(test: &str) -> Vec<String> {
    let admin = support::admin_manager(&url_or_unreachable()).1.unwrap();
    let list = match driver() {
        TestDriver::Postgres => "SELECT datname::text AS name FROM pg_database",
        _ => "SELECT SCHEMA_NAME AS name FROM information_schema.SCHEMATA",
    };
    let names = admin.query(list).select().await.unwrap();
    admin.close().await;
    names
        .iter()
        .map(|row| row.try_get::<String>("name").unwrap())
        .filter(|name| prefixes(test).iter().any(|start| name.starts_with(start)))
        .collect()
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

/// A tenant is deleted. The server drops its database, and the reply is lost. Before our process
/// is connected again, another one provisions the tenant anew and it stores something. Our
/// process then sends `DROP DATABASE` again.
#[tokio::test]
async fn a_repeated_drop_leaves_a_database_made_since() {
    with_processes("redrop", async |ours, theirs, proxy, gate| {
        let key = unique_key("r");
        theirs
            .scope(async || {
                let tenant = TenantRecord::register(&key, "Acme").await.unwrap();
                Box::pin(tenants().await.provision(&tenant)).await.unwrap();
            })
            .await;

        gate.arm();
        proxy.lose(Lose::Reply, "drop database");
        let deleting = {
            let (ours, key) = (ours.clone(), key.clone());
            tokio::spawn(async move {
                ours.scope(async || {
                    Box::pin(tenants().await.deprovision(&record(&key).await)).await
                })
                .await
            })
        };
        gate.until_shut().await;

        let provisioned = theirs
            .scope(async || {
                let made = Box::pin(tenants().await.provision(&record(&key).await)).await;
                Box::pin(tenancy::run(&record(&key).await, async {
                    support::execute("INSERT INTO notes VALUES (1, 'the first new note')").await;
                }))
                .await
                .unwrap();
                laravel::db::connection("tenant_template")
                    .unwrap()
                    .disconnect();
                made
            })
            .await;
        gate.open();
        let _ = deleting
            .await
            .unwrap()
            .expect_err("the database there now isn't the one that was dropped");

        assert!(provisioned.unwrap().ready);
        assert!(
            databases("redrop")
                .await
                .iter()
                .any(|name| name.ends_with(&key)),
            "the second DROP DATABASE deleted the database another process had just made"
        );
    })
    .await;
}

/// The same with the drop on its own, as `tenants:drop-database --orphan` and the clean-up of a
/// failed provisioning run use it.
#[tokio::test]
async fn a_repeated_drop_on_its_own_leaves_a_database_made_since() {
    with_processes("bare", async |ours, _theirs, proxy, gate| {
        let name = format!("{}{}", prefixes("bare")[0], unique_key("d"));
        let direct = support::admin_manager(&url_or_unreachable()).0;
        direct.create(&name).await.unwrap();
        gate.arm();
        proxy.lose(Lose::Reply, "drop database");
        let dropping = {
            let (ours, name) = (ours.clone(), name.clone());
            tokio::spawn(async move {
                ours.scope(async || {
                    laravel_rust_tenancy::database::AnyDatabaseManager::from_config()
                        .unwrap()
                        .drop(&name)
                        .await
                })
                .await
            })
        };
        gate.until_shut().await;
        assert!(!direct.exists(&name).await.unwrap(), "the first drop ran");
        direct.create(&name).await.unwrap();
        gate.open();
        let _ = dropping
            .await
            .unwrap()
            .expect_err("the database there now isn't the one that was dropped");
        assert!(
            direct.exists(&name).await.unwrap(),
            "the second DROP DATABASE deleted a database made since"
        );
    })
    .await;
}

/// A drop the server never got isn't sent again either: it fails, and running it again works.
#[tokio::test]
async fn a_drop_that_never_ran_fails_and_can_be_run_again() {
    with_processes("undropped", async |ours, _theirs, proxy, _gate| {
        ours.scope(async || {
            let key = unique_key("u");
            let tenant = TenantRecord::register(&key, "Acme").await.unwrap();
            Box::pin(tenants().await.provision(&tenant)).await.unwrap();
            proxy.lose(Lose::Request, "drop database");
            let failed = Box::pin(tenants().await.deprovision(&record(&key).await))
                .await
                .unwrap_err();
            assert!(
                failed.to_string().contains("connection was lost"),
                "{failed}"
            );
            assert_eq!(databases("undropped").await.len(), 1);
            let report = Box::pin(tenants().await.deprovision(&record(&key).await))
                .await
                .unwrap();
            assert!(report.dropped);
            assert_eq!(databases("undropped").await.len(), 0);
        })
        .await;
    })
    .await;
}

/// What an operator can do with a tenant whose provisioning failed: each of these in turn, and
/// whether one of them left it ready or gone.
async fn recovers(theirs: &Application, key: &str) -> bool {
    for command in [
        format!("tenants:create-database --migrate --tenant={key}"),
        format!("tenants:migrate --tenant={key}"),
        format!("tenants:record-identity --tenant={key}"),
        format!("tenants:drop-database --tenant={key} --force"),
    ] {
        let ran = theirs.command(&command).await;
        if ran.exit_code() == 0 {
            return true;
        }
    }
    theirs
        .scope(async || {
            let resumed = Box::pin(
                tenants()
                    .await
                    .resume_provisioning(&record(key).await, IfReady::Refuse),
            )
            .await
            .map(drop);
            let deprovisioned = Box::pin(tenants().await.deprovision(&record(key).await))
                .await
                .map(drop);
            resumed.is_ok() || deprovisioned.is_ok()
        })
        .await
}

/// `CREATE DATABASE` ran and its reply is lost, and then the look at the new database fails too,
/// as when a server restarts. No command continues or drops a database without its marker
/// (R8-6), so the error must say to drop it by hand, and that must work.
#[tokio::test]
async fn a_lost_create_can_be_recovered_as_its_error_says() {
    with_processes("hint", async |ours, theirs, proxy, _gate| {
        let key = unique_key("h");
        proxy.lose(Lose::Reply, "create database");
        // The look at the new database's marker, and its repeat.
        let marker = match driver() {
            TestDriver::Postgres => "to_regclass",
            _ => "information_schema.tables",
        };
        proxy.lose_times(Lose::Request, marker, 2);
        let failed = ours
            .scope(async || {
                let tenant = TenantRecord::register(&key, "Acme").await.unwrap();
                Box::pin(tenants().await.provision(&tenant)).await
            })
            .await
            .unwrap_err();
        proxy.assert_lost(3);
        let failed = format!("{failed}");
        assert!(!recovers(theirs, &key).await, "R8-6 is fixed: say so");
        assert!(!failed.contains("tenants:create-database"), "{failed}");
        assert!(failed.contains("drop it as the server's admin"), "{failed}");

        let direct = support::admin_manager(&url_or_unreachable()).0;
        for name in databases("hint").await {
            direct.drop(&name).await.unwrap();
        }
        theirs
            .scope(async || {
                let made = Box::pin(tenants().await.provision(&record(&key).await)).await;
                assert!(made.unwrap().ready);
            })
            .await;
    })
    .await;
}

/// A migration cancelled at any moment leaves no lock behind: the next one gets it.
#[tokio::test]
async fn a_cancelled_migration_leaves_no_lock() {
    with_processes("cancel", async |_ours, theirs, _proxy, _gate| {
        let key = unique_key("x");
        theirs
            .scope(async || {
                let tenant = TenantRecord::register(&key, "Acme").await.unwrap();
                Box::pin(tenants().await.provision(&tenant)).await.unwrap();
            })
            .await;
        for n in 0..80_u64 {
            let migrating = {
                let (theirs, key) = (theirs.clone(), key.clone());
                tokio::spawn(async move {
                    theirs
                        .command(&format!("tenants:migrate --tenant={key}"))
                        .await
                        .exit_code()
                })
            };
            tokio::time::sleep(Duration::from_micros(n * 400)).await;
            migrating.abort();
            let _ = migrating.await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        if driver() == TestDriver::Postgres {
            let left = laravel::db::connection(support::CENTRAL)
                .unwrap()
                .query(
                    "SELECT count(*) FROM pg_locks l JOIN pg_database d ON d.oid = l.database \
                     WHERE l.locktype = 'advisory' AND d.datname LIKE 'tenancy\\_test\\_rt\\_cancel%'",
                )
                .scalar::<i64>()
                .await
                .unwrap();
            assert_eq!(left, Some(0), "sessions still hold the migration lock");
        }
        let started = std::time::Instant::now();
        theirs
            .command(&format!("tenants:migrate --tenant={key}"))
            .await
            .assert_successful();
        assert!(started.elapsed() < Duration::from_secs(3));
    })
    .await;
}

/// Two processes provision one tenant at once, one of them losing the reply to its nth
/// statement: one database, its identity on the row, served; or nothing, and it works again.
#[tokio::test]
async fn two_provisioners_racing_with_lost_replies_agree() {
    with_processes("race", async |ours, theirs, proxy, _gate| {
        for n in 0..45 {
            let key = unique_key("w");
            let tenant = theirs
                .scope(async || TenantRecord::register(&key, "Acme").await.unwrap())
                .await;
            let provision = |app: &Application| {
                let (app, tenant) = (app.clone(), tenant.clone());
                tokio::spawn(async move {
                    app.scope(async || Box::pin(tenants().await.provision(&tenant)).await)
                        .await
                })
            };
            proxy.take_lost();
            proxy.lose_nth(Lose::Reply, n);
            let first = provision(ours);
            tokio::time::sleep(Duration::from_millis(u64::try_from(n % 9).unwrap() * 4)).await;
            let second = provision(theirs);
            let (first, second) = (first.await.unwrap(), second.await.unwrap());
            let lost = proxy.take_lost();
            let state = format!(
                "after losing {lost:?}: ours {:?}, theirs {:?}",
                first.as_ref().map(|r| r.ready).map_err(ToString::to_string),
                second
                    .as_ref()
                    .map(|r| r.ready)
                    .map_err(ToString::to_string)
            );
            let served = theirs
                .scope(async || {
                    Box::pin(tenancy::run(&record(&key).await, async {
                        laravel::db::table("notes").count().await
                    }))
                    .await
                })
                .await;
            let served = matches!(served, Ok(Ok(0)));
            assert!(!(first.is_ok() && second.is_ok()), "both made it, {state}");
            if first.is_ok() || second.is_ok() {
                assert!(served, "told it's ready, and it isn't served: {state}");
            } else {
                assert!(served || recovers(theirs, &key).await, "stuck, {state}");
            }
        }
    })
    .await;
}

/// `command`'s exit code and everything it said.
async fn run(app: &Application, command: &str) -> (u8, String) {
    let ran = app.command(command).await;
    let said = format!("{}{}", ran.output(), ran.error_output());
    (ran.exit_code(), said)
}

async fn provisioned(app: &Application, key: &str) {
    app.scope(async || {
        let tenant = TenantRecord::register(key, "Acme").await.unwrap();
        Box::pin(tenants().await.provision(&tenant)).await.unwrap();
    })
    .await;
}

/// Whether the tenant is served, and its notes.
async fn served(app: &Application, key: &str) -> Result<u64, String> {
    app.scope(async || {
        let tenant = record(key).await;
        let count = Box::pin(tenancy::run(&tenant, async {
            laravel::db::table("notes").count().await
        }))
        .await;
        laravel::db::connection("tenant_template")
            .unwrap()
            .disconnect();
        match count {
            Ok(Ok(count)) => Ok(count),
            Ok(Err(error)) | Err(error) => Err(error.to_string()),
        }
    })
    .await
}

async fn is_down(app: &Application, key: &str) -> bool {
    app.scope(async || {
        let entry = tenants()
            .await
            .find(&TenantKey::parse(key).unwrap())
            .await
            .unwrap()
            .unwrap();
        laravel_rust_tenancy::maintenance::status(&entry)
            .await
            .unwrap()
            .is_some()
    })
    .await
}

/// `tenants:migrate-fresh` on a tenant that is down, and its `DROP DATABASE` never reaches the
/// server. "Run it again", says `docs/database/connections.md`.
#[tokio::test]
async fn a_fresh_whose_drop_never_ran_can_be_run_again() {
    with_processes("fresh", async |ours, theirs, proxy, _gate| {
        let key = unique_key("f");
        provisioned(ours, &key).await;
        assert_eq!(
            run(ours, &format!("tenants:down --tenant={key}")).await.0,
            0
        );
        proxy.lose(Lose::Request, "drop database");
        let fresh = format!("tenants:migrate-fresh --tenant={key} --force");
        assert_ne!(run(ours, &fresh).await.0, 0);
        proxy.assert_lost(1);
        let (again, said) = run(theirs, &fresh).await;
        assert_eq!(again, 0, "it can't be run again: {said}");
        assert!(is_down(theirs, &key).await, "the tenant is up");
        assert_eq!(
            run(theirs, &format!("tenants:up --tenant={key}")).await.0,
            0
        );
        assert_eq!(served(theirs, &key).await, Ok(0));
    })
    .await;
}

/// The same, and the server gets to the drop just after it was looked for. The maintenance state
/// was in the database and nowhere else, so running it again can't keep it: the error says so.
#[tokio::test]
async fn known_limit_a_fresh_whose_drop_ran_late_forgets_the_maintenance() {
    with_processes("late", async |ours, theirs, proxy, _gate| {
        let key = unique_key("l");
        provisioned(ours, &key).await;
        assert_eq!(
            run(ours, &format!("tenants:down --tenant={key}")).await.0,
            0
        );
        proxy.lose(Lose::Request, "drop database");
        let fresh = format!("tenants:migrate-fresh --tenant={key} --force");
        let (failed, said) = run(ours, &fresh).await;
        assert_ne!(failed, 0);
        let down = format!("tenants:down --tenant={key}");
        assert!(
            said.contains(&down),
            "it doesn't say to run `{down}`: {said}"
        );
        let direct = support::admin_manager(&url_or_unreachable()).0;
        for name in databases("late").await {
            direct.drop(&name).await.unwrap();
        }
        assert_eq!(run(theirs, &fresh).await.0, 0);
        assert!(
            !is_down(theirs, &key).await,
            "it's kept now: change the documentation"
        );
        assert_eq!(run(theirs, &down).await.0, 0);
        assert!(is_down(theirs, &key).await);
    })
    .await;
}

/// A deprovision whose drop runs late, an orphan's whose drop never runs, and a failed
/// provisioning's clean-up whose drop never runs: each can be finished with a command.
#[tokio::test]
async fn other_lost_drops_can_be_finished() {
    with_processes("finish", async |ours, theirs, proxy, _gate| {
        let direct = support::admin_manager(&url_or_unreachable()).0;
        // Late.
        let key = unique_key("a");
        provisioned(ours, &key).await;
        let drop = format!("tenants:drop-database --tenant={key} --force");
        proxy.lose(Lose::Request, "drop database");
        assert_ne!(run(ours, &drop).await.0, 0);
        for name in databases("finish").await {
            direct.drop(&name).await.unwrap();
        }
        assert_eq!(run(theirs, &drop).await.0, 0);
        assert_eq!(
            run(
                theirs,
                &format!("tenants:create-database --migrate --tenant={key}")
            )
            .await
            .0,
            0
        );
        assert_eq!(run(theirs, &drop).await.0, 0);

        // An orphan.
        let key = unique_key("b");
        provisioned(ours, &key).await;
        theirs
            .scope(async || {
                laravel::db::connection(support::CENTRAL)
                    .unwrap()
                    .table("tenants")
                    .filter(laravel::db::col("key").eq(key.as_str()))
                    .delete()
                    .await
                    .unwrap();
            })
            .await;
        let drop = format!("tenants:drop-database --tenant={key} --orphan --force");
        proxy.lose(Lose::Request, "drop database");
        assert_ne!(run(ours, &drop).await.0, 0);
        assert_eq!(run(theirs, &drop).await.0, 0);
        assert_eq!(databases("finish").await, Vec::<String>::new());

        // A failed provisioning.
        let key = unique_key("c");
        proxy.lose(Lose::Request, "create table notes");
        proxy.lose(Lose::Request, "drop database");
        let failed = ours
            .scope(async || {
                let tenant = TenantRecord::register(&key, "Acme").await.unwrap();
                Box::pin(tenants().await.provision(&tenant)).await
            })
            .await
            .unwrap_err();
        proxy.assert_lost(4);
        assert_eq!(databases("finish").await.len(), 1);
        assert!(recovers(theirs, &key).await, "stuck: {failed}");
        assert_eq!(
            run(
                theirs,
                &format!("tenants:create-database --migrate --tenant={key}")
            )
            .await
            .0,
            0
        );
        assert_eq!(served(theirs, &key).await, Ok(0));
    })
    .await;
}

/// PostgreSQL. A claim can't rename its pending database (a monitoring session is connected), so
/// it discards it, and that `DROP DATABASE` is lost. Its row stays, so a command can drop it.
#[tokio::test]
async fn a_pending_database_whose_drop_is_lost_can_be_cleared() {
    if driver() != TestDriver::Postgres {
        return;
    }
    with_processes("pool", async |ours, theirs, proxy, _gate| {
        assert_eq!(run(ours, "tenants:pending-create 1").await.0, 0);
        let pending = databases("pool").await.pop().unwrap();
        let mut url = url::Url::parse(&url_or_unreachable()).unwrap();
        url.set_path(&pending);
        // Another session on it, as a monitoring tool has.
        let monitor = PgConnection::connect(url.as_str()).await.unwrap();
        proxy.lose(Lose::Request, "drop database");
        let key = unique_key("p");
        let claimed = ours
            .scope(async || {
                let tenant = TenantRecord::register(&key, "Acme").await.unwrap();
                Box::pin(tenants().await.provision_from_pending(&tenant)).await
            })
            .await;
        assert!(!claimed.unwrap().from_pool);
        proxy.assert_lost(1);
        std::mem::drop(monitor);
        let left = |databases: Vec<String>| databases.contains(&pending);
        assert!(left(databases("pool").await), "it wasn't lost");
        // Not without `--stale`: a claim may still be running.
        assert_eq!(run(theirs, "tenants:pending-clear").await.0, 0);
        assert!(left(databases("pool").await));
        assert_eq!(run(theirs, "tenants:pending-clear --stale=0").await.0, 0);
        assert!(
            !left(databases("pool").await),
            "no command drops {pending}, and no row records it"
        );
    })
    .await;
}

/// A restore whose `DROP DATABASE` never ran. What it says about the tenant's database must be so.
#[tokio::test]
async fn a_restore_whose_drop_never_ran_says_what_is_there() {
    if backup_tools().is_none() {
        eprintln!("skipped: no backup tools for {:?}", driver());
        return;
    }
    with_processes("restore", async |ours, theirs, proxy, _gate| {
        let key = unique_key("s");
        provisioned(ours, &key).await;
        let dir = std::env::temp_dir().join(format!("tenancy_test_r10m_{key}"));
        let backed_up = run(
            ours,
            &format!("tenants:backup --tenant={key} --to={}", dir.display()),
        )
        .await;
        assert_eq!(backed_up.0, 0);
        let file = dir.join(format!(
            "{key}.{}",
            if driver() == TestDriver::Postgres {
                "pgdump"
            } else {
                "sql"
            }
        ));
        let restore = format!(
            "tenants:restore --tenant={key} --from={} --force",
            file.display()
        );
        // On PostgreSQL the first drop may be of a scratch database left behind: there is none.
        proxy.lose(Lose::Request, "drop database");
        let (code, said) = run(ours, &restore).await;
        proxy.assert_lost(1);
        let now = served(theirs, &key).await;
        let again = run(theirs, &restore).await.0;
        std::fs::remove_dir_all(&dir).unwrap();
        assert_ne!(code, 0);
        assert_eq!(again, 0, "it can't be run again");
        assert!(
            now.is_err() || !said.contains("The tenant's database was dropped"),
            "it's intact and served ({now:?})"
        );
    })
    .await;
}
