//! Review 10: creating and dropping tenants' databases when a connection is lost while another
//! process works. PostgreSQL and MySQL only: SQLite has no connection to lose.

#![cfg(feature = "default-tenant")]
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

#[path = "support/lossy_proxy.rs"]
mod lossy_proxy;
mod support;

use std::io::Write as _;
use std::time::Duration;

use laravel::Application;
use laravel::testing::MakesConsoleRequests as _;
use laravel_rust_tenancy::backup::BackupTools;
use laravel_rust_tenancy::database::TenantDatabaseManager as _;
use laravel_rust_tenancy::default_tenant::{self, TenantRecord, TenantRecords};
use laravel_rust_tenancy::migrations::TenantMigrations;
use laravel_rust_tenancy::provisioning::IfReady;
use laravel_rust_tenancy::resolvers::TenantFinder;
use laravel_rust_tenancy::{StoredIdentity, TenantKey, Tenants, tenancy, tenant_migration};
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

/// The server whose test role may create roles.
const ROLES_VAR: &str = "TENANCY_TEST_ROLES_URL";

/// Whether `test`'s tenants have accounts of their own: `users_…` on MySQL, `roles_…` on
/// PostgreSQL.
fn has_accounts(test: &str) -> bool {
    test.starts_with("users_") || test.starts_with("roles_")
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

/// The server `test` runs on, or `None` when it's skipped.
fn server_of(test: &str) -> Option<String> {
    let needs = if test.starts_with("roles_") {
        Some(TestDriver::Postgres)
    } else if test.starts_with("users_") {
        Some(TestDriver::MySql)
    } else {
        None
    };
    // SQLite has no connection to lose: only the tests named for it run there.
    if driver() == TestDriver::Sqlite && test.starts_with("lite") {
        return database_url(test);
    }
    if driver() == TestDriver::Sqlite || needs.is_some_and(|needs| needs != driver()) {
        return None;
    }
    if needs != Some(TestDriver::Postgres) {
        return database_url(test);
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

/// Drop the accounts `test`'s tenants have left.
async fn drop_accounts(test: &str, admin: &laravel::db::Connection) {
    let left: Vec<String> = if driver() == TestDriver::MySql {
        let users = support::leftover_mysql_users(admin).await;
        let ours = users
            .into_iter()
            .filter(|(user, _)| user.starts_with(&user_prefix(test)));
        ours.map(|(user, host)| format!("USER IF EXISTS `{user}`@`{host}`"))
            .collect()
    } else {
        let roles = admin
            .query(
                "SELECT rolname::text AS name FROM pg_roles WHERE starts_with(rolname, $1::text) \
                 ORDER BY length(rolname) DESC, rolname",
            )
            .bind(user_prefix(test))
            .select()
            .await
            .unwrap();
        roles
            .iter()
            .map(|row| format!("ROLE \"{}\"", row.try_get::<String>("name").unwrap()))
            .collect()
    };
    for account in left {
        let drop = laravel::db::AssertSqlSafe(format!("DROP {account}"));
        let _ = admin.query(drop).unprepared().await;
    }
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

/// A tenant whose row has no place for a database identity.
#[derive(Clone, Debug)]
struct Untracked(TenantRecord);

impl laravel_rust_tenancy::Tenant for Untracked {
    fn tenant_key(&self) -> String {
        self.0.tenant_key()
    }

    fn database_identity(&self) -> StoredIdentity {
        StoredIdentity::Untracked
    }
}

struct UntrackedRecords;

impl TenantFinder for UntrackedRecords {
    type Tenant = Untracked;

    async fn find(&self, key: &TenantKey) -> laravel::Result<Option<Untracked>> {
        Ok(TenantRecords.find(key).await?.map(Untracked))
    }

    async fn chunk(
        &self,
        after: Option<&TenantKey>,
        limit: std::num::NonZeroUsize,
    ) -> laravel::Result<Vec<Untracked>> {
        let records = TenantRecords.chunk(after, limit).await?;
        Ok(records.into_iter().map(Untracked).collect())
    }
}

/// Whether the tenants of the test, or the tenant with the key, store no identity.
fn is_untracked(name: &str) -> bool {
    name.starts_with("loose")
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
            if test.ends_with("_files") {
                config.delete_storage_on_deprovision = vec!["files".into()];
            }
            if has_accounts(test) {
                config.tenant_database_users = true;
                config.tenant_user_prefix = user_prefix(test);
                config.mysql_tenant_user_host = "%".into();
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
    .with_config(move |config, _env| {
        config.set(backup_tools().unwrap_or_default());
        let files = support::sqlite_dir().join(format!("review10_{test}_disk"));
        let files = laravel::config::filesystems::LocalDisk::new(files.to_str().unwrap());
        config.filesystems.add_disk("files", files);
    })
    .with_migrations(default_tenant::migrations())
    .with_migrations(laravel_rust_tenancy::tenant_users::migrations())
    .with_migrations(laravel_rust_tenancy::pending::migrations())
    .with_services(move |app| {
        app.instance(if is_untracked(test) {
            Tenants::new(UntrackedRecords)
        } else {
            Tenants::new(TenantRecords)
        });
        app.instance(TenantMigrations::new().add("create_notes", tenant_migration!(create_notes)));
    })
    .create()
}

/// `ours` loses connections; `theirs` is another process, straight to the same server.
async fn with_processes(
    test: &'static str,
    body: impl AsyncFnOnce(&Application, &Application, &LossyProxy, &Gate),
) {
    with_rivals(test, async |ours, _, (proxy, gate), (_, direct)| {
        body(ours, direct, proxy, gate).await;
    })
    .await;
}

/// `ours` and `theirs` are two processes, each behind a proxy of its own. The last application is
/// a third, straight to the same server.
async fn with_rivals(
    test: &'static str,
    body: impl AsyncFnOnce(
        &Application,
        &Application,
        (&LossyProxy, &Gate),
        (&LossyProxy, &Application),
    ),
) {
    let Some(url) = server_of(test) else {
        return;
    };
    let name = format!("{PREFIX}{}", process_key(&format!("r10l_{test}")));
    let proxy = LossyProxy::start(&url);
    let gate = Gate::start(&proxy);
    let ours = process(test, &gate.url(&proxy.url(&url)), &name);
    let other_proxy = LossyProxy::start(&url);
    let theirs = process(test, &other_proxy.url(&url), &name);
    let direct = process(test, &url, &name);
    let (running, other) = (direct.clone(), direct.clone());
    other
        .scope(async move || {
            with_database(&url, &name, async {
                running.command("migrate").await.assert_successful();
                let outcome = {
                    use futures_util::FutureExt as _;
                    std::panic::AssertUnwindSafe(Box::pin(body(
                        &ours,
                        &theirs,
                        (&proxy, &gate),
                        (&other_proxy, &running),
                    )))
                    .catch_unwind()
                    .await
                };
                gate.open();
                proxy.let_go();
                other_proxy.let_go();
                for app in [&ours, &theirs] {
                    app.scope(async || {
                        laravel::db::connection(support::CENTRAL)
                            .unwrap()
                            .disconnect();
                    })
                    .await;
                }
                let (manager, admin) = support::admin_manager(&url);
                for name in databases(test).await {
                    let _ = manager.drop(&name).await;
                }
                if let Some(admin) = admin {
                    if has_accounts(test) {
                        drop_accounts(test, &admin).await;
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

async fn databases(test: &str) -> Vec<String> {
    let url = server_of(test).expect("a test that runs has a server");
    let Some(admin) = support::admin_manager(&url).1 else {
        let files = std::fs::read_dir(support::sqlite_dir()).unwrap();
        return files
            .filter_map(|file| {
                let name = file.ok()?.file_name().into_string().ok()?;
                name.strip_suffix(".sqlite").map(str::to_owned)
            })
            .filter(|name| prefixes(test).iter().any(|start| name.starts_with(start)))
            .collect();
    };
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
/// has looked whether it ran, another one provisions the tenant anew and it stores something. Our
/// process must not send `DROP DATABASE` again, nor say that nothing has the name.
#[tokio::test]
async fn a_repeated_drop_leaves_a_database_made_since() {
    with_processes("redrop", async |ours, theirs, proxy, _gate| {
        let key = unique_key("r");
        theirs
            .scope(async || {
                let tenant = TenantRecord::register(&key, "Acme").await.unwrap();
                Box::pin(tenants().await.provision(&tenant)).await.unwrap();
            })
            .await;

        let dropping = proxy.hold("drop database");
        let deleting = {
            let (ours, key) = (ours.clone(), key.clone());
            tokio::spawn(async move {
                ours.scope(async || {
                    Box::pin(tenants().await.deprovision(&record(&key).await)).await
                })
                .await
            })
        };
        assert!(dropping.reached().await);
        let looks = proxy.hold(match driver() {
            TestDriver::Postgres => "from pg_database where datname",
            _ => "from information_schema.schemata where schema_name",
        });
        dropping.abandon();
        dropping.release();
        assert!(looks.reached().await);
        let dropped = async {
            while databases("redrop")
                .await
                .iter()
                .any(|name| name.ends_with(&key))
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), dropped)
            .await
            .expect("the server ran the drop");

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
        looks.release();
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
            // Both processes' connections to it go too. With every tenant's kept, the server runs
            // out of them.
            run(
                theirs,
                &format!("tenants:drop-database --tenant={key} --force"),
            )
            .await;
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
        if is_untracked(key) {
            let tenant = Untracked(tenant);
            Box::pin(tenants().await.provision(&tenant)).await.unwrap();
        } else {
            Box::pin(tenants().await.provision(&tenant)).await.unwrap();
        }
    })
    .await;
}

/// `work` as the tenant.
async fn as_tenant<T>(key: &str, work: impl Future<Output = T>) -> laravel::Result<T> {
    let tenant = record(key).await;
    if is_untracked(key) {
        Box::pin(tenancy::run(&Untracked(tenant), work)).await
    } else {
        Box::pin(tenancy::run(&tenant, work)).await
    }
}

/// Whether the tenant is served, and its notes.
async fn served(app: &Application, key: &str) -> Result<u64, String> {
    app.scope(async || {
        let count = as_tenant(key, async { laravel::db::table("notes").count().await }).await;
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
        let lost = run(ours, &drop).await;
        assert_ne!(lost.0, 0, "{}", lost.1);
        println!("{}", lost.1);
        proxy.assert_lost(1);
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

/// Use the tenant: one row in its database.
async fn note(app: &Application, key: &str) -> Result<(), String> {
    app.scope(async || {
        let ran = as_tenant(key, async {
            let id = laravel::db::table("notes").count().await? + 1;
            laravel::db::default_connection()?
                .query(support::q("INSERT INTO notes VALUES ($1, 'written since')"))
                .bind(i64::try_from(id).unwrap())
                .statement()
                .await
        })
        .await;
        laravel::db::connection("tenant_template")
            .unwrap()
            .disconnect();
        ran.and_then(|wrote| wrote)
            .map(drop)
            .map_err(|error| error.to_string())
    })
    .await
}

/// A backup of the tenant in a directory of its own, and the command that restores it.
async fn backed_up(app: &Application, key: &str) -> (std::path::PathBuf, String) {
    let dir = std::env::temp_dir().join(format!("tenancy_test_r10d_{key}"));
    let made = run(
        app,
        &format!("tenants:backup --tenant={key} --to={}", dir.display()),
    )
    .await;
    assert_eq!(made.0, 0, "{}", made.1);
    let kind = match driver() {
        TestDriver::Postgres => "pgdump",
        _ => "sql",
    };
    let file = dir.join(format!("{key}.{kind}"));
    let restore = format!(
        "tenants:restore --tenant={key} --from={} --force",
        file.display()
    );
    (dir, restore)
}

/// `first`, run by a process whose `DROP DATABASE` is held on its way to the server. Meanwhile
/// another process runs `then`, all of it, and the tenant is used. Once the first one's drop has
/// been let go, what was written is still there, or the second process was refused.
async fn a_held_drop(
    (ours, theirs, proxy): (&Application, &Application, &LossyProxy),
    key: &str,
    first: &str,
    then: &[String],
) {
    let held = proxy.hold("drop database");
    let first = {
        let (ours, first) = (ours.clone(), first.to_owned());
        tokio::spawn(async move { run(&ours, &first).await })
    };
    assert!(held.reached().await, "nothing was dropped");
    let mut said = Vec::new();
    let mut done = true;
    for command in then {
        let (code, words) = run(theirs, command).await;
        done &= code == 0;
        said.push(words);
    }
    let wrote = if done {
        note(theirs, key).await
    } else {
        Err("refused".to_owned())
    };
    held.release();
    let first = first.await.unwrap();
    let now = served(theirs, key).await;
    assert!(
        wrote.is_err() || now == Ok(1),
        "the first run dropped what was made since: {now:?}\nthe first: {first:?}\nthe second: {said:#?}"
    );
    assert_eq!(first.0, 0, "the first run had the lock: {}", first.1);
    assert!(
        said.iter().any(|said| said.contains("another process is")),
        "the second doesn't say why: {said:#?}"
    );
}

/// Two `tenants:migrate-fresh`. The second would finish the first's drop, make the database anew
/// and be done; then the first's `DROP DATABASE` would delete it.
#[tokio::test]
async fn a_second_fresh_isnt_undone_by_the_firsts_drop() {
    with_processes("two", async |ours, theirs, proxy, _gate| {
        let key = unique_key("f");
        provisioned(theirs, &key).await;
        let fresh = format!("tenants:migrate-fresh --tenant={key} --force");
        let then = [fresh.clone()];
        a_held_drop((ours, theirs, proxy), &key, &fresh, &then).await;
    })
    .await;
}

/// [`a_second_fresh_isnt_undone_by_the_firsts_drop`], with an account per tenant.
async fn a_second_fresh_with_accounts(test: &'static str) {
    with_processes(test, async |ours, theirs, proxy, _gate| {
        let key = unique_key("u");
        provisioned(theirs, &key).await;
        let fresh = format!("tenants:migrate-fresh --tenant={key} --force");
        let then = [fresh.clone()];
        a_held_drop((ours, theirs, proxy), &key, &fresh, &then).await;
    })
    .await;
}

#[tokio::test]
async fn a_second_fresh_isnt_undone_by_the_firsts_drop_with_mysql_users() {
    Box::pin(a_second_fresh_with_accounts("users_a")).await;
}

#[tokio::test]
async fn a_second_fresh_isnt_undone_by_the_firsts_drop_with_postgres_roles() {
    Box::pin(a_second_fresh_with_accounts("roles_a")).await;
}

/// The second process drops the database with `tenants:drop-database` and makes it again.
#[tokio::test]
async fn a_database_made_after_a_drop_isnt_dropped_by_an_older_fresh() {
    with_processes("older", async |ours, theirs, proxy, _gate| {
        let key = unique_key("o");
        provisioned(theirs, &key).await;
        let fresh = format!("tenants:migrate-fresh --tenant={key} --force");
        let then = [
            format!("tenants:drop-database --tenant={key} --force"),
            format!("tenants:create-database --migrate --tenant={key}"),
        ];
        a_held_drop((ours, theirs, proxy), &key, &fresh, &then).await;
    })
    .await;
}

/// Two restores of one tenant, and a restore with a `tenants:migrate-fresh` at the same time.
#[tokio::test]
async fn a_restore_doesnt_drop_what_another_command_made() {
    if backup_tools().is_none() {
        eprintln!("skipped: no backup tools for {:?}", driver());
        return;
    }
    with_processes("restores", async |ours, theirs, proxy, _gate| {
        for again in [true, false] {
            let key = unique_key("s");
            provisioned(theirs, &key).await;
            let (dir, restore) = backed_up(theirs, &key).await;
            let then = [if again {
                restore.clone()
            } else {
                format!("tenants:migrate-fresh --tenant={key} --force")
            }];
            a_held_drop((ours, theirs, proxy), &key, &restore, &then).await;
            std::fs::remove_dir_all(&dir).unwrap();
        }
    })
    .await;
}

/// PostgreSQL loads a restore into a database of its own first. When the tenant's then can't be
/// dropped, that copy of its data is left, and the error says so.
#[tokio::test]
async fn a_restore_whose_drop_failed_names_the_copy_it_leaves() {
    if driver() != TestDriver::Postgres || backup_tools().is_none() {
        return;
    }
    with_processes("leftover", async |ours, theirs, proxy, _gate| {
        let key = unique_key("c");
        provisioned(theirs, &key).await;
        let (dir, restore) = backed_up(theirs, &key).await;
        proxy.lose(Lose::Request, "drop database");
        let (code, said) = run(ours, &restore).await;
        std::fs::remove_dir_all(&dir).unwrap();
        assert_ne!(code, 0, "{said}");
        for left in databases("leftover").await {
            assert!(
                left.ends_with(&key) || said.contains(&left),
                "{left} is left, unmentioned: {said}"
            );
        }
        assert_eq!(served(theirs, &key).await, Ok(0));
    })
    .await;
}

/// The connection is lost with the `DROP DATABASE` still on its way: the process that sent it
/// gives up, and the server gets it later. Another process that runs `tenants:migrate-fresh`
/// meanwhile waits until the server is done with that session.
async fn a_drop_that_arrives_late(test: &'static str) {
    with_processes(test, async |ours, theirs, proxy, _gate| {
        let key = unique_key("l");
        provisioned(theirs, &key).await;
        let fresh = format!("tenants:migrate-fresh --tenant={key} --force");
        let held = proxy.hold("drop database");
        let first = {
            let (ours, fresh) = (ours.clone(), fresh.clone());
            tokio::spawn(async move { run(&ours, &fresh).await })
        };
        assert!(held.reached().await, "nothing was dropped");
        held.abandon();
        let first = first.await.unwrap();
        assert_ne!(first.0, 0, "its drop hasn't run: {}", first.1);

        // Without the lock this one is done long before the drop arrives.
        let second = async {
            let ran = run(theirs, &fresh).await;
            (ran, note(theirs, &key).await)
        };
        let mut second = std::pin::pin!(second);
        let early = tokio::time::timeout(Duration::from_secs(3), &mut second).await;
        held.release();
        let ((code, said), wrote) = match early {
            Ok(done) => done,
            Err(_) => second.await,
        };
        assert_eq!(code, 0, "{said}");
        wrote.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(served(theirs, &key).await, Ok(1), "the late drop took it");
    })
    .await;
}

#[tokio::test]
async fn a_drop_that_arrives_late_doesnt_take_the_next_database() {
    Box::pin(a_drop_that_arrives_late("arrives")).await;
}

#[tokio::test]
async fn a_drop_that_arrives_late_doesnt_take_the_next_database_with_mysql_users() {
    Box::pin(a_drop_that_arrives_late("users_b")).await;
}

#[tokio::test]
async fn a_drop_that_arrives_late_doesnt_take_the_next_database_with_postgres_roles() {
    Box::pin(a_drop_that_arrives_late("roles_b")).await;
}

/// PostgreSQL shows every role the locks that are held and how sessions are named, and a tenant's
/// role may connect to `postgres`. Whatever one copies from a drop, it can't hold up another
/// tenant's.
#[tokio::test]
async fn a_tenant_cant_hold_up_another_tenants_drop_with_postgres_roles() {
    with_processes("roles_c", async |ours, theirs, proxy, _gate| {
        let (tenant, other) = (unique_key("t"), unique_key("o"));
        for key in [&tenant, &other] {
            provisioned(theirs, key).await;
        }
        let url = server_of("roles_c").unwrap();
        let held = proxy.hold("drop database");
        let first = {
            let (ours, other) = (ours.clone(), other.clone());
            tokio::spawn(async move {
                run(
                    &ours,
                    &format!("tenants:migrate-fresh --tenant={other} --force"),
                )
                .await
            })
        };
        assert!(held.reached().await, "nothing was dropped");
        let watching = support::admin_manager(&url).1.unwrap();
        let mark = watching
            .query(
                "SELECT application_name FROM pg_stat_activity \
                 WHERE application_name LIKE 'tenancy_drop:%' AND usename = current_user",
            )
            .scalar::<String>()
            .await
            .unwrap()
            .expect("the session that drops is marked");
        let keys = watching
            .query(
                "SELECT ((classid::bigint << 32) | objid::bigint) AS key FROM pg_locks \
                 WHERE locktype = 'advisory'",
            )
            .select()
            .await
            .unwrap();
        let keys: Vec<i64> = keys.iter().map(|row| row.try_get("key").unwrap()).collect();
        watching.close().await;
        held.release();
        let first = first.await.unwrap();
        assert_eq!(first.0, 0, "{}", first.1);

        let (role, password) = theirs
            .scope(async || {
                let row = laravel::db::connection(support::CENTRAL)
                    .unwrap()
                    .query(
                        "SELECT username, password FROM tenant_database_users \
                         WHERE tenant_key = $1::text",
                    )
                    .bind(tenant.clone())
                    .select_one()
                    .await
                    .unwrap()
                    .unwrap();
                let password: String = row.try_get("password").unwrap();
                (
                    row.try_get::<String>("username").unwrap(),
                    laravel::crypt::decrypt_string(&password).unwrap(),
                )
            })
            .await;
        let database = format!("{}{tenant}", prefixes("roles_c")[0]);
        let mut copies = Vec::new();
        for database in [support::url_database(&url), database] {
            let login = support::url_logging_in(&url, &database, &role, &password);
            let Ok(copy) = PgConnection::connect(&login).await else {
                continue; // Closed to it on this server.
            };
            copy.run(format!("SET application_name = '{mark}'"))
                .await
                .unwrap();
            for key in &keys {
                copy.run(format!("SELECT pg_try_advisory_lock({key})"))
                    .await
                    .unwrap();
            }
            copies.push(copy);
        }
        assert!(!copies.is_empty(), "the tenant can't log in anywhere");
        let drop = format!("tenants:drop-database --tenant={other} --force");
        let dropped = run(theirs, &drop).await;
        assert_eq!(dropped.0, 0, "the tenant held it up: {}", dropped.1);
        for copy in copies {
            copy.close().await;
        }
    })
    .await;
}

/// One tenant's lock is held for as long as its change takes. Another tenant's first lock, whose
/// row isn't there yet, sorts right before it: it's made and taken without waiting.
#[tokio::test]
async fn a_held_lock_doesnt_hold_up_another_tenants_first() {
    with_processes("users_c", async |ours, theirs, proxy, _gate| {
        let (first, held_up) = (unique_key("b"), unique_key("a"));
        provisioned(theirs, &first).await;
        let rotating = proxy.hold("retain current password");
        let rotation = {
            let (ours, first) = (ours.clone(), first.clone());
            tokio::spawn(async move {
                run(
                    &ours,
                    &format!("tenants:db-users --rotate --tenant={first}"),
                )
                .await
            })
        };
        assert!(rotating.reached().await);
        let started = std::time::Instant::now();
        provisioned(theirs, &held_up).await;
        let drop = format!("tenants:drop-database --tenant={held_up} --force");
        let dropped = run(theirs, &drop).await;
        let took = started.elapsed();
        rotating.release();
        let rotated = rotation.await.unwrap();
        assert_eq!(dropped.0, 0, "{}", dropped.1);
        assert_eq!(rotated.0, 0, "{}", rotated.1);
        assert!(took < Duration::from_secs(5), "it waited: {took:?}");
    })
    .await;
}

fn started(app: &Application, command: &str) -> tokio::task::JoinHandle<(u8, String)> {
    let (app, command) = (app.clone(), command.to_owned());
    tokio::spawn(async move { run(&app, &command).await })
}

/// The lock's session is lost right after it was looked at, before the `DROP DATABASE` is sent,
/// and another process takes the lock while ours connects again. No other session may send that
/// drop. The pool notices the closed connection in about half of the rounds.
#[tokio::test]
async fn a_drop_isnt_sent_on_a_session_without_the_lock() {
    let test = "nolock";
    with_rivals(test, async |ours, theirs, (proxy, gate), (_, direct)| {
        let look = if driver() == TestDriver::Postgres {
            "from pg_catalog.pg_locks where locktype"
        } else {
            "select is_used_lock"
        };
        for round in 0..10 {
            let key = unique_key("g");
            provisioned(direct, &key).await;
            let fresh = format!("tenants:migrate-fresh --tenant={key} --force");
            proxy.take_lost();
            proxy.lose(Lose::After, look);
            gate.arm();
            let first = started(ours, &fresh);
            gate.until_shut().await;
            gate.close();
            let second = run(theirs, &fresh).await;
            assert_eq!(second.0, 0, "{round}: {}", second.1);
            note(direct, &key).await.unwrap();
            gate.open();
            let first = first.await.unwrap();
            assert_eq!(
                served(direct, &key).await,
                Ok(1),
                "{round}: the first dropped what the second made: {}",
                first.1
            );
        }
    })
    .await;
}

/// A restore loses every connection as it renames its copy to the tenant's name. By the time it's
/// connected again, a second restore has the lock and is at `at`. The rename must not run then.
async fn a_rename_that_lost_the_lock(test: &'static str, at: &'static str) {
    if driver() != TestDriver::Postgres {
        return;
    }
    with_rivals(
        test,
        async |ours, theirs, (proxy, gate), (other_proxy, direct)| {
            let key = unique_key("r");
            provisioned(direct, &key).await;
            note(direct, &key).await.unwrap();
            let (dir, restore) = backed_up(direct, &key).await;
            let renaming = proxy.hold("rename to");
            let first = started(ours, &restore);
            assert!(renaming.reached().await, "nothing was renamed");
            gate.close();
            let there = other_proxy.hold(at);
            let second = started(theirs, &restore);
            tokio::time::sleep(Duration::from_millis(300)).await;
            proxy.cut();
            renaming.release();
            assert!(there.reached().await, "the second never got there");
            gate.open();
            tokio::time::sleep(Duration::from_millis(300)).await;
            there.release();
            let (first, second) = (first.await.unwrap(), second.await.unwrap());
            std::fs::remove_dir_all(&dir).unwrap();
            assert_eq!(second.0, 0, "{}", second.1);
            assert_ne!(first.0, 0, "it renamed the second's copy: {}", first.1);
            assert!(first.1.contains("Another command may have"), "{}", first.1);
            assert_eq!(served(direct, &key).await, Ok(1), "{}", first.1);
            assert_eq!(databases(test).await.len(), 1, "a copy was left");
        },
    )
    .await;
}

#[tokio::test]
async fn a_repeated_rename_doesnt_take_an_empty_copy() {
    let at = "revoke connect, temporary on database";
    Box::pin(a_rename_that_lost_the_lock("renempty", at)).await;
}

#[tokio::test]
async fn a_repeated_rename_doesnt_take_the_others_copy() {
    Box::pin(a_rename_that_lost_the_lock("renfull", "rename to")).await;
}

/// The same with no other restore about: the rename that was lost is sent again, once the lock is
/// held again.
#[tokio::test]
async fn a_restore_that_loses_its_rename_finishes() {
    if driver() != TestDriver::Postgres {
        return;
    }
    with_processes("renlost", async |ours, theirs, proxy, _gate| {
        for how in [Lose::Request, Lose::Reply] {
            let key = unique_key("l");
            provisioned(theirs, &key).await;
            note(theirs, &key).await.unwrap();
            let (dir, restore) = backed_up(theirs, &key).await;
            proxy.lose(how, "rename to");
            let restored = run(ours, &restore).await;
            std::fs::remove_dir_all(&dir).unwrap();
            assert_eq!(restored.0, 0, "{}", restored.1);
            assert!(proxy.take_lost().is_some(), "nothing was lost");
            assert_eq!(served(theirs, &key).await, Ok(1));
        }
    })
    .await;
}

/// A restore finds the copy a failed one left. Its lock is lost, and its drop of that copy arrives
/// late, when another restore is about to swap its own copy in.
#[tokio::test]
async fn a_late_drop_of_a_copy_leaves_the_next_restores() {
    if driver() != TestDriver::Postgres {
        return;
    }
    let test = "latecopy";
    with_rivals(
        test,
        async |ours, theirs, (proxy, _gate), (other_proxy, direct)| {
            let key = unique_key("d");
            provisioned(direct, &key).await;
            note(direct, &key).await.unwrap();
            let (dir, restore) = backed_up(direct, &key).await;
            // A restore that leaves its copy: its drop of the tenant's database is lost.
            let tenants_own = format!("drop database {}{key}", prefixes(test)[0]);
            proxy.lose(Lose::Request, &tenants_own);
            let left = run(ours, &restore).await;
            assert_ne!(left.0, 0, "{}", left.1);
            assert_eq!(databases(test).await.len(), 2, "{}", left.1);

            let dropping = proxy.hold("drop database");
            let first = started(ours, &restore);
            assert!(dropping.reached().await, "nothing was dropped");
            proxy.cut_where("pg_advisory_lock");
            let there = other_proxy.hold(&tenants_own);
            let second = started(theirs, &restore);
            // Whoever has the lock: the second must be able to finish once the first is gone.
            tokio::time::sleep(Duration::from_millis(500)).await;
            dropping.release();
            assert!(there.reached().await, "the second never got there");
            there.release();
            let (first, second) = (first.await.unwrap(), second.await.unwrap());
            std::fs::remove_dir_all(&dir).unwrap();
            assert_ne!(first.0, 0, "{}", first.1);
            assert_eq!(second.0, 0, "{}", second.1);
            assert_eq!(served(direct, &key).await, Ok(1), "{}", first.1);
        },
    )
    .await;
}

/// Only the row of the lock is lost, during a restore's drop. The restore takes the lock again,
/// and must not wait for the half it still holds.
#[tokio::test]
async fn a_restore_that_loses_only_the_row_goes_on() {
    if driver() != TestDriver::MySql {
        return;
    }
    let test = "users_k";
    with_processes(test, async |ours, theirs, proxy, _gate| {
        let key = unique_key("k");
        provisioned(theirs, &key).await;
        note(theirs, &key).await.unwrap();
        let (dir, restore) = backed_up(theirs, &key).await;
        let dropping = proxy.hold("drop database");
        let restoring = started(ours, &restore);
        assert!(dropping.reached().await, "nothing was dropped");
        let sent = proxy.log();
        let row = sent.iter().find(|(_, sql)| sql.contains("for update"));
        assert_eq!(proxy.cut_number(row.expect("the row was locked").0), 1);
        dropping.release();
        let restored = restoring.await.unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(restored.0, 0, "{}", restored.1);
        assert_eq!(served(theirs, &key).await, Ok(1), "{}", restored.1);
    })
    .await;
}

/// On MySQL a client of its own loads a restore's backup, by the tenant's name. The restore loses
/// the lock while its client is slow. Another one waits until that client is done, and doesn't
/// share its database with it.
#[tokio::test]
async fn a_slow_load_doesnt_write_into_the_next_restore() {
    if driver() != TestDriver::MySql {
        return;
    }
    let test = "slowload";
    with_rivals(test, async |ours, theirs, (proxy, _gate), (_, direct)| {
        let key = unique_key("m");
        provisioned(direct, &key).await;
        let (dir, older) = backed_up(direct, &key).await;
        let kept = dir.with_extension("older");
        std::fs::rename(&dir, &kept).unwrap();
        let older = older.replace(&dir.display().to_string(), &kept.display().to_string());
        note(direct, &key).await.unwrap();
        let (dir, newer) = backed_up(direct, &key).await;

        let loading = proxy.hold("drop table if exists notes");
        let first = started(ours, &older);
        assert!(loading.reached().await, "nothing was loaded");
        assert_eq!(proxy.cut_where("select get_lock('tenancy_drop"), 1);
        let second = started(theirs, &newer);
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert!(!second.is_finished(), "it didn't wait for the client");
        loading.release();
        let (first, second) = (first.await.unwrap(), second.await.unwrap());
        for dir in [dir, kept] {
            std::fs::remove_dir_all(&dir).unwrap();
        }
        assert_eq!(second.0, 0, "{}", second.1);
        assert_eq!(served(direct, &key).await, Ok(1), "{}", first.1);
    })
    .await;
}

/// The restore's lock is lost before its client connects: the client refuses to load anything.
#[tokio::test]
async fn a_load_that_starts_without_the_lock_does_nothing() {
    if driver() != TestDriver::MySql {
        return;
    }
    let test = "lateload";
    with_rivals(test, async |ours, theirs, (proxy, _gate), (_, direct)| {
        let key = unique_key("n");
        provisioned(direct, &key).await;
        let (dir, older) = backed_up(direct, &key).await;
        let kept = dir.with_extension("older");
        std::fs::rename(&dir, &kept).unwrap();
        let older = older.replace(&dir.display().to_string(), &kept.display().to_string());
        note(direct, &key).await.unwrap();
        let (dir, newer) = backed_up(direct, &key).await;

        let connecting = proxy.hold("set session sql_mode = if(get_lock(");
        let first = started(ours, &older);
        assert!(connecting.reached().await, "the client never began");
        assert_eq!(proxy.cut_where("select get_lock('tenancy_drop"), 1);
        let second = run(theirs, &newer).await;
        connecting.release();
        let first = first.await.unwrap();
        for dir in [dir, kept] {
            std::fs::remove_dir_all(&dir).unwrap();
        }
        assert_eq!(second.0, 0, "{}", second.1);
        assert_ne!(first.0, 0, "{}", first.1);
        assert!(first.1.contains("Another command may have"), "{}", first.1);
        assert_eq!(served(direct, &key).await, Ok(1), "{}", first.1);
    })
    .await;
}

/// The reply to the restore's `CREATE DATABASE` is lost, or the statement: the restore looks, with
/// the lock held again, and finishes.
#[tokio::test]
async fn a_restore_that_loses_its_create_finishes() {
    if driver() != TestDriver::MySql {
        return;
    }
    with_processes("mylost", async |ours, theirs, proxy, _gate| {
        for how in [Lose::Request, Lose::Reply] {
            let key = unique_key("c");
            provisioned(theirs, &key).await;
            note(theirs, &key).await.unwrap();
            let (dir, restore) = backed_up(theirs, &key).await;
            proxy.lose(how, "create database");
            let restored = run(ours, &restore).await;
            std::fs::remove_dir_all(&dir).unwrap();
            assert_eq!(restored.0, 0, "{}", restored.1);
            assert!(proxy.take_lost().is_some(), "nothing was lost");
            assert_eq!(served(theirs, &key).await, Ok(1));
        }
    })
    .await;
}

/// Two or three `tenants:migrate-fresh` of one tenant started together, with nothing lost: at
/// least one of them is done, and the tenant has a database afterwards. The one that waits must not
/// start between the other's drop and its new database's marker.
#[tokio::test]
async fn migrate_fresh_twice_at_once_leaves_a_database() {
    let test = match driver() {
        TestDriver::Sqlite => "litefew",
        _ => "few",
    };
    with_rivals(test, async |ours, theirs, _, (_, direct)| {
        for round in 0..12 {
            let key = unique_key("m");
            provisioned(direct, &key).await;
            let fresh = format!("tenants:migrate-fresh --tenant={key} --force");
            let running: Vec<_> = (0..2 + round % 2)
                .map(|number| started([ours, theirs, direct][number], &fresh))
                .collect();
            let mut said = Vec::new();
            for ran in running {
                said.push(ran.await.unwrap());
            }
            assert!(said.iter().any(|(code, _)| *code == 0), "{round}: {said:?}");
            assert_eq!(served(direct, &key).await, Ok(0), "{round}: {said:?}");
        }
    })
    .await;
}

/// A restore has dropped the tenant's database, and hasn't put the new one in its place. A deploy
/// that makes missing databases (`tenants:create-database --migrate`) runs then. It must not serve
/// the tenant an empty database, whose identity refuses the backup from then on.
#[tokio::test]
async fn a_restore_with_a_create_in_between_is_served() {
    if driver() == TestDriver::Sqlite {
        return;
    }
    let test = "between";
    with_rivals(test, async |ours, theirs, (proxy, _gate), (_, direct)| {
        let key = unique_key("b");
        provisioned(direct, &key).await;
        note(direct, &key).await.unwrap();
        let (dir, restore) = backed_up(direct, &key).await;
        let making = proxy.hold(&match driver() {
            TestDriver::Postgres => "rename to".to_owned(),
            _ => format!("create database {}{key}", prefixes(test)[0]),
        });
        let first = started(ours, &restore);
        assert!(making.reached().await, "it never got there");
        let create = format!("tenants:create-database --migrate --tenant={key}");
        let second = started(theirs, &create);
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert!(!second.is_finished(), "it didn't wait for the restore");
        making.release();
        let (first, second) = (first.await.unwrap(), second.await.unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(first.0, 0, "{}", first.1);
        assert_eq!(second.0, 0, "{}", second.1);
        assert_eq!(served(direct, &key).await, Ok(1), "{}", second.1);
    })
    .await;
}

/// Whether the account and password `key`'s row holds log in to its database.
async fn stored_logs_in(test: &str, app: &Application, key: &str) -> bool {
    let database = format!("{}{key}", prefixes(test)[0]);
    app.scope(async || {
        let row = laravel::db::connection(support::CENTRAL)
            .unwrap()
            .query(support::q(
                "SELECT username, password FROM tenant_database_users WHERE tenant_key = $1",
            ))
            .bind(key)
            .select_one()
            .await
            .unwrap();
        let Some(row) = row else {
            return false;
        };
        let user: String = row.try_get("username").unwrap();
        let password: String = row.try_get("password").unwrap();
        let password = laravel::crypt::decrypt_string(&password).unwrap();
        let url = support::url_logging_in(&server_of(test).unwrap(), &database, &user, &password);
        let config = laravel::config::database::ConnectionConfig::new(url);
        let connection = laravel::db::manager().connect(config).unwrap();
        let answered = connection.query("SELECT 1").select().await;
        connection.close().await;
        answered.is_ok()
    })
    .await
}

/// The number of the connection that took the tenant's lock last.
fn lock_connection(proxy: &LossyProxy) -> usize {
    let sent = proxy.log();
    let lock = sent.iter().rfind(|(_, sql)| sql.contains("for update"));
    lock.expect("the lock was taken").0
}

/// Two `--rotate --repair` of one tenant. The first loses all its connections as it discards the
/// old password, and that statement is sent again. Meanwhile the second has repaired the account:
/// the first must not set its own password over the one that's stored.
#[tokio::test]
async fn a_repair_doesnt_undo_the_next_ones() {
    if driver() != TestDriver::MySql {
        return;
    }
    let test = "users_r";
    with_rivals(test, async |ours, theirs, (proxy, gate), (_, direct)| {
        let key = unique_key("r");
        provisioned(direct, &key).await;
        // The stored password isn't the account's, as after a change outside the package.
        direct
            .scope(async || {
                let wrong = laravel::crypt::encrypt_string("not-the-password-0123456789").unwrap();
                laravel::db::connection(support::CENTRAL)
                    .unwrap()
                    .query("UPDATE tenant_database_users SET password = ? WHERE tenant_key = ?")
                    .bind(wrong)
                    .bind(key.clone())
                    .statement()
                    .await
                    .unwrap();
            })
            .await;
        assert!(!stored_logs_in(test, direct, &key).await);
        let repair = format!("tenants:db-users --rotate --repair --tenant={key}");
        let discarding = proxy.hold("discard old password");
        let first = started(ours, &repair);
        assert!(discarding.reached().await, "nothing was discarded");
        gate.close();
        proxy.cut();
        discarding.release();
        let second = run(theirs, &repair).await;
        assert!(stored_logs_in(test, direct, &key).await, "{}", second.1);
        gate.open();
        let first = first.await.unwrap();
        assert_ne!(first.0, 0, "{}", first.1);
        assert!(
            stored_logs_in(test, direct, &key).await,
            "the stored password doesn't log in any more: {}",
            first.1
        );
    })
    .await;
}

/// A rotation loses its lock as it sets the new password, and another one runs from start to end
/// before that statement arrives. The stored password must be the account's, not only one that
/// still works until the second rotation is finished with `--discard-old`.
async fn discarding_after_an_overtaken_rotation(test: &'static str, setting: &'static str) {
    with_rivals(test, async |ours, theirs, (proxy, _gate), (_, direct)| {
        let key = unique_key("d");
        provisioned(direct, &key).await;
        let rotate = format!("tenants:db-users --rotate --tenant={key}");
        let setting = proxy.hold(setting);
        let first = started(ours, &rotate);
        assert!(setting.reached().await, "no password was set");
        assert_eq!(proxy.cut_number(lock_connection(proxy)), 1);
        let second = run(theirs, &rotate).await;
        assert_eq!(second.0, 0, "{}", second.1);
        setting.release();
        let first = first.await.unwrap();
        assert_ne!(first.0, 0, "{}", first.1);
        assert!(stored_logs_in(test, direct, &key).await, "{}", first.1);
        let discard = format!("tenants:db-users --discard-old --tenant={key}");
        let discarded = run(theirs, &discard).await;
        assert!(
            stored_logs_in(test, direct, &key).await,
            "the stored password doesn't log in any more: {} {}",
            first.1,
            discarded.1
        );
        assert_eq!(discarded.0, 0, "{}", discarded.1);
    })
    .await;
}

#[tokio::test]
async fn an_overtaken_mysql_rotation_leaves_the_stored_password() {
    let setting = "retain current password";
    Box::pin(discarding_after_an_overtaken_rotation("users_d", setting)).await;
}

#[tokio::test]
async fn an_overtaken_postgres_rotation_leaves_the_stored_password() {
    let setting = "login password";
    Box::pin(discarding_after_an_overtaken_rotation("roles_d", setting)).await;
}

/// A rotation has set its password and lost its lock. Before it logs in with it, another one runs,
/// and `--discard-old`. The first finds its password refused, and must not lock the account.
#[tokio::test]
async fn an_overtaken_rotation_doesnt_lock_the_account() {
    if driver() != TestDriver::MySql {
        return;
    }
    let test = "users_l";
    with_rivals(test, async |ours, theirs, (proxy, gate), (_, direct)| {
        let key = unique_key("l");
        provisioned(direct, &key).await;
        let rotate = format!("tenants:db-users --rotate --tenant={key}");
        let setting = proxy.hold("retain current password");
        let first = started(ours, &rotate);
        assert!(setting.reached().await, "no password was set");
        gate.close();
        assert_eq!(proxy.cut_number(lock_connection(proxy)), 1);
        setting.release();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let second = run(theirs, &rotate).await;
        assert_eq!(second.0, 0, "{}", second.1);
        let discard = format!("tenants:db-users --discard-old --tenant={key}");
        let discarded = run(theirs, &discard).await;
        assert_eq!(discarded.0, 0, "{}", discarded.1);
        gate.open();
        let first = first.await.unwrap();
        assert_ne!(first.0, 0, "{}", first.1);
        assert!(
            stored_logs_in(test, direct, &key).await,
            "the stored password doesn't log in any more: {}",
            first.1
        );
    })
    .await;
}

/// A claim of a pending database loses its connections at the rename, with its locks. Another
/// process runs `drop-database` meanwhile, which finds nothing. The rename is then sent again. The
/// claim is refused, and must not leave that database under the tenant's name: nothing could make
/// the tenant's until somebody dropped it by hand.
#[tokio::test]
async fn a_claim_that_lost_its_locks_leaves_nothing() {
    if driver() != TestDriver::Postgres {
        return;
    }
    let test = "poolagain";
    with_rivals(test, async |ours, theirs, (proxy, gate), (_, direct)| {
        let key = unique_key("l");
        direct
            .scope(async || {
                TenantRecord::register(&key, "Acme").await.unwrap();
            })
            .await;
        let filled = run(direct, "tenants:pending-create --fill").await;
        assert_eq!(filled.0, 0, "{}", filled.1);
        let renaming = proxy.hold("rename to");
        let claiming = {
            let (ours, key) = (ours.clone(), key.clone());
            tokio::spawn(async move {
                ours.scope(async || {
                    let tenant = record(&key).await;
                    Box::pin(tenants().await.provision_from_pending(&tenant))
                        .await
                        .map(|report| report.from_pool)
                        .map_err(|error| error.to_string())
                })
                .await
            })
        };
        assert!(renaming.reached().await, "nothing was renamed");
        gate.close();
        proxy.cut();
        let drop = format!("tenants:drop-database --tenant={key} --force");
        let dropped = run(theirs, &drop).await;
        assert_eq!(dropped.0, 0, "{}", dropped.1);
        renaming.release();
        gate.open();
        let claimed = claiming.await.unwrap();
        let said = claimed.expect_err("the tenant was deprovisioned meanwhile");
        let create = format!("tenants:create-database --tenant={key} --migrate");
        let made = run(theirs, &create).await;
        assert_eq!(made.0, 0, "{} after {said}", made.1);
        assert_eq!(served(direct, &key).await, Ok(0));
    })
    .await;
}

/// SQLite's drop lock is a file. Two tenants are being migrated, and their drops wait for that.
/// Other tenants aren't held up. The tenants share a number of lock files, so one of the others
/// may have the same file; four of them can't be that unlucky.
#[tokio::test]
async fn a_tenants_migration_doesnt_hold_up_other_tenants_drops() {
    if driver() != TestDriver::Sqlite {
        return;
    }
    let test = "litehold";
    with_rivals(test, async |ours, theirs, _, (_, direct)| {
        let mut held = Vec::new();
        let mut waiting = Vec::new();
        for app in [ours, theirs] {
            let key = unique_key("x");
            provisioned(direct, &key).await;
            let file = format!("{}{key}.sqlite-lock", prefixes(test)[0]);
            let file = support::sqlite_dir().join(file);
            let url = format!("sqlite://{}?mode=rwc", file.display());
            let config = laravel::config::database::ConnectionConfig::new(url);
            let connection = laravel::db::manager().connect(config).unwrap();
            let mut migrating = connection.begin().await.unwrap();
            migrating
                .query("CREATE TABLE IF NOT EXISTS held (id INTEGER)")
                .statement()
                .await
                .unwrap();
            held.push((connection, migrating));
            let drop = format!("tenants:drop-database --tenant={key} --force");
            waiting.push(started(app, &drop));
        }
        // Both wait for their tenant's migration now.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let mut others = Vec::new();
        for _ in 0..4 {
            let key = unique_key("y");
            others.push(tokio::spawn({
                let direct = direct.clone();
                async move {
                    provisioned(&direct, &key).await;
                    let drop = format!("tenants:drop-database --tenant={key} --force");
                    run(&direct, &drop).await
                }
            }));
        }
        let (first, _, rest) = futures_util::future::select_all(others).await;
        let first = first.unwrap();
        assert_eq!(first.0, 0, "{}", first.1);
        assert!(
            waiting.iter().all(|drop| !drop.is_finished()),
            "every other tenant waited for the migrations"
        );
        for (connection, migrating) in held {
            migrating.rollback().await.unwrap();
            connection.close().await;
        }
        for drop in waiting.into_iter().chain(rest) {
            let _ = drop.await;
        }
    })
    .await;
}

/// A restore loses its lock with the reply to its `DROP DATABASE`. Before it has the lock again,
/// the tenant is removed for good. The restore must not bring its data back.
#[tokio::test]
async fn a_restore_doesnt_bring_back_a_removed_tenant() {
    let test = "removed";
    with_rivals(test, async |ours, theirs, (proxy, gate), (_, direct)| {
        let key = unique_key("b");
        provisioned(direct, &key).await;
        note(direct, &key).await.unwrap();
        let (dir, restore) = backed_up(direct, &key).await;
        proxy.lose(
            Lose::Reply,
            &format!("drop database {}{key}", prefixes(test)[0]),
        );
        gate.arm();
        let first = started(ours, &restore);
        gate.until_shut().await;
        let drop = format!("tenants:drop-database --tenant={key} --force");
        let removed = run(theirs, &drop).await;
        gate.open();
        let first = first.await.unwrap();
        let left = databases(test).await;
        let create = format!("tenants:create-database --tenant={key} --migrate");
        let made = run(theirs, &create).await;
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(removed.0, 0, "{}", removed.1);
        assert_ne!(first.0, 0, "{}", first.1);
        assert!(
            !left.iter().any(|name| name.ends_with(&key)),
            "it's back: {left:?} {}",
            first.1
        );
        assert!(left.is_empty(), "its copy stayed: {left:?} {}", first.1);
        assert_eq!(made.0, 0, "{}", made.1);
        assert_eq!(served(direct, &key).await, Ok(0));
    })
    .await;
}

/// The same, but the tenant is made anew after it was removed: that's another database, and the
/// backup isn't of it.
#[tokio::test]
async fn a_restore_doesnt_replace_a_tenant_made_again() {
    let test = "remade";
    with_rivals(test, async |ours, theirs, (proxy, gate), (_, direct)| {
        let key = unique_key("d");
        provisioned(direct, &key).await;
        let (dir, restore) = backed_up(direct, &key).await;
        proxy.lose(
            Lose::Reply,
            &format!("drop database {}{key}", prefixes(test)[0]),
        );
        gate.arm();
        let first = started(ours, &restore);
        gate.until_shut().await;
        for command in [
            format!("tenants:drop-database --tenant={key} --force"),
            format!("tenants:create-database --tenant={key} --migrate"),
        ] {
            let ran = run(theirs, &command).await;
            assert_eq!(ran.0, 0, "{}", ran.1);
        }
        note(direct, &key).await.unwrap();
        gate.open();
        let first = first.await.unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_ne!(first.0, 0, "{}", first.1);
        assert_eq!(served(direct, &key).await, Ok(1), "{}", first.1);
    })
    .await;
}

/// `tenants:create-database` loses its lock's session right after it took it. A restore then
/// drops the tenant's database, and the first, still running, finds none and would make one.
#[tokio::test]
async fn a_create_that_lost_its_lock_doesnt_take_a_restores_place() {
    let test = "lostmake";
    with_rivals(test, async |ours, theirs, (proxy, _), (behind, direct)| {
        let key = unique_key("p");
        provisioned(direct, &key).await;
        note(direct, &key).await.unwrap();
        let (dir, restore) = backed_up(direct, &key).await;
        let postgres = driver() == TestDriver::Postgres;
        let (lock, exists, next) = if postgres {
            (
                "select pg_advisory_lock(",
                "from pg_database where datname",
                "rename to",
            )
        } else {
            (
                "get_lock('tenancy_drop",
                "from information_schema.schemata",
                "create database",
            )
        };
        // Hold every look at the database until the lock has been taken.
        let mut under = None;
        let mut looking = proxy.hold(exists);
        let create = format!("tenants:create-database --tenant={key} --migrate");
        let first = started(ours, &create);
        for _ in 0..20 {
            assert!(looking.reached().await, "it never looked under the lock");
            if proxy.log().iter().any(|(_, sql)| sql.contains(lock)) {
                under = Some(looking);
                break;
            }
            let after = proxy.hold(exists);
            looking.release();
            looking = after;
        }
        let under = under.expect("it never looked under the lock");
        assert!(proxy.cut_where(lock) >= 1);
        // The restore, between its `DROP` and what comes after it.
        let there = behind.hold(next);
        let second = started(theirs, &restore);
        assert!(there.reached().await, "the restore never got there");
        under.release();
        let first = first.await.unwrap();
        there.release();
        let second = second.await.unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(second.0, 0, "{} after {}", second.1, first.1);
        assert_eq!(served(direct, &key).await, Ok(1), "{}", first.1);
    })
    .await;
}

/// A drop's reply is lost, and its locks. Before it goes on to the tenant's account and files,
/// another process makes the tenant again, which keeps the account it finds.
async fn a_drop_that_lost_its_locks(test: &'static str) {
    use laravel_rust_tenancy::storage;

    with_rivals(test, async |ours, theirs, (proxy, gate), (_, direct)| {
        let key = unique_key("a");
        provisioned(direct, &key).await;
        proxy.lose(
            Lose::Reply,
            &format!("drop database {}{key}", prefixes(test)[0]),
        );
        gate.arm();
        let drop = format!("tenants:drop-database --tenant={key} --force");
        let first = started(ours, &drop);
        gate.until_shut().await;
        // The lock's row, on a session of its own, goes too.
        proxy.cut_where("tenant_database_user_locks");
        // It finds the database gone, and then goes for the account.
        let row = proxy.hold("tenant_database_user_locks");
        let roles = proxy.hold("from pg_catalog.pg_roles where rolname");
        gate.open();
        let reached = tokio::select! {
            reached = row.reached() => reached,
            reached = roles.reached(), if driver() == TestDriver::Postgres => reached,
        };
        assert!(reached, "it never went for the account");
        let create = format!("tenants:create-database --tenant={key} --migrate");
        let made = run(theirs, &create).await;
        assert_eq!(made.0, 0, "{}", made.1);
        assert_eq!(served(direct, &key).await, Ok(0));
        let file = async |write: bool| {
            direct
                .scope(async || {
                    Box::pin(tenancy::run(&record(&key).await, async {
                        let disk = storage::disk("files")?;
                        if write {
                            disk.put("new.txt", "written since").await?;
                        }
                        disk.exists("new.txt").await
                    }))
                    .await
                    .unwrap()
                    .unwrap()
                })
                .await
        };
        assert!(file(true).await);
        proxy.hold_no_more();
        row.release();
        roles.release();
        let first = first.await.unwrap();
        // Not only as an open connection has it.
        assert!(
            stored_logs_in(test, direct, &key).await,
            "the first dropped the second's account: {}",
            first.1
        );
        assert_eq!(served(direct, &key).await, Ok(0), "{}", first.1);
        assert!(
            file(false).await,
            "the first deleted the second's files: {}",
            first.1
        );
        assert_ne!(first.0, 0, "{}", first.1);
    })
    .await;
}

#[tokio::test]
async fn a_drop_that_lost_its_locks_leaves_the_next_mysql_user() {
    Box::pin(a_drop_that_lost_its_locks("users_files")).await;
}

#[tokio::test]
async fn a_drop_that_lost_its_locks_leaves_the_next_postgres_roles() {
    Box::pin(a_drop_that_lost_its_locks("roles_files")).await;
}

/// A rotation has set the new password and loses every connection it tries it on: nothing says the
/// password is wrong. The tenant's stored one still works, and must go on working.
#[tokio::test]
async fn a_rotation_that_cant_connect_doesnt_lock_the_tenant() {
    let test = "users_n";
    with_rivals(test, async |ours, _, (proxy, _), (_, direct)| {
        // Each login is tried twice, and each try sends its statement twice: only the new
        // password's, and then whatever else asks for as much, the stored one's login too.
        for (losses, state) in [(4, "is the stored one again"), (12, "couldn't be")] {
            let key = unique_key("c");
            provisioned(direct, &key).await;
            let setting = proxy.hold("retain current password");
            let first = started(ours, &format!("tenants:db-users --rotate --tenant={key}"));
            assert!(setting.reached().await, "no password was set");
            proxy.take_lost();
            proxy.lose_times(Lose::Request, "select 1", losses);
            setting.release();
            let first = first.await.unwrap();
            assert_ne!(first.0, 0, "{}", first.1);
            assert!(first.1.contains(state), "{}", first.1);
            proxy.lose_no_more();
            assert!(
                stored_logs_in(test, direct, &key).await,
                "the tenant is locked out: {}",
                first.1
            );
            // And it isn't only the retained one, which `--discard-old` would take away.
            let discard = format!("tenants:db-users --discard-old --tenant={key}");
            let discarded = run(direct, &discard).await;
            assert_eq!(discarded.0, 0, "{} after {}", discarded.1, first.1);
            assert!(stored_logs_in(test, direct, &key).await, "{}", first.1);
        }
    })
    .await;
}

/// Two `--rotate --repair` of one tenant with roles. The first loses its lock as it sets the new
/// password, and the second runs from start to end before that statement arrives: the password
/// it stored must be the role's.
#[tokio::test]
async fn an_overtaken_postgres_repair_leaves_the_stored_password() {
    let test = "roles_r";
    with_rivals(test, async |ours, theirs, (proxy, _), (_, direct)| {
        let key = unique_key("r");
        provisioned(direct, &key).await;
        direct
            .scope(async || {
                let wrong = laravel::crypt::encrypt_string("not-the-password-0123456789").unwrap();
                laravel::db::connection(support::CENTRAL)
                    .unwrap()
                    .query("UPDATE tenant_database_users SET password = $1 WHERE tenant_key = $2")
                    .bind(wrong)
                    .bind(key.clone())
                    .statement()
                    .await
                    .unwrap();
            })
            .await;
        assert!(!stored_logs_in(test, direct, &key).await);
        let repair = format!("tenants:db-users --rotate --repair --tenant={key}");
        let setting = proxy.hold("login password");
        let first = started(ours, &repair);
        assert!(setting.reached().await, "no password was set");
        assert_eq!(proxy.cut_number(lock_connection(proxy)), 1);
        let second = run(theirs, &repair).await;
        assert_eq!(second.0, 0, "{}", second.1);
        assert!(stored_logs_in(test, direct, &key).await, "{}", second.1);
        setting.release();
        let first = first.await.unwrap();
        assert_ne!(first.0, 0, "{}", first.1);
        assert!(
            stored_logs_in(test, direct, &key).await,
            "the stored password doesn't log in any more: {}",
            first.1
        );
    })
    .await;
}

/// On MySQL a restore dies right after `CREATE DATABASE`, before the new database has its marker.
/// Its error, and the documentation, say to run it again.
#[tokio::test]
async fn a_restore_that_stops_before_its_marker_can_be_run_again() {
    if driver() != TestDriver::MySql {
        return;
    }
    // Before the marker's table, and between it and its row.
    for (test, at) in [
        ("nomarker", "create table if not exists"),
        ("nomarker", "insert into"),
        ("loosemarker", "create table if not exists"),
    ] {
        with_rivals(test, async |ours, theirs, (proxy, gate), (_, direct)| {
            let key = unique_key(if is_untracked(test) { "loose" } else { "n" });
            provisioned(direct, &key).await;
            note(direct, &key).await.unwrap();
            let (dir, restore) = backed_up(direct, &key).await;
            let database = format!("{}{key}", prefixes(test)[0]);
            // With the database's name when it's sent on the lock's session, without on another.
            let marking = [
                proxy.hold(&format!("{at} tenant_provisioning")),
                proxy.hold(&format!("{at} {database}.tenant_provisioning")),
            ];
            let first = started(ours, &restore);
            let reached = tokio::select! {
                reached = marking[0].reached() => reached,
                reached = marking[1].reached() => reached,
            };
            assert!(reached, "no marker was written");
            first.abort();
            gate.close();
            for held in &marking {
                held.abandon();
            }
            proxy.cut();
            let _ = first.await;
            let again = run(theirs, &restore).await;
            std::fs::remove_dir_all(&dir).unwrap();
            assert_eq!(again.0, 0, "{test}, {at}: {}", again.1);
            let now = served(direct, &key).await;
            assert_eq!(now, Ok(1), "{test}, {at}: {}", again.1);
        })
        .await;
    }
}

/// The reply to a restore's marker is lost, with its lock. Sent again once there's a connection,
/// it would land in the database the next restore is loading, whose own marker then can't.
#[tokio::test]
async fn a_repeated_marker_doesnt_break_the_next_restore() {
    if driver() != TestDriver::MySql {
        return;
    }
    let test = "latemark";
    with_rivals(
        test,
        async |ours, theirs, (proxy, gate), (behind, direct)| {
            let key = unique_key("i");
            provisioned(direct, &key).await;
            note(direct, &key).await.unwrap();
            let (dir, restore) = backed_up(direct, &key).await;
            let database = format!("{}{key}", prefixes(test)[0]);
            for table in ["", &format!("{database}.")] {
                let insert = format!("insert into {table}tenant_provisioning");
                proxy.lose(Lose::Reply, &insert);
            }
            gate.arm();
            let first = started(ours, &restore);
            gate.until_shut().await;
            proxy.cut_where("get_lock('tenancy_drop");
            let loading = behind.hold("lock tables tenant_provisioning");
            let second = started(theirs, &restore);
            assert!(
                loading.reached().await,
                "the second never loaded its marker"
            );
            gate.open();
            // It waits for the lock, which the second has until it's done.
            tokio::time::sleep(Duration::from_millis(500)).await;
            loading.release();
            let (first, second) = (first.await.unwrap(), second.await.unwrap());
            std::fs::remove_dir_all(&dir).unwrap();
            assert_eq!(second.0, 0, "{} after {}", second.1, first.1);
            assert_eq!(served(direct, &key).await, Ok(1), "{}", first.1);
        },
    )
    .await;
}

/// `tenants:create-database --migrate` loses its connections in the tenant's migration. Run again
/// elsewhere, as its error says, it finishes the tenant, which is then used. The first cleans up
/// after its failure once it has a connection again.
async fn a_failed_run(test: &'static str) {
    with_rivals(test, async |ours, _, (proxy, gate), (_, direct)| {
        let key = unique_key("f");
        registered(direct, &key).await;
        let create = format!("tenants:create-database --tenant={key} --migrate");
        fail_migrating(proxy);
        gate.arm();
        let first = started(ours, &create);
        gate.until_shut().await;
        // Its other connections go too: the network is what broke.
        proxy.cut();
        let second = run(direct, &create).await;
        assert_eq!(second.0, 0, "{}", second.1);
        note(direct, &key).await.unwrap();
        gate.open();
        let first = first.await.unwrap();
        assert_eq!(
            served(direct, &key).await,
            Ok(1),
            "the first undid what the second finished: {}",
            first.1
        );
        assert!(
            !has_accounts(test) || stored_logs_in(test, direct, &key).await,
            "the first dropped the account the second uses: {}",
            first.1
        );
    })
    .await;
}

/// Lose the first run's connection in its migration. On MySQL before the migration itself, since
/// it can't undo half of one, and twice, since the framework sends such a statement again.
fn fail_migrating(proxy: &LossyProxy) {
    if driver() == TestDriver::Postgres {
        proxy.lose(Lose::Request, "create table notes");
    } else {
        proxy.lose_times(
            Lose::Request,
            "create table if not exists tenant_migrations",
            2,
        );
    }
}

/// [`served`], by a process that has never seen the tenant: one that has goes on for a while with
/// what it knows.
async fn served_anew(test: &'static str, key: &str) -> Result<u64, String> {
    let central = format!("{PREFIX}{}", process_key(&format!("r10l_{test}")));
    let fresh = process(test, &server_of(test).unwrap(), &central);
    let now = served(&fresh, key).await;
    fresh
        .scope(async || {
            laravel::db::connection(support::CENTRAL)
                .unwrap()
                .disconnect();
        })
        .await;
    now
}

async fn registered(app: &Application, key: &str) {
    app.scope(async || {
        TenantRecord::register(key, "Acme").await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn a_failed_run_leaves_what_the_next_one_finished() {
    if driver() != TestDriver::Sqlite {
        Box::pin(a_failed_run("failedrun")).await;
    }
}

#[tokio::test]
async fn a_failed_run_leaves_what_the_next_one_finished_with_mysql_users() {
    if driver() == TestDriver::MySql {
        Box::pin(a_failed_run("users_failed")).await;
    }
}

#[tokio::test]
async fn a_failed_run_leaves_what_the_next_one_finished_with_postgres_roles() {
    if driver() == TestDriver::Postgres {
        Box::pin(a_failed_run("roles_failed")).await;
    }
}

/// The first run is about to drop its database. The second has made its last check of the
/// migration lock, loses it, and only then writes `ready`.
#[tokio::test]
async fn a_late_ready_isnt_dropped() {
    if driver() == TestDriver::Sqlite {
        return;
    }
    let test = "lateready";
    with_rivals(
        test,
        async |ours, theirs, (proxy, gate), (behind, direct)| {
            let key = unique_key("r");
            registered(direct, &key).await;
            let create = format!("tenants:create-database --tenant={key} --migrate");
            fail_migrating(proxy);
            gate.arm();
            let first = started(ours, &create);
            gate.until_shut().await;
            proxy.cut();
            let ready = behind.hold("(1, 'ready')");
            let dropping = proxy.hold(&format!("drop database {}{key}", prefixes(test)[0]));
            let second = started(theirs, &create);
            assert!(ready.reached().await, "the second never wrote `ready`");
            behind.cut_where("pg_advisory_lock(");
            behind.cut_where("tenancy_migrate:");
            gate.open();
            // It may find the second's run and leave the database, and then drops nothing.
            let _ = tokio::time::timeout(Duration::from_secs(5), dropping.reached()).await;
            ready.release();
            let second = second.await.unwrap();
            let wrote = note(direct, &key).await;
            dropping.release();
            let first = first.await.unwrap();
            let now = served(direct, &key).await;
            assert!(
                wrote.is_err() || now == Ok(1),
                "what a finished tenant wrote is gone ({now:?}): {} and {}",
                first.1,
                second.1
            );
        },
    )
    .await;
}

/// On MySQL a restore is cut while it replaces the marker. Until 0.5 the database then had none,
/// or one that said nothing, and no command would touch it.
#[tokio::test]
async fn a_restore_cut_at_its_marker_can_be_run_again() {
    if driver() != TestDriver::MySql {
        return;
    }
    for at in [
        "create table tenant_provisioning",
        "insert into tenant_provisioning",
        "rename table",
    ] {
        with_processes("cutmarker", async |ours, theirs, proxy, _| {
            let key = unique_key("c");
            provisioned(theirs, &key).await;
            note(theirs, &key).await.unwrap();
            let (dir, restore) = backed_up(theirs, &key).await;
            proxy.lose(Lose::Request, at);
            let first = run(ours, &restore).await;
            assert_eq!(first.0, 1, "{at}: nothing was lost: {}", first.1);
            let refused = served_anew("cutmarker", &key).await;
            assert!(refused.is_err(), "{at}: served half restored: {refused:?}");
            let again = run(theirs, &restore).await;
            std::fs::remove_dir_all(&dir).unwrap();
            assert_eq!(again.0, 0, "{at}: {} after {}", again.1, first.1);
            assert_eq!(served(theirs, &key).await, Ok(1), "{at}: {}", again.1);
        })
        .await;
    }
}

/// The reply to the statement that puts the backup's marker in place is lost: it's done, so the
/// restore is. Nothing of how it was done is left in the tenant's database.
#[tokio::test]
async fn a_restore_whose_marker_is_in_place_is_done() {
    if driver() != TestDriver::MySql {
        return;
    }
    let test = "swapped";
    for lost in [None, Some("rename table"), Some("drop table if exists")] {
        with_processes(test, async |ours, theirs, proxy, _| {
            let key = unique_key("w");
            provisioned(theirs, &key).await;
            note(theirs, &key).await.unwrap();
            let (dir, restore) = backed_up(theirs, &key).await;
            let database = format!("{}{key}", prefixes(test)[0]);
            if let Some(statement) = lost {
                // The dump has statements like it, for tables it doesn't name with the database.
                let of = format!("{statement} {database}.");
                proxy.lose(Lose::Reply, &of);
            }
            let restored = run(ours, &restore).await;
            std::fs::remove_dir_all(&dir).unwrap();
            assert_eq!(restored.0, 0, "{lost:?}: {}", restored.1);
            assert_eq!(
                proxy.take_lost().is_some(),
                lost.is_some(),
                "{lost:?}: the statement wasn't sent"
            );
            assert_eq!(served(theirs, &key).await, Ok(1), "{lost:?}");
            let admin = support::admin_manager(&server_of(test).unwrap()).1.unwrap();
            let tables = admin
                .query(
                    "SELECT TABLE_NAME AS name FROM information_schema.TABLES \
                     WHERE TABLE_SCHEMA = ? AND TABLE_NAME LIKE 'tenant!_provisioning%' ESCAPE '!'",
                )
                .bind(&database)
                .select()
                .await
                .unwrap();
            let constraints = admin
                .query(
                    "SELECT CONSTRAINT_NAME AS name FROM information_schema.CHECK_CONSTRAINTS \
                     WHERE CONSTRAINT_SCHEMA = ?",
                )
                .bind(&database)
                .select()
                .await
                .unwrap();
            admin.close().await;
            let names = |rows: &[laravel::db::Row]| -> Vec<String> {
                rows.iter()
                    .map(|row| row.try_get::<String>("name").unwrap())
                    .collect()
            };
            assert_eq!(names(&tables), ["tenant_provisioning"], "{lost:?}");
            assert_eq!(
                names(&constraints),
                ["tenant_provisioning_chk_1"],
                "{lost:?}: the next backup couldn't be restored"
            );
        })
        .await;
    }
}

/// On PostgreSQL a restore is cut while it loads its copy, and the tenant is then removed for
/// good: no later restore will drop the copy.
#[tokio::test]
async fn a_removed_tenants_copy_goes_too() {
    if driver() != TestDriver::Postgres {
        return;
    }
    let test = "copyleft";
    with_processes(test, async |ours, theirs, proxy, _| {
        let key = unique_key("c");
        provisioned(theirs, &key).await;
        note(theirs, &key).await.unwrap();
        let (dir, restore) = backed_up(theirs, &key).await;
        // The load, and then what would drop its copy.
        let copies = format!("drop database {}restore_", prefixes(test)[0]);
        proxy.lose(Lose::Request, "create table public.notes");
        proxy.lose_times(Lose::Request, &copies, 5);
        let first = run(ours, &restore).await;
        proxy.lose_no_more();
        std::fs::remove_dir_all(&dir).unwrap();
        let copy = databases(test)
            .await
            .into_iter()
            .find(|name| name.contains("Restore_"))
            .expect("the cut restore left its copy");
        assert!(first.1.contains(&copy), "nothing said so: {}", first.1);
        let drop = format!("tenants:drop-database --tenant={key} --force");
        let removed = run(theirs, &drop).await;
        assert_eq!(removed.0, 0, "{}", removed.1);
        let left = databases(test).await;
        assert!(
            left.is_empty(),
            "the removed tenant's data is still in {left:?}"
        );
    })
    .await;
}

/// The same on SQLite, where a restore whose process was killed leaves the file it was copying to.
#[tokio::test]
async fn a_removed_tenants_copied_file_goes_too() {
    if driver() != TestDriver::Sqlite {
        return;
    }
    let test = "litecopy";
    with_processes(test, async |_, theirs, _, _| {
        let key = unique_key("c");
        provisioned(theirs, &key).await;
        let beside =
            |name: &str| support::sqlite_dir().join(format!("{}{key}{name}", prefixes(test)[0]));
        let left = [
            beside(".restore-abcdefghij123456"),
            beside(".restore-ABCDEFGHIJ123456-wal"),
        ];
        // Not a restore's, and another tenant's.
        let others = [
            beside(".restore-by-hand.sqlite"),
            beside("2.restore-abcdefghij123456"),
        ];
        for file in left.iter().chain(&others) {
            std::fs::write(file, "data").unwrap();
        }
        let drop = format!("tenants:drop-database --tenant={key} --force");
        let removed = run(theirs, &drop).await;
        let there: Vec<bool> = left
            .iter()
            .chain(&others)
            .map(|file| file.exists())
            .collect();
        for file in &others {
            std::fs::remove_file(file).unwrap();
        }
        assert_eq!(removed.0, 0, "{}", removed.1);
        assert_eq!(there, [false, false, true, true]);
    })
    .await;
}

/// A removal has checked whose the database is, and loses its connections before it marks it, or
/// as it does. The tenant is removed and made again meanwhile, and used: the first must not mark
/// the new database `dropping`, which only another removal would accept.
async fn a_late_removal(test: &'static str) {
    for at in ["its lock", "its mark"] {
        with_rivals(test, async |ours, _, (proxy, gate), (_, direct)| {
            let key = unique_key("l");
            provisioned(direct, &key).await;
            match (at, driver()) {
                ("its mark", _) => proxy.lose(Lose::Request, "'dropping'"),
                // The first is the lock on dropping the database.
                (_, TestDriver::Postgres) => {
                    proxy.lose_after(Lose::Request, "pg_advisory_lock(", 1);
                }
                _ if has_accounts(test) => {
                    proxy.lose(Lose::Request, "from tenant_provisioning");
                }
                _ => proxy.lose(Lose::Request, "tenancy_migrate:"),
            }
            gate.arm();
            let drop = format!("tenants:drop-database --tenant={key} --force");
            let create = format!("tenants:create-database --tenant={key} --migrate");
            let first = started(ours, &drop);
            gate.until_shut().await;
            proxy.cut();
            for command in [&drop, &create] {
                let ran = run(direct, command).await;
                assert_eq!(ran.0, 0, "{at}: {}", ran.1);
            }
            note(direct, &key).await.unwrap();
            gate.open();
            let first = first.await.unwrap();
            assert_eq!(
                served_anew(test, &key).await,
                Ok(1),
                "{at}: the next tenant is refused: {}",
                first.1
            );
            assert_ne!(first.0, 0, "{at}: {}", first.1);
        })
        .await;
    }
}

#[tokio::test]
async fn a_late_removal_leaves_the_next_tenant() {
    if driver() != TestDriver::Sqlite {
        Box::pin(a_late_removal("lateremoval")).await;
    }
}

#[tokio::test]
async fn a_late_removal_leaves_the_next_tenant_with_mysql_users() {
    if driver() == TestDriver::MySql {
        Box::pin(a_late_removal("users_late")).await;
    }
}

/// A rotation that lost its lock left the account with a password nothing stores, and the stored
/// one behind it. `--discard-old` throws that one away, and then can't connect for a moment.
#[tokio::test]
async fn a_discard_that_cant_connect_doesnt_lock_the_tenant() {
    let test = "users_discard";
    with_rivals(test, async |ours, _, (proxy, _), (_, direct)| {
        let key = unique_key("e");
        provisioned(direct, &key).await;
        let admin = support::admin_manager(&server_of(test).unwrap()).1.unwrap();
        let users = support::leftover_mysql_users(&admin).await;
        let (user, host) = users
            .into_iter()
            .find(|(user, _)| user.starts_with(&user_prefix(test)))
            .expect("the tenant's user");
        admin
            .query(laravel::db::AssertSqlSafe(format!(
                "ALTER USER `{user}`@`{host}` IDENTIFIED BY 'nothing-stores-this-123' \
                 RETAIN CURRENT PASSWORD"
            )))
            .unprepared()
            .await
            .unwrap();
        admin.close().await;
        assert!(stored_logs_in(test, direct, &key).await);
        let discarding = proxy.hold("discard old password");
        let discard = format!("tenants:db-users --discard-old --tenant={key}");
        let first = started(ours, &discard);
        assert!(discarding.reached().await, "nothing was discarded");
        // Two tries to log in, each sent twice.
        proxy.lose_times(Lose::Request, "select 1", 4);
        discarding.release();
        let first = first.await.unwrap();
        proxy.lose_no_more();
        assert!(
            stored_logs_in(test, direct, &key).await,
            "the tenant is locked out: {}",
            first.1
        );
    })
    .await;
}

/// A removal's `DROP USER` is on its way when both its locks go, and the tenant is made again under
/// its key: the new tenant has an account of its own, which that statement doesn't name.
#[tokio::test]
async fn a_late_drop_user_leaves_the_next_tenants() {
    let test = "users_lateuser";
    with_rivals(test, async |ours, _, (proxy, gate), (_, direct)| {
        let key = unique_key("d");
        provisioned(direct, &key).await;
        let dropping = proxy.hold("drop user if exists");
        let drop = format!("tenants:drop-database --tenant={key} --force");
        let first = started(ours, &drop);
        assert!(dropping.reached().await, "no account was dropped");
        // Its locks go, and it can't take them again; the statement is already past them.
        gate.arm();
        proxy.cut_where("tenant_database_user_locks where name");
        proxy.cut_where("get_lock('tenancy_drop");
        let create = format!("tenants:create-database --tenant={key} --migrate");
        let ran = run(direct, &create).await;
        assert_eq!(ran.0, 0, "{}", ran.1);
        note(direct, &key).await.unwrap();
        assert!(stored_logs_in(test, direct, &key).await);
        gate.open();
        dropping.release();
        let first = first.await.unwrap();
        assert!(
            stored_logs_in(test, direct, &key).await,
            "the next tenant's account is gone: {}",
            first.1
        );
        assert_eq!(served_anew(test, &key).await, Ok(1), "{}", first.1);
    })
    .await;
}

/// The same on PostgreSQL, where roles that have been granted something can't be dropped: the
/// next tenant's haven't been yet.
#[tokio::test]
async fn a_late_drop_role_leaves_the_next_tenants() {
    let test = "roles_laterole";
    with_rivals(test, async |ours, theirs, (proxy, _), (behind, direct)| {
        let key = unique_key("d");
        provisioned(direct, &key).await;
        let dropping = proxy.hold("drop role if exists");
        let drop = format!("tenants:drop-database --tenant={key} --force");
        let first = started(ours, &drop);
        assert!(dropping.reached().await, "no role was dropped");
        proxy.cut_where("tenant_database_user_locks where name");
        proxy.cut_where("set_config('application_name'");
        // Its database is there, and nothing has been granted on it.
        let granting = behind.hold("revoke all on database");
        let create = format!("tenants:create-database --tenant={key} --migrate");
        let second = started(theirs, &create);
        assert!(granting.reached().await, "nothing was granted");
        dropping.release();
        let first = first.await.unwrap();
        granting.release();
        let second = second.await.unwrap();
        assert_eq!(second.0, 0, "{} after {}", second.1, first.1);
        note(direct, &key).await.unwrap();
        assert!(
            stored_logs_in(test, direct, &key).await,
            "the next tenant's roles are gone: {}",
            first.1
        );
    })
    .await;
}

/// An account that couldn't be dropped with its tenant, which has been made again since: the
/// doctor names it, and the tenant's own is left alone when it's dropped.
#[tokio::test]
async fn an_account_left_by_a_removal_is_reported_beside_the_next_tenants() {
    let test = "users_leftbehind";
    with_rivals(test, async |ours, _, (proxy, _), (_, direct)| {
        let key = unique_key("b");
        provisioned(direct, &key).await;
        proxy.lose_times(Lose::Request, "drop user if exists", 2);
        let drop = format!("tenants:drop-database --tenant={key} --force");
        let first = run(ours, &drop).await;
        assert!(first.1.contains("NOT dropped"), "{}", first.1);
        proxy.lose_no_more();
        let create = format!("tenants:create-database --tenant={key} --migrate");
        let made = run(direct, &create).await;
        assert_eq!(made.0, 0, "{}", made.1);
        note(direct, &key).await.unwrap();
        let left = || async {
            let admin = support::admin_manager(&server_of(test).unwrap()).1.unwrap();
            let users = support::leftover_mysql_users(&admin).await;
            admin.close().await;
            users
                .into_iter()
                .filter(|(user, _)| user.starts_with(&user_prefix(test)))
                .count()
        };
        assert_eq!(left().await, 2);
        let doctor = run(direct, "tenants:doctor").await;
        assert_ne!(doctor.0, 0, "{}", doctor.1);
        assert!(doctor.1.contains("Leftover MySQL account"), "{}", doctor.1);
        assert_eq!(served_anew(test, &key).await, Ok(1));
        // It goes with the tenant's next removal.
        let again = run(direct, &drop).await;
        assert_eq!(again.0, 0, "{}", again.1);
        assert_eq!(left().await, 0, "{}", again.1);
    })
    .await;
}

/// The server refuses a rotation's new password, so the rotation locks the account. Before that
/// statement arrives the lock is lost, and another process repairs the account.
#[tokio::test]
async fn a_late_account_lock_leaves_the_next_password_working() {
    let test = "users_latelock";
    with_rivals(test, async |ours, _, (proxy, gate), (_, direct)| {
        let key = unique_key("k");
        provisioned(direct, &key).await;
        let setting = proxy.hold("retain current password");
        let first = started(ours, &format!("tenants:db-users --rotate --tenant={key}"));
        assert!(setting.reached().await, "no password was set");
        // It can't log in with the new one until somebody has changed the account by hand.
        gate.close();
        setting.release();
        tokio::time::sleep(Duration::from_millis(500)).await;
        let admin = support::admin_manager(&server_of(test).unwrap()).1.unwrap();
        let users = support::leftover_mysql_users(&admin).await;
        let (user, host) = users
            .into_iter()
            .find(|(user, _)| user.starts_with(&user_prefix(test)))
            .expect("the tenant's user");
        for change in [
            "IDENTIFIED BY 'set-by-hand-1234567890'",
            "DISCARD OLD PASSWORD",
        ] {
            admin
                .query(laravel::db::AssertSqlSafe(format!(
                    "ALTER USER `{user}`@`{host}` {change}"
                )))
                .unprepared()
                .await
                .unwrap();
        }
        admin.close().await;
        let locking = proxy.hold("account lock");
        gate.open();
        assert!(locking.reached().await, "the account wasn't locked");
        assert_eq!(proxy.cut_number(lock_connection(proxy)), 1);
        let repair = format!("tenants:db-users --rotate --repair --tenant={key}");
        let second = run(direct, &repair).await;
        assert_eq!(second.0, 0, "{}", second.1);
        assert!(stored_logs_in(test, direct, &key).await, "{}", second.1);
        locking.release();
        let first = first.await.unwrap();
        assert_ne!(first.0, 0, "{}", first.1);
        assert!(
            stored_logs_in(test, direct, &key).await,
            "the tenant is locked out: {}",
            first.1
        );
    })
    .await;
}

/// A failed provisioning run has marked its database and can't drop it, as when it lost its lock.
/// The next run makes the tenant, with nobody dropping anything first.
async fn a_run_after_a_failed_one(test: &'static str) {
    with_rivals(test, async |ours, _, (proxy, _), (_, direct)| {
        let key = unique_key(if is_untracked(test) { "loose" } else { "a" });
        registered(direct, &key).await;
        let create = format!("tenants:create-database --tenant={key} --migrate");
        fail_migrating(proxy);
        proxy.lose_times(Lose::Request, "drop database", 20);
        let first = run(ours, &create).await;
        proxy.lose_no_more();
        assert_ne!(first.0, 0, "{}", first.1);
        assert_eq!(databases(test).await.len(), 1, "{}", first.1);
        let second = run(direct, &create).await;
        assert_eq!(second.0, 0, "{} after {}", second.1, first.1);
        note(direct, &key).await.unwrap();
        assert_eq!(served_anew(test, &key).await, Ok(1));
    })
    .await;
}

#[tokio::test]
async fn a_database_a_failed_run_marked_is_made_anew() {
    if driver() != TestDriver::Sqlite {
        Box::pin(a_run_after_a_failed_one("markleft")).await;
    }
}

/// With an account of its own, which the next run makes or finds.
#[tokio::test]
async fn a_database_a_failed_run_marked_is_made_anew_with_its_account() {
    if driver() == TestDriver::MySql {
        Box::pin(a_run_after_a_failed_one("users_markleft")).await;
    } else if driver() == TestDriver::Postgres {
        Box::pin(a_run_after_a_failed_one("roles_markleft")).await;
    }
}

#[tokio::test]
async fn an_untracked_database_a_failed_run_marked_is_made_anew() {
    if driver() != TestDriver::Sqlite {
        Box::pin(a_run_after_a_failed_one("loosemarkleft")).await;
    }
}

/// Both runs lose their locks. The second is migrating when the first marks the database as
/// failed, and loses its connections too. A third makes the tenant.
#[tokio::test]
async fn a_run_after_two_that_lost_their_locks_makes_the_tenant() {
    if driver() == TestDriver::Sqlite {
        return;
    }
    let test = "twolost";
    with_rivals(
        test,
        async |ours, theirs, (proxy, gate), (behind, direct)| {
            let key = unique_key("w");
            registered(direct, &key).await;
            let create = format!("tenants:create-database --tenant={key} --migrate");
            fail_migrating(proxy);
            gate.arm();
            let first = started(ours, &create);
            gate.until_shut().await;
            proxy.cut();
            let ready = behind.hold("(1, 'ready')");
            let second = started(theirs, &create);
            assert!(ready.reached().await, "the second never wrote `ready`");
            behind.cut_where("pg_advisory_lock(");
            behind.cut_where("tenancy_migrate:");
            proxy.lose_times(Lose::Request, "drop database", 20);
            gate.open();
            let first = first.await.unwrap();
            ready.release();
            let second = second.await.unwrap();
            proxy.lose_no_more();
            let third = run(direct, &create).await;
            assert_eq!(third.0, 0, "{} after {} and {}", third.1, first.1, second.1);
            assert_eq!(served_anew(test, &key).await, Ok(0));
        },
    )
    .await;
}

/// A removal looked at its lock, and loses its connections before it marks the database. Another
/// process restores the tenant, which keeps its identity, and it's used. The removal then says it
/// didn't go on, so it must leave the tenant as it is.
async fn a_removal_after_a_restore(test: &'static str) {
    with_rivals(test, async |ours, _, (proxy, gate), (_, direct)| {
        let key = unique_key(if is_untracked(test) { "loose" } else { "m" });
        provisioned(direct, &key).await;
        note(direct, &key).await.unwrap();
        let (dir, restore) = backed_up(direct, &key).await;
        let marking = proxy.hold("create table if not exists");
        let drop = format!("tenants:drop-database --tenant={key} --force");
        let first = started(ours, &drop);
        assert!(marking.reached().await, "nothing was marked");
        gate.close();
        marking.abandon();
        proxy.cut();
        let restored = run(direct, &restore).await;
        assert_eq!(restored.0, 0, "{}", restored.1);
        note(direct, &key).await.unwrap();
        gate.open();
        let first = first.await.unwrap();
        let now = served_anew(test, &key).await;
        let again = run(direct, &restore).await;
        std::fs::remove_dir_all(&dir).unwrap();
        assert_ne!(first.0, 0, "{}", first.1);
        assert_eq!(now, Ok(2), "{}", first.1);
        assert_eq!(again.0, 0, "{}", again.1);
    })
    .await;
}

#[tokio::test]
async fn a_failed_removal_leaves_the_restored_tenant() {
    if driver() != TestDriver::Sqlite {
        Box::pin(a_removal_after_a_restore("markafter")).await;
    }
}

#[tokio::test]
async fn a_failed_removal_leaves_the_restored_untracked_tenant() {
    if driver() != TestDriver::Sqlite {
        Box::pin(a_removal_after_a_restore("looseafter")).await;
    }
}

/// Drop a database as the server's admin, as a person would.
async fn dropped_by_hand(test: &str, database: &str) {
    let (manager, admin) = support::admin_manager(&server_of(test).unwrap());
    manager.drop(database).await.unwrap();
    if let Some(admin) = admin {
        admin.close().await;
    }
}

/// A tenant's database is missing, and a removal loses its connections as it clears the tenant's
/// identity. Another process restores the tenant, with the same identity, before the removal sends
/// that again: the restored tenant must keep it. Also when the second answer is lost.
#[tokio::test]
async fn a_late_clear_leaves_the_restored_tenant() {
    if driver() == TestDriver::Sqlite {
        return;
    }
    let test = "lateclear";
    for unanswered in [false, true] {
        with_rivals(test, async |ours, _, (proxy, gate), (_, direct)| {
            let key = unique_key("c");
            provisioned(direct, &key).await;
            note(direct, &key).await.unwrap();
            let (dir, restore) = backed_up(direct, &key).await;
            dropped_by_hand(test, &format!("{}{key}", prefixes(test)[0])).await;
            let clearing = proxy.hold("update tenants set");
            let drop = format!("tenants:drop-database --tenant={key} --force");
            let first = started(ours, &drop);
            assert!(clearing.reached().await, "the identity was never cleared");
            gate.close();
            clearing.abandon();
            proxy.cut();
            let restored = run(direct, &restore).await;
            std::fs::remove_dir_all(&dir).unwrap();
            assert_eq!(restored.0, 0, "{}", restored.1);
            if unanswered {
                proxy.lose(Lose::Reply, "update tenants set");
            }
            gate.open();
            let first = first.await.unwrap();
            let now = served_anew(test, &key).await;
            assert_eq!(now, Ok(1), "unanswered: {unanswered}: {}", first.1);
            assert_ne!(first.0, 0, "unanswered: {unanswered}: {}", first.1);
        })
        .await;
    }
}

/// A rotation set a new password, and loses every connection before it has tried it. Another
/// process discards the previous one, which gives the account its stored password back, and the
/// tenant is used. The rotation then finds its own password refused, which says nothing about the
/// account: it must not lock it.
#[tokio::test]
async fn a_rotation_overtaken_by_a_discard_doesnt_lock_the_account() {
    let test = "users_undone";
    with_rivals(test, async |ours, _, (proxy, gate), (_, direct)| {
        let key = unique_key("o");
        provisioned(direct, &key).await;
        let setting = proxy.hold("retain current password");
        let first = started(ours, &format!("tenants:db-users --rotate --tenant={key}"));
        assert!(setting.reached().await, "no password was set");
        gate.arm();
        proxy.lose(Lose::Request, "select @@max_allowed_packet");
        setting.release();
        gate.until_shut().await;
        proxy.cut();
        let discard = format!("tenants:db-users --discard-old --tenant={key}");
        let second = run(direct, &discard).await;
        assert_eq!(second.0, 0, "{}", second.1);
        note(direct, &key).await.unwrap();
        gate.open();
        let first = first.await.unwrap();
        assert!(
            stored_logs_in(test, direct, &key).await,
            "the tenant is locked out: {}",
            first.1
        );
        assert_eq!(served_anew(test, &key).await, Ok(1), "{}", first.1);
    })
    .await;
}

/// A restore lost its lock as it put its marker in place. Another one restored the tenant, which
/// has been used since: running the first again would throw that away, so it mustn't say to.
#[tokio::test]
async fn a_restore_overtaken_at_its_marker_says_so() {
    if driver() != TestDriver::MySql {
        return;
    }
    let test = "overswap";
    with_rivals(test, async |ours, _, (proxy, gate), (_, direct)| {
        let key = unique_key("o");
        provisioned(direct, &key).await;
        note(direct, &key).await.unwrap();
        let (dir, restore) = backed_up(direct, &key).await;
        let swapping = proxy.hold("rename table");
        let first = started(ours, &restore);
        assert!(
            swapping.reached().await,
            "the marker was never put in place"
        );
        // It can't take the lock back until the other one is done.
        gate.close();
        swapping.abandon();
        proxy.cut();
        let second = run(direct, &restore).await;
        assert_eq!(second.0, 0, "{}", second.1);
        note(direct, &key).await.unwrap();
        gate.open();
        let first = first.await.unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(served_anew(test, &key).await, Ok(2), "{}", first.1);
        assert_ne!(first.0, 0, "{}", first.1);
        assert!(
            first
                .1
                .contains("check the tenant before running the restore again"),
            "it's another restore's, and in use: {}",
            first.1
        );
    })
    .await;
}

/// A tenant's own routine has, in a comment, the lines a restore looks for to find the marker.
#[tokio::test]
async fn a_backup_with_the_markers_line_in_a_routine_restores() {
    if driver() != TestDriver::MySql {
        return;
    }
    let test = "lookalike";
    with_rivals(test, async |ours, _, _, (_, direct)| {
        let key = unique_key("r");
        provisioned(direct, &key).await;
        note(direct, &key).await.unwrap();
        let database = format!("{}{key}", prefixes(test)[0]);
        let url = with_database_name(&server_of(test).unwrap(), &database);
        let config = laravel::config::database::ConnectionConfig::new(url);
        let connection = laravel::db::manager().connect(config).unwrap();
        connection
            .query(
                "CREATE PROCEDURE p()\nBEGIN\n/*\nDELIMITER ;\n\
                 DROP TABLE IF EXISTS `tenant_provisioning`;\nUNLOCK TABLES;\n*/\nSELECT 1;\nEND",
            )
            .unprepared()
            .await
            .unwrap();
        connection.close().await;
        let (dir, restore) = backed_up(direct, &key).await;
        let restored = run(ours, &restore).await;
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(restored.0, 0, "{}", restored.1);
        assert_eq!(served_anew(test, &key).await, Ok(1));
    })
    .await;
}

/// A removal goes to drop the copy a cut restore left, and the drop that restore had sent for it
/// runs first. The copy is gone either way, so the removal goes on.
#[tokio::test]
async fn a_removal_goes_on_when_a_restores_copy_went_first() {
    if driver() != TestDriver::Postgres {
        return;
    }
    let test = "copygone";
    with_rivals(test, async |ours, theirs, (proxy, _), (rival, direct)| {
        let key = unique_key("g");
        provisioned(direct, &key).await;
        note(direct, &key).await.unwrap();
        let (dir, restore) = backed_up(direct, &key).await;
        let copies = format!("drop database {}restore_", prefixes(test)[0]);
        rival.lose(Lose::Request, "create table public.notes");
        rival.lose_times(Lose::Request, &copies, 5);
        let _ = run(theirs, &restore).await;
        rival.lose_no_more();
        std::fs::remove_dir_all(&dir).unwrap();
        let copy = databases(test)
            .await
            .into_iter()
            .find(|name| name.contains("Restore_"))
            .expect("the cut restore left its copy");
        let dropping = proxy.hold(&copies);
        let drop = format!("tenants:drop-database --tenant={key} --force");
        let removing = started(ours, &drop);
        assert!(dropping.reached().await, "the copy was left");
        dropped_by_hand(test, &copy).await;
        dropping.release();
        let removed = removing.await.unwrap();
        assert_eq!(removed.0, 0, "{}", removed.1);
        assert_eq!(databases(test).await, Vec::<String>::new());
    })
    .await;
}

/// A removal has dropped the database and is dropping the tenant's roles when both its locks go.
/// Another process makes the tenant again, and keeps the roles it finds: what they have in the new
/// database must keep them.
#[tokio::test]
async fn a_late_drop_of_postgres_roles_leaves_the_next_tenants() {
    let test = "roles_late";
    with_rivals(test, async |ours, _, (proxy, _), (_, direct)| {
        let key = unique_key("l");
        provisioned(direct, &key).await;
        let database = format!("{}{key}", prefixes(test)[0]);
        let dropping = proxy.hold(&format!("drop database {database}"));
        let drop = format!("tenants:drop-database --tenant={key} --force");
        let first = started(ours, &drop);
        assert!(dropping.reached().await, "the database wasn't dropped");
        // After it looked for a new database, and before it drops the roles.
        let ending = proxy.hold("pg_terminate_backend(pid)");
        dropping.release();
        assert!(ending.reached().await, "the roles weren't dropped");
        // With roles the lock on dropping the database is a row and a marked session.
        assert!(proxy.cut_where("tenant_database_user_locks where name") >= 1);
        assert!(proxy.cut_where("set_config('application_name'") >= 1);
        let create = format!("tenants:create-database --tenant={key} --migrate");
        let made = run(direct, &create).await;
        assert_eq!(made.0, 0, "{}", made.1);
        note(direct, &key).await.unwrap();
        ending.release();
        let first = first.await.unwrap();
        assert!(
            stored_logs_in(test, direct, &key).await,
            "the next tenant's roles are gone: {}",
            first.1
        );
        assert_eq!(served_anew(test, &key).await, Ok(1), "{}", first.1);
    })
    .await;
}

/// A restore loses its connections as it makes its copy (PostgreSQL). Another process removes the
/// tenant, and says so. The restore goes on, and fails: nothing of the removed tenant may be left.
async fn a_restore_after_the_removal(test: &'static str) {
    with_rivals(test, async |ours, _, (proxy, gate), (_, direct)| {
        let key = unique_key(if is_untracked(test) { "loose" } else { "g" });
        provisioned(direct, &key).await;
        note(direct, &key).await.unwrap();
        let (dir, restore) = backed_up(direct, &key).await;
        let copying = proxy.hold(&format!("create database {}restore_", prefixes(test)[0]));
        let first = started(ours, &restore);
        assert!(copying.reached().await, "no copy was made");
        gate.close();
        copying.abandon();
        proxy.cut();
        let drop = format!("tenants:drop-database --tenant={key} --force");
        let removed = run(direct, &drop).await;
        gate.open();
        let first = first.await.unwrap();
        let left = databases(test).await;
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(removed.0, 0, "{}", removed.1);
        assert_ne!(first.0, 0, "{}", first.1);
        assert_eq!(
            left,
            Vec::<String>::new(),
            "the removed tenant's data is still there: {}",
            first.1
        );
    })
    .await;
}

#[tokio::test]
async fn a_restore_after_the_removal_leaves_no_copy() {
    if driver() == TestDriver::Postgres {
        Box::pin(a_restore_after_the_removal("aftercopy")).await;
    }
}

#[tokio::test]
async fn a_restore_after_the_removal_leaves_no_copy_untracked() {
    if driver() == TestDriver::Postgres {
        Box::pin(a_restore_after_the_removal("looseaftercopy")).await;
    }
}

/// A rotation loses its connections with the update that stores its new password (MySQL). Another
/// process discards the old one, which gives the account its stored password back. The update is
/// sent again, and changes the row: the account must log in with what's stored then.
#[tokio::test]
async fn a_password_stored_after_a_discard_logs_in() {
    let test = "users_latestore";
    with_rivals(test, async |ours, _, (proxy, gate), (_, direct)| {
        let key = unique_key("l");
        provisioned(direct, &key).await;
        note(direct, &key).await.unwrap();
        let storing = proxy.hold("update tenant_database_users set password");
        let first = started(ours, &format!("tenants:db-users --rotate --tenant={key}"));
        assert!(storing.reached().await, "nothing was stored");
        gate.close();
        storing.abandon();
        proxy.cut();
        let discard = format!("tenants:db-users --discard-old --tenant={key}");
        let second = run(direct, &discard).await;
        assert_eq!(second.0, 0, "{}", second.1);
        assert_eq!(served_anew(test, &key).await, Ok(1), "{}", second.1);
        gate.open();
        let first = first.await.unwrap();
        assert!(
            stored_logs_in(test, direct, &key).await,
            "the tenant is locked out: {}",
            first.1
        );
        assert_eq!(served_anew(test, &key).await, Ok(1), "{}", first.1);
    })
    .await;
}

/// As `a_password_stored_after_a_discard_logs_in`, but the late update lands between the discard's
/// second read of the row and the statement that gives the account the password it read.
#[tokio::test]
async fn a_password_stored_during_a_discards_restore_logs_in() {
    let test = "users_stored_during";
    with_rivals(
        test,
        async |ours, theirs, (proxy, gate), (other, direct)| {
            let key = unique_key("l");
            provisioned(direct, &key).await;
            note(direct, &key).await.unwrap();
            let storing = proxy.hold("update tenant_database_users set password");
            let first = started(ours, &format!("tenants:db-users --rotate --tenant={key}"));
            assert!(storing.reached().await, "nothing was stored");
            gate.close();
            storing.abandon();
            proxy.cut();
            let restoring = other.hold("set @tenancy_password = ?");
            let second = started(
                theirs,
                &format!("tenants:db-users --discard-old --tenant={key}"),
            );
            assert!(restoring.reached().await, "the discard restored nothing");
            gate.open();
            let _ = tokio::time::timeout(std::time::Duration::from_secs(20), first).await;
            restoring.release();
            let second = second.await.unwrap();
            assert!(
                stored_logs_in(test, direct, &key).await,
                "the tenant is locked out; the discard said: {}",
                second.1
            );
        },
    )
    .await;
}

/// The live database's `DROP` runs, its reply is lost, and another process then holds nothing: the
/// restore can't go on, or finishes. Whatever it says, nothing else's database may go, and running
/// it again must bring the backup back and leave no copy.
#[tokio::test]
async fn a_restore_that_loses_its_live_drop_can_be_run_again() {
    if driver() != TestDriver::Postgres {
        return;
    }
    let test = "lost_live_drop";
    for shut in [false, true] {
        with_rivals(test, async |ours, _, (proxy, gate), (_, direct)| {
            let (key, other) = (unique_key("g"), unique_key("h"));
            for key in [&key, &other] {
                provisioned(direct, key).await;
                note(direct, key).await.unwrap();
            }
            let (dir, restore) = backed_up(direct, &key).await;
            proxy.lose(
                Lose::Reply,
                &format!("drop database {}{key}", prefixes(test)[0]),
            );
            proxy.lose(
                Lose::Reply,
                &format!("drop database if exists {}{key}", prefixes(test)[0]),
            );
            if shut {
                gate.arm();
            }
            let first = started(ours, &restore);
            if shut {
                let _ = tokio::time::timeout(std::time::Duration::from_secs(10), gate.until_shut())
                    .await;
                gate.close();
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                gate.open();
            }
            let _ = first.await.unwrap();
            let again = run(direct, &restore).await;
            std::fs::remove_dir_all(&dir).unwrap();
            assert_eq!(again.0, 0, "{}", again.1);
            assert_eq!(served_anew(test, &key).await, Ok(1));
            assert_eq!(served_anew(test, &other).await, Ok(1));
            assert_eq!(databases(test).await.len(), 2, "a copy was left");
        })
        .await;
    }
}

/// As `a_late_clear_leaves_the_restored_tenant`, and the server gets to the first statement only
/// once the removal has finished: it must not clear the restored tenant's identity then either.
#[tokio::test]
async fn a_clear_that_runs_after_the_removal_leaves_the_restored_tenant() {
    if driver() == TestDriver::Sqlite {
        return;
    }
    let test = "lastclear";
    with_rivals(test, async |ours, _, (proxy, gate), (_, direct)| {
        let key = unique_key("c");
        provisioned(direct, &key).await;
        note(direct, &key).await.unwrap();
        let (dir, restore) = backed_up(direct, &key).await;
        dropped_by_hand(test, &format!("{}{key}", prefixes(test)[0])).await;
        let clearing = proxy.hold("update tenants set");
        let drop = format!("tenants:drop-database --tenant={key} --force");
        let first = started(ours, &drop);
        assert!(clearing.reached().await, "the identity was never cleared");
        gate.close();
        clearing.abandon();
        // Not the abandoned statement's: that one is still on its way.
        let locks = if driver() == TestDriver::Postgres {
            "pg_advisory_lock("
        } else {
            "get_lock('tenancy_drop"
        };
        assert!(proxy.cut_where(locks) >= 1);
        let restored = run(direct, &restore).await;
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(restored.0, 0, "{}", restored.1);
        gate.open();
        let first = first.await.unwrap();
        assert_eq!(served_anew(test, &key).await, Ok(1), "{}", first.1);
        clearing.release();
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(
            served_anew(test, &key).await,
            Ok(1),
            "the restored tenant's identity was cleared: {}",
            first.1
        );
    })
    .await;
}

/// A restore stops after it dropped the tenant's database, at each of its later steps. The one
/// run next leaves the tenant down, or up, as it was before the first, whatever the backup says.
#[tokio::test]
async fn a_restore_run_again_keeps_the_maintenance_state() {
    if driver() == TestDriver::Sqlite {
        return;
    }
    let steps: &[(&str, &str)] = if driver() == TestDriver::MySql {
        &[
            ("create", "create database {db}"),
            ("mark", "insert into {db}.tenant_provisioning"),
            ("load", "lock tables tenant_provisioning_loaded"),
            ("swap", "rename table"),
        ]
    } else {
        &[("rename", "rename to {db}")]
    };
    let test = "keepsdown";
    for (step, needle) in steps {
        for was_down in [true, false] {
            with_rivals(test, async |ours, _, (proxy, gate), (_, direct)| {
                let key = unique_key("k");
                provisioned(direct, &key).await;
                note(direct, &key).await.unwrap();
                let (down, up) = (
                    format!("tenants:down --tenant={key} --message=Moving --retry=77"),
                    format!("tenants:up --tenant={key}"),
                );
                let (before, after) = if was_down { (&up, &down) } else { (&down, &up) };
                let ran = run(direct, before).await;
                assert_eq!(ran.0, 0, "{}", ran.1);
                let (dir, restore) = backed_up(direct, &key).await;
                let ran = run(direct, after).await;
                assert_eq!(ran.0, 0, "{}", ran.1);
                let database = format!("{}{key}", prefixes(test)[0]);
                let stopping = proxy.hold(&needle.replace("{db}", &database));
                let first = started(ours, &restore);
                assert!(stopping.reached().await, "{step}: it never got there");
                // The process is gone, and nothing it sent is left.
                first.abort();
                let _ = first.await;
                gate.close();
                proxy.cut();
                stopping.abandon();
                tokio::time::sleep(Duration::from_millis(300)).await;
                let again = run(direct, &restore).await;
                std::fs::remove_dir_all(&dir).unwrap();
                assert_eq!(again.0, 0, "{step}: {}", again.1);
                assert_eq!(
                    is_down(direct, &key).await,
                    was_down,
                    "{step}: it was down: {was_down}: {}",
                    again.1
                );
                if !was_down {
                    assert_eq!(served_anew(test, &key).await, Ok(1), "{step}");
                }
                let left = databases(test).await;
                assert_eq!(left, [database], "{step}: something was left");
                gate.open();
            })
            .await;
        }
    }
}

/// Two tenants whose names fell on one lock file until 0.7.0-beta.2. One's removal waits for its
/// migration, and the other is made and removed meanwhile.
#[tokio::test]
async fn tenants_never_share_a_drop_lock_file() {
    if driver() != TestDriver::Sqlite {
        return;
    }
    let test = "liteshared";
    with_rivals(test, async |ours, _, _, (_, direct)| {
        let number = |key: &str| {
            let name = format!("{}{key}", prefixes(test)[0]);
            <sha2::Sha256 as sha2::Digest>::digest(name.as_bytes())[0] % 64
        };
        let key = unique_key("x");
        let other = std::iter::repeat_with(|| unique_key("y"))
            .find(|other| number(other) == number(&key))
            .unwrap();
        provisioned(direct, &key).await;
        let file = format!("{}{key}.sqlite-lock", prefixes(test)[0]);
        let file = support::sqlite_dir().join(file);
        let url = format!("sqlite://{}?mode=rwc", file.display());
        let config = laravel::config::database::ConnectionConfig::new(url);
        let connection = laravel::db::manager().connect(config).unwrap();
        let mut migrating = connection.begin().await.unwrap();
        migrating
            .query("CREATE TABLE IF NOT EXISTS held (id INTEGER)")
            .statement()
            .await
            .unwrap();
        let drop = |key: &str| format!("tenants:drop-database --tenant={key} --force");
        let waiting = started(ours, &drop(&key));
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!waiting.is_finished());
        registered(direct, &other).await;
        let create = format!("tenants:create-database --tenant={other} --migrate");
        for command in [create, drop(&other)] {
            let started = std::time::Instant::now();
            let ran = run(direct, &command).await;
            assert_eq!(ran.0, 0, "{}", ran.1);
            assert!(started.elapsed() < Duration::from_secs(5), "it waited");
        }
        assert!(!waiting.is_finished(), "nothing was held");
        migrating.rollback().await.unwrap();
        connection.close().await;
        let waited = waiting.await.unwrap();
        assert_eq!(waited.0, 0, "{}", waited.1);
        // And they leave no file behind.
        let left: Vec<_> = std::fs::read_dir(support::sqlite_dir())
            .unwrap()
            .filter_map(|file| file.ok()?.file_name().into_string().ok())
            .filter(|name| name.starts_with(&prefixes(test)[0]))
            .collect();
        assert_eq!(left, Vec::<String>::new());
    })
    .await;
}
