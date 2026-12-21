//! Scheduled tasks for tenants: `schedule:run` with a task that runs a tenant command through
//! `tenants:run`, and a callback that uses `Tenants::run_each_concurrent`, on the driver
//! `TENANCY_TEST_DRIVER` selects. Tests that need a database server skip without
//! `TENANCY_TEST_DATABASE_URL`; the rest run on an unreachable URL.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::large_futures,
    missing_docs
)]

mod support;

use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};

use laravel::Application;
use laravel::console::{Console, clap, command};
use laravel::container::Inject;
use laravel::testing::MakesConsoleRequests;
use laravel_rust_tenancy::resolvers::find_with;
use laravel_rust_tenancy::tenant_commands::TenantCommands;
use laravel_rust_tenancy::{TenancyConfig, TenantKey, Tenants, tenancy};
use support::{
    Team, database_builder, database_url, process_key, unreachable_url, url_or_unreachable,
    with_keys,
};

/// What each scheduled run saw: `(how, tenant, database)`. Tests use their own keys.
static SEEN: Mutex<Vec<(String, String, String)>> = Mutex::new(Vec::new());

fn seen_for(keys: &[String]) -> Vec<(String, String, String)> {
    let mut seen: Vec<_> = SEEN
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, key, _)| keys.contains(key))
        .cloned()
        .collect();
    seen.sort();
    seen
}

/// Record the current tenant (and, with a server, its database). Fails for `broken_*` tenants.
async fn record(how: &str, with_database: bool) -> laravel::Result<()> {
    let key = tenancy::require_key()?;
    if key.starts_with("broken") {
        return Err(laravel::Error::msg("fails on purpose"));
    }
    let database = if with_database {
        support::current_database().await
    } else {
        String::new()
    };
    SEEN.lock().unwrap().push((how.to_owned(), key, database));
    Ok(())
}

/// The tenant command the schedule runs through `tenants:run`.
#[derive(clap::Parser)]
#[command(name = "probe:mark")]
struct Mark {
    #[arg(long)]
    database: bool,
}

#[command]
impl Mark {
    async fn handle(self, _console: &mut Console) -> laravel::Result<u8> {
        record("command", self.database).await?;
        Ok(0)
    }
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

fn scheduled_app(url: &str, keys: Vec<String>, with_database: bool) -> Application {
    database_builder(url, |_| {})
        .with_services(move |app| {
            app.instance(directory(keys));
            app.instance(TenantCommands::new().add::<Mark>());
        })
        .with_schedule(move |schedule, _config| {
            let command = if with_database {
                "tenants:run probe:mark -- --database"
            } else {
                "tenants:run probe:mark"
            };
            schedule.command(command).every_minute();
            schedule
                .call(move |tenants: Inject<Tenants>| async move {
                    tenants
                        .run_each_concurrent(
                            NonZeroUsize::new(10).unwrap(),
                            NonZeroUsize::new(2).unwrap(),
                            |_key| record("callback", with_database),
                        )
                        .await?
                        .into_result()
                })
                .name("every tenant")
                .every_minute();
        })
        .create()
}

fn offline_keys() -> Vec<String> {
    ["sched_a", "sched_b"].map(process_key).to_vec()
}

fn offline_app() -> Application {
    scheduled_app(&unreachable_url(), offline_keys(), false)
}

#[laravel::test(app = offline_app)]
async fn both_kinds_of_task_run_once_for_each_tenant_in_its_scope(app: Application) {
    app.command("schedule:run").await.assert_successful();
    let keys = offline_keys();
    let mut expected = Vec::new();
    for how in ["callback", "command"] {
        for key in &keys {
            expected.push((how.to_owned(), key.clone(), String::new()));
        }
    }
    assert_eq!(seen_for(&keys), expected);
}

fn failing_keys() -> Vec<String> {
    ["sched_ok", "broken_sched"].map(process_key).to_vec()
}

fn failing_app() -> Application {
    scheduled_app(&unreachable_url(), failing_keys(), false)
}

#[laravel::test(app = failing_app)]
async fn a_failing_tenant_fails_both_tasks_and_the_others_still_run(app: Application) {
    // The scheduler reports a failed task and exits 1, after running every task.
    app.command("schedule:run").await.assert_exit_code(1);
    let keys = failing_keys();
    assert_eq!(
        seen_for(&keys),
        [
            ("callback".to_owned(), keys[0].clone(), String::new()),
            ("command".to_owned(), keys[0].clone(), String::new()),
        ]
    );
}

// Against a server: each run reaches its tenant's database.

fn server_keys() -> Vec<String> {
    ["sched_db_a", "sched_db_b"].map(process_key).to_vec()
}

fn server_app() -> Application {
    scheduled_app(&url_or_unreachable(), server_keys(), true)
}

/// The stack the next test's body runs on. Measured with lldb on Laravel Rust 0.4.0: a debug
/// build needs a little over 2 MiB, almost all of it the framework's `schedule:run` futures, so 8
/// MiB leaves ample headroom.
const SCHEDULED_STACK: usize = 8 * 1024 * 1024;

// Runs on a thread of its own with a larger stack, rather than `#[laravel::test]`'s 2 MiB test
// thread, because framework 0.4's `schedule:run` overflows that in a debug build. See "Debug
// builds of `schedule:run` need more than a 2 MiB stack" in docs/project/known-limits.md
// (https://jonobuilds.github.io/laravel-rust-tenancy/project/known-limits). Only this test gets
// the larger stack, so any other stack regression still fails the suite. Remove the thread, and
// go back to `#[laravel::test(app = server_app)]`, once the framework's `schedule:run` futures
// shrink and the test passes on a 2 MiB thread.
#[test]
fn scheduled_tenant_work_reaches_each_tenants_database() {
    std::thread::Builder::new()
        .name("scheduled_tenant_work_reaches_each_tenants_database".to_owned())
        .stack_size(SCHEDULED_STACK)
        .spawn(|| {
            let app = server_app();
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("the test runtime couldn't be created")
                .block_on(app.clone().scope(async || {
                    scheduled_tenant_work_reaches_each_tenants_database_body(app).await;
                }));
        })
        .expect("the test thread couldn't be started")
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
}

async fn scheduled_tenant_work_reaches_each_tenants_database_body(app: Application) {
    let Some(url) = database_url("scheduled_tenant_work_reaches_each_tenants_database") else {
        return;
    };
    with_keys(&url, server_keys(), |teams| async move {
        // `with_keys` marks each database ready over a plain connection, so on SQLite the files
        // are still in rollback-journal mode. Two connections opening such a file at once, both
        // switching it to WAL, can fail with `SQLITE_BUSY` (reported, with a fix in the SQLite
        // manager, outside this test). Tenants provisioned by `tenants:create-database
        // --migrate` are already in WAL mode: enter each once, so these are too.
        for team in &teams {
            tenancy::run(team, async { support::scalar("SELECT 1").await })
                .await
                .unwrap();
        }
        app.command("schedule:run").await.assert_successful();
        let keys: Vec<String> = teams.iter().map(|team| team.0.clone()).collect();
        let mut expected = Vec::new();
        for how in ["callback", "command"] {
            for key in &keys {
                let name =
                    support::database_name(laravel::config().section::<TenancyConfig>(), key);
                let stem = name
                    .rsplit('/')
                    .next()
                    .unwrap()
                    .trim_end_matches(".sqlite")
                    .to_owned();
                expected.push((how.to_owned(), key.clone(), stem));
            }
        }
        assert_eq!(seen_for(&keys), expected);
    })
    .await;
}
