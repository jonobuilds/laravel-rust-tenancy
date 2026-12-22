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
use laravel_rust_tenancy::database::TenantDatabaseManager as _;
use laravel_rust_tenancy::default_tenant::{self, TenantRecord, TenantRecords};
use laravel_rust_tenancy::migrations::TenantMigrations;
use laravel_rust_tenancy::provisioning::IfReady;
use laravel_rust_tenancy::resolvers::TenantFinder as _;
use laravel_rust_tenancy::{TenantKey, Tenants, tenancy, tenant_migration};
use lossy_proxy::{Gate, Lose, LossyProxy};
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

/// One process of the application, reaching the server through `server`.
fn process(test: &'static str, server: &str, central: &str) -> Application {
    database_builder_on(
        server,
        &with_database_name(server, central),
        move |config| {
            [config.database_prefix, config.pending_database_prefix] = prefixes(test);
            config.migration_lock_timeout = Duration::from_secs(10);
        },
    )
    .with_migrations(default_tenant::migrations())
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

/// `CREATE DATABASE` ran, its reply is lost, and the server can't be reached for longer than a
/// connection may take, so the second try fails as well. The same state as a run killed before
/// its marker: `docs/project/known-limits.md`, R8-6. Not a new finding.
#[tokio::test]
#[ignore = "R8-6, a documented limit: a database without its marker can't be continued"]
async fn a_lost_create_before_an_outage_can_be_recovered() {
    with_processes("outage", async |ours, theirs, proxy, gate| {
        let key = unique_key("o");
        gate.arm();
        proxy.lose(Lose::Reply, "create database");
        let failed = ours
            .scope(async || {
                let tenant = TenantRecord::register(&key, "Acme").await.unwrap();
                Box::pin(tenants().await.provision(&tenant)).await
            })
            .await;
        gate.open();
        assert!(failed.is_err());
        assert!(
            recovers(theirs, &key).await,
            "no command or call recovers the tenant: its database must be dropped by hand"
        );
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
