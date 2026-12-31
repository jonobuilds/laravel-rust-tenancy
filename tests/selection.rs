//! Choosing tenants on the command line (`--tenant`, `--skip-tenant`), in the package's commands
//! and in the application's own through `Selection`; `tenants:migrate --concurrency`; and
//! `make:tenant-migration`. On the driver `TENANCY_TEST_DRIVER` selects; tests that need a server
//! skip without one.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use laravel::Application;
use laravel::console::{Console, clap, command};
use laravel::container::Inject;
use laravel::db::Transaction;
use laravel::testing::MakesConsoleRequests as _;
use laravel_rust_tenancy::maintenance::{self, Maintenance};
use laravel_rust_tenancy::migrations::TenantMigrations;
use laravel_rust_tenancy::resolvers::find_with;
use laravel_rust_tenancy::selection::Selection;
use laravel_rust_tenancy::{TenantKey, Tenants, tenancy, tenant_migration};
use support::{
    Team, database_builder, database_url, process_key, unreachable_url, url_or_unreachable,
    with_keys,
};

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

/// Prints each selected tenant, from inside its scope. Fails as `t_2`.
#[derive(clap::Parser)]
#[command(name = "test:each")]
struct Each {
    #[command(flatten)]
    selection: Selection,
    #[arg(long)]
    open: bool,
}

#[command]
impl Each {
    async fn handle(self, tenants: Inject<Tenants>, console: &mut Console) -> laravel::Result<u8> {
        let work = |key: TenantKey| async move {
            assert_eq!(tenancy::current_key().as_deref(), Some(key.as_str()));
            if key.as_str() == "t_2" {
                return Err(laravel::Error::msg("fails on purpose"));
            }
            Ok(())
        };
        let results = if self.open {
            self.selection.run_each_open(&tenants, work).await?
        } else {
            self.selection.run_each(&tenants, work).await?
        };
        let ran: Vec<&str> = results.succeeded().map(TenantKey::as_str).collect();
        console.line(format!("ran: {}", ran.join(",")));
        for (key, _) in results.skipped() {
            console.line(format!("skipped: {key}"));
        }
        for (key, error) in results.failed() {
            console.line(format!("failed: {key}: {error}"));
        }
        Ok(0)
    }
}

fn walking_app() -> Application {
    database_builder(&unreachable_url(), |_| {})
        .with_services(|app| {
            app.instance(directory((1..=5).map(|n| format!("t_{n}")).collect()));
        })
        .with_commands(|commands, _| {
            commands.add::<Each>();
        })
        .create()
}

#[laravel::test(app = walking_app)]
async fn an_applications_command_picks_and_skips_tenants(app: Application) {
    for (args, ran) in [
        ("", "ran: t_1,t_3,t_4,t_5"),
        // A chunk whose tenants are all skipped doesn't end the walk.
        (
            "--chunk=2 --skip-tenant=t_3 --skip-tenant=t_4",
            "ran: t_1,t_5",
        ),
        ("--tenant=t_4 --tenant=t_1 --tenant=t_4", "ran: t_1,t_4"),
        ("--skip-tenant=t_5 --skip-tenant=t_5", "ran: t_1,t_3,t_4"),
    ] {
        let result = app.command(&format!("test:each {args}")).await;
        result.assert_successful();
        assert!(
            result.output().lines().any(|line| line == ran),
            "{args}: {}",
            result.output()
        );
    }
    app.command("test:each --tenant=t_2")
        .await
        .assert_successful()
        .assert_output_contains("failed: t_2: fails on purpose");
}

#[laravel::test(app = walking_app)]
async fn an_unknown_key_runs_no_tenant(app: Application) {
    for args in [
        "--tenant=t_1 --tenant=t_9",
        "--skip-tenant=t_9",
        "--skip-tenant=t_1 --tenant=t_2",
    ] {
        let result = app.command(&format!("test:each {args}")).await;
        assert!(!result.output().contains("ran:"), "{args}");
        result.assert_failed();
    }
    app.command("tenants:list --skip-tenant=t_9")
        .await
        .assert_failed()
        .assert_error_output_contains("t_9");
}

/// How many migrations run now, and the most that ran at once.
static RUNNING: AtomicUsize = AtomicUsize::new(0);
static MOST: AtomicUsize = AtomicUsize::new(0);

async fn slow_projects(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    let key = tenancy::require_key()?;
    MOST.fetch_max(RUNNING.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(200)).await;
    RUNNING.fetch_sub(1, Ordering::SeqCst);
    // The scope is still this tenant's after others ran in between.
    assert_eq!(tenancy::require_key()?, key);
    if key.starts_with("broken") {
        return Err(laravel::Error::msg("fails on purpose"));
    }
    tx.query(support::q(
        "CREATE TABLE projects (id BIGSERIAL PRIMARY KEY)",
    ))
    .statement()
    .await?;
    Ok(())
}

fn migrating_keys() -> Vec<String> {
    ["broken", "sel_a", "sel_b", "sel_c", "sel_d"]
        .map(process_key)
        .to_vec()
}

fn migrating_app() -> Application {
    database_builder(&url_or_unreachable(), |_| {})
        .with_services(|app| {
            app.instance(directory(migrating_keys()));
            app.instance(TenantMigrations::new().add(
                "2026_12_01_000001_create_projects",
                tenant_migration!(slow_projects),
            ));
        })
        .create()
}

/// Whether `key`'s database has the migration's table.
async fn migrated(key: &str) -> bool {
    let config = laravel::config();
    let name = support::database_name(config.section(), key);
    let connection = support::direct_connection(&url_or_unreachable(), &name);
    let tables = connection
        .query(support::q(&support::table_exists_sql("projects")))
        .scalar::<i64>()
        .await
        .unwrap();
    connection.close().await;
    tables == Some(1)
}

#[laravel::test(app = migrating_app)]
async fn migrate_runs_several_tenants_at_once_and_leaves_skipped_ones(app: Application) {
    let Some(url) = database_url("migrate_runs_several_tenants_at_once_and_leaves_skipped_ones")
    else {
        return;
    };
    let keys = migrating_keys();
    with_keys(&url, keys.clone(), |_| async move {
        let skipped = &keys[4];
        app.command(&format!(
            "tenants:migrate --concurrency=2 --chunk=1 --skip-tenant={skipped}"
        ))
        .await
        // One tenant's failure doesn't stop the others, and is in the exit code.
        .assert_exit_code(1)
        .assert_error_output_contains("fails on purpose");
        assert_eq!(MOST.load(Ordering::SeqCst), 2);
        let mut done = Vec::new();
        for key in &keys {
            done.push(migrated(key).await);
        }
        assert_eq!(done, [false, true, true, true, false]);
    })
    .await;
}

#[laravel::test(app = migrating_app)]
async fn a_rolling_migration_refuses_concurrency(app: Application) {
    app.command("tenants:migrate --rolling --concurrency=2")
        .await
        .assert_failed()
        .assert_error_output_contains("--concurrency");
}

fn open_keys() -> Vec<String> {
    ["open_a", "open_b", "open_c"].map(process_key).to_vec()
}

fn open_app() -> Application {
    database_builder(&url_or_unreachable(), |_| {})
        .with_services(|app| {
            // The last has no database.
            let mut keys = open_keys();
            keys.push(process_key("open_none"));
            app.instance(directory(keys));
        })
        .with_commands(|commands, _| {
            commands.add::<Each>();
        })
        .create()
}

#[laravel::test(app = open_app)]
async fn only_open_tenants_leaves_out_those_down_for_maintenance(app: Application) {
    let Some(url) = database_url("only_open_tenants_leaves_out_those_down_for_maintenance") else {
        return;
    };
    with_keys(&url, open_keys(), |teams| async move {
        let tenants = laravel::resolve::<Tenants>().await.unwrap();
        let down = tenants
            .find(&TenantKey::parse(&teams[1].0).unwrap())
            .await
            .unwrap()
            .unwrap();
        maintenance::down(&down, Maintenance::default())
            .await
            .unwrap();
        let result = app.command("test:each --open").await;
        result.assert_successful();
        let output = result.output();
        assert!(
            output.contains(&format!("ran: {},{}\n", teams[0].0, teams[2].0)),
            "{output}"
        );
        assert!(
            output.contains(&format!("skipped: {}\n", teams[1].0)),
            "{output}"
        );
        // Not provisioned yet.
        assert!(
            output.contains(&format!("skipped: {}\n", process_key("open_none"))),
            "{output}"
        );
    })
    .await;
}

fn make_app() -> Application {
    let base = std::env::temp_dir().join(process_key("make_migration"));
    database_builder(&unreachable_url(), |_| {})
        .with_config(move |config, _env| config.app.base_path = base)
        .create()
}

#[laravel::test(app = make_app)]
async fn make_tenant_migration_writes_a_file_and_says_how_to_register_it(app: Application) {
    let base = laravel::config().app.base_path.clone();
    let _ = std::fs::remove_dir_all(&base);
    for (args, holds) in [
        ("create_projects_table", ".create(\"projects\""),
        ("AddStatus --table=orders", ".alter(\"orders\""),
        ("backfill_totals", "Ok(())"),
    ] {
        let result = app.command(&format!("make:tenant-migration {args}")).await;
        result
            .assert_successful()
            .assert_output_contains("tenant_migration!(m");
        let path = result
            .output()
            .split("#[path = \"../")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .expect("the path")
            .to_owned();
        assert!(path.starts_with("database/tenant_migrations/"), "{path}");
        let written = std::fs::read_to_string(base.join(&path)).unwrap();
        assert!(written.contains(holds), "{args}: {written}");
    }
    app.command("make:tenant-migration ../escape")
        .await
        .assert_failed();
    assert!(!base.join("database/escape.rs").exists());
    std::fs::remove_dir_all(&base).unwrap();
}
