//! Tenant schema dumps: `tenants:schema-dump` writes a tenant's schema, and a new tenant starts
//! from it. On the driver `TENANCY_TEST_DRIVER` selects.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::large_futures,
    missing_docs
)]

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};

use laravel::Application;
use laravel::db::Transaction;
use laravel::testing::MakesConsoleRequests as _;
use laravel_rust_tenancy::database::TenantDatabaseManager as _;
use laravel_rust_tenancy::migrations::TenantMigrations;
use laravel_rust_tenancy::resolvers::find_with;
use laravel_rust_tenancy::{TenantKey, Tenants, tenancy, tenant_migration};

use support::{Team, TestDriver, driver, url_or_unreachable, with_cleanup};

/// The tests register migrations for the whole process, so one at a time.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// How often the first migration ran.
static FIRST_RAN: AtomicUsize = AtomicUsize::new(0);

/// The migrations the application registers now.
static REGISTERED: Mutex<Option<TenantMigrations>> = Mutex::new(None);

fn register(migrations: TenantMigrations) {
    *REGISTERED.lock().unwrap_or_else(PoisonError::into_inner) = Some(migrations);
}

/// A table, a view on a view, a trigger and a routine: what a dump has to keep in order.
async fn first(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    FIRST_RAN.fetch_add(1, Ordering::SeqCst);
    let statements: &[&str] = match driver() {
        TestDriver::Postgres => &[
            "CREATE TABLE projects (id BIGSERIAL PRIMARY KEY, name TEXT NOT NULL, note TEXT)",
            "CREATE VIEW b_named AS SELECT name FROM projects",
            "CREATE VIEW a_named AS SELECT name FROM b_named",
            "CREATE FUNCTION set_note() RETURNS trigger LANGUAGE plpgsql SET search_path = public \
             AS $$ BEGIN NEW.note := 'made; by trigger'; RETURN NEW; END $$",
            "CREATE TRIGGER noted BEFORE INSERT ON projects FOR EACH ROW EXECUTE FUNCTION set_note()",
            "CREATE MATERIALIZED VIEW counted AS SELECT count(*) AS n FROM projects",
            "COMMENT ON TABLE projects IS E'first\n\\\\second'",
        ],
        TestDriver::MySql => &[
            "CREATE TABLE projects (id BIGINT AUTO_INCREMENT PRIMARY KEY, name VARCHAR(99) NOT NULL, note VARCHAR(99))",
            "CREATE VIEW b_named AS SELECT name FROM projects",
            "CREATE VIEW a_named AS SELECT name FROM b_named",
            r"CREATE TRIGGER noted BEFORE INSERT ON projects FOR EACH ROW SET NEW.note = 'it\'s \\ so'",
            r"CREATE TRIGGER earlier BEFORE INSERT ON projects FOR EACH ROW PRECEDES noted SET NEW.note = 'x'",
        ],
        TestDriver::Sqlite => &[
            "CREATE TABLE projects (id INTEGER PRIMARY KEY, name TEXT NOT NULL, note TEXT) -- kept",
            "CREATE VIEW b_named AS SELECT name FROM projects",
            "CREATE VIEW a_named AS SELECT name FROM b_named",
            "CREATE TRIGGER noted AFTER INSERT ON projects BEGIN \
             UPDATE projects SET note = 'made; by trigger' WHERE id = NEW.id; END",
        ],
    };
    for statement in statements {
        // MySQL prepares no `CREATE TRIGGER`.
        tx.query(support::q(statement)).unprepared().await?;
    }
    tx.query(support::q("INSERT INTO projects (name) VALUES ('seeded')"))
        .statement()
        .await?;
    Ok(())
}

async fn second(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(support::q("CREATE TABLE tasks (id BIGINT PRIMARY KEY)"))
        .statement()
        .await?;
    Ok(())
}

fn base() -> std::path::PathBuf {
    std::env::temp_dir().join(format!("tenancy_schema_{}", std::process::id()))
}

fn app() -> Application {
    support::database_builder(&url_or_unreachable(), |_| {})
        .with_config(|config, _| {
            config.app.base_path = base();
            if let Ok(bin) = std::env::var("TENANCY_TEST_PG_BIN") {
                config.set(laravel_rust_tenancy::backup::BackupTools {
                    pg_dump: format!("{bin}/pg_dump").into(),
                    ..Default::default()
                });
            }
        })
        .with_services(|app| {
            app.instance(Tenants::new(find_with(|key: TenantKey| async move {
                Ok(Some(Team(key.into())))
            })));
            app.bind(|_| async {
                Ok(REGISTERED
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone()
                    .unwrap_or_default())
            });
        })
        .create()
}

async fn insert_and_read(team: &Team) -> (String, String) {
    Box::pin(tenancy::run(team, async {
        let before = support::scalar("SELECT CAST(count(*) AS CHAR(9)) FROM projects").await;
        support::execute("INSERT INTO projects (name) VALUES ('new')").await;
        let after = support::scalar(
            "SELECT concat_ws('|', a.name, p.note) FROM a_named a JOIN projects p ON p.name = a.name \
             WHERE a.name = 'new'",
        )
        .await;
        (before.trim().to_owned(), after)
    }))
    .await
    .unwrap()
}

#[laravel::test(app = app)]
async fn a_new_tenant_starts_from_another_ones_schema(app: Application) {
    let Some(url) = support::database_url("schema_dump") else {
        return;
    };
    let _serial = SERIAL.lock().await;
    let both = || {
        TenantMigrations::new()
            .add("2026_01_01_000001_first", tenant_migration!(first))
            .add("2026_01_01_000002_second", tenant_migration!(second))
    };
    register(TenantMigrations::new().add("2026_01_01_000001_first", tenant_migration!(first)));
    let (old, new, squashed) = (
        support::unique_key("dumpold"),
        support::unique_key("dumpnew"),
        support::unique_key("dumpsq"),
    );
    let keys = [old.clone(), new.clone(), squashed.clone()];
    with_cleanup(&url, &keys, async {
        let tenants = laravel::resolve::<Tenants>().await.unwrap();
        tenants.provision(&Team(old.clone())).await.unwrap();
        assert_eq!(FIRST_RAN.load(Ordering::SeqCst), 1);

        // One that isn't up to date isn't a schema to start from.
        register(both());
        app.command(&format!("tenants:schema-dump --tenant={old}"))
            .await
            .assert_failed();
        register(TenantMigrations::new().add("2026_01_01_000001_first", tenant_migration!(first)));
        app.command(&format!("tenants:schema-dump --tenant={old}"))
            .await
            .assert_successful();
        let dump =
            std::fs::read_to_string(base().join("database/schema/tenant-schema.sql")).unwrap();
        assert!(
            !dump.contains("seeded") && !dump.contains("tenant_provisioning"),
            "{dump}"
        );

        // The dump, then only the migration it doesn't hold.
        register(both().with_schema_dump(dump.clone()));
        let report = tenants.provision(&Team(new.clone())).await.unwrap();
        assert_eq!(report.migrated, ["2026_01_01_000002_second"]);
        assert_eq!(FIRST_RAN.load(Ordering::SeqCst), 1, "the first ran again");
        let (rows, made) = insert_and_read(&Team(new.clone())).await;
        assert_eq!(rows, "0", "a dump has no rows");
        if driver() == TestDriver::MySql {
            assert_eq!(made, r"new|it's \ so");
        } else {
            assert_eq!(made, "new|made; by trigger");
        }
        if driver() == TestDriver::Postgres {
            let told =
                "SELECT (SELECT n::text FROM counted) || obj_description('projects'::regclass)";
            let team = Team(new.clone());
            let told = Box::pin(tenancy::run(&team, support::scalar(told)));
            assert_eq!(told.await.unwrap(), "0first\n\\second");
        }
        // Nothing is left to do, and an older tenant is migrated as always.
        for key in [&new, &old] {
            app.command(&format!("tenants:migrate --tenant={key}"))
                .await
                .assert_successful();
        }
        assert_eq!(insert_and_read(&Team(old.clone())).await.0, "1");

        // With the dumped migration gone from the code, new tenants still get its tables.
        register(
            TenantMigrations::new()
                .add("2026_01_01_000002_second", tenant_migration!(second))
                .with_schema_dump(dump),
        );
        tenants.provision(&Team(squashed.clone())).await.unwrap();
        assert_eq!(insert_and_read(&Team(squashed.clone())).await.0, "0");
    })
    .await;
    let _ = std::fs::remove_dir_all(base());
}

/// A file that isn't a dump, or is another driver's, stops provisioning, and leaves no database.
#[laravel::test(app = app)]
async fn a_dump_that_cant_be_loaded_leaves_nothing(_app: Application) {
    let Some(url) = support::database_url("bad_schema_dump") else {
        return;
    };
    let other = if driver() == TestDriver::Sqlite {
        "PostgreSQL"
    } else {
        "SQLite"
    };
    let _serial = SERIAL.lock().await;
    let (manager, _admin) = support::admin_manager(&url);
    let key = support::unique_key("dumpbad");
    with_cleanup(&url, std::slice::from_ref(&key), async {
        let tenants = laravel::resolve::<Tenants>().await.unwrap();
        for (dump, why) in [
            ("CREATE TABLE a (id INT)".to_owned(), "wasn't written by"),
            (
                format!(
                    "-- laravel-rust-tenancy schema dump {{\"format\":1,\"driver\":\"{other}\",\"migrations\":[]}}\n"
                ),
                "was written on",
            ),
        ] {
            register(TenantMigrations::new().with_schema_dump(dump));
            let error = tenants.provision(&Team(key.clone())).await.unwrap_err();
            assert!(format!("{error:?}").contains(why), "{error:?}");
            assert!(!manager.exists(&format!("{}{key}", support::PREFIX)).await.unwrap());
        }
    })
    .await;
}
