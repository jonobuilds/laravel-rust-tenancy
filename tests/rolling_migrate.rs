//! Rolling tenant migrations: `tenants:migrate --rolling`, `--status`, `--pause`, `--resume`,
//! `--cancel` and `--retry-failed`.
//!
//! Each test drives a real rollout through the `tenancy` workflow store wrapping the framework's
//! `database` store, and the `database` queue, against a real server (`TENANCY_TEST_DATABASE_URL`,
//! any driver), worked by `queue:work` in this process. The store and the queue tables live in a
//! per-test database, `tenancy_test_q_rm_<test>_<pid>`, which is also the central connection;
//! each tenant has its own `tenancy_test_rm_*` database.

#![allow(clippy::unused_async, clippy::large_futures)]

mod support;

use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use laravel::Application;
use laravel::config::database::ConnectionConfig;
use laravel::config::queue;
use laravel::config::workflow::StoreConfig;
use laravel::db::Transaction;
use laravel::testing::MakesConsoleRequests;
use laravel::time::ToSpan as _;
use laravel::workflow::store::NewRun;
use laravel_rust_tenancy::migrations::TenantMigrations;
use laravel_rust_tenancy::resolvers::find_with;
use laravel_rust_tenancy::{TenancyError, TenantKey, Tenants, tenancy, tenant_migration};
use laravel_workflow::context::Internals as _;
use serde_json::Value;
use support::{
    PREFIX, Team, database_builder_on, database_url, process_key, url_or_unreachable, with_keys,
};

/// The connection that holds the queue and workflow tables: the central database.
const QUEUE_DB: &str = "queue_db";

mod queue_tables {
    laravel::queue::tables!();
}

mod workflow_tables {
    laravel::workflow::tables!();
}

// ---------------------------------------------------------------------------------------------
// The tenant migration, and what the tests make it do.

/// How many times the migration has started, per tenant key.
static STARTED: Mutex<Option<HashMap<String, usize>>> = Mutex::new(None);
/// Tenants whose migration fails.
static FAILING: Mutex<Option<HashSet<String>>> = Mutex::new(None);
/// Tenants whose migration hangs until they're taken out.
static HANGING: Mutex<Option<HashSet<String>>> = Mutex::new(None);

fn started(key: &str) -> usize {
    STARTED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .and_then(|started| started.get(key).copied())
        .unwrap_or(0)
}

fn set(of: &Mutex<Option<HashSet<String>>>, key: &str, on: bool) {
    let mut guard = of.lock().unwrap_or_else(PoisonError::into_inner);
    let keys = guard.get_or_insert_with(HashSet::new);
    if on {
        keys.insert(key.to_owned());
    } else {
        keys.remove(key);
    }
}

fn holds(of: &Mutex<Option<HashSet<String>>>, key: &str) -> bool {
    of.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .is_some_and(|keys| keys.contains(key))
}

async fn create_projects(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    let key = tenancy::current_key().unwrap_or_default();
    *STARTED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_or_insert_with(HashMap::new)
        .entry(key.clone())
        .or_default() += 1;
    if holds(&FAILING, &key) {
        return Err(laravel::Error::msg(
            "this tenant's migration fails on purpose",
        ));
    }
    while holds(&HANGING, &key) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tx.query(support::q(
        "CREATE TABLE projects (id BIGSERIAL PRIMARY KEY)",
    ))
    .statement()
    .await?;
    Ok(())
}

fn migrations() -> TenantMigrations {
    TenantMigrations::new().add(
        "2026_12_06_000001_create_projects",
        tenant_migration!(create_projects),
    )
}

// ---------------------------------------------------------------------------------------------
// The application.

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

/// The tenant keys of the test `test`: `rm_<test>_<label>_<pid>`, in label order.
fn tenant_keys(test: &str, labels: &[&str]) -> Vec<String> {
    labels
        .iter()
        .map(|label| process_key(&format!("rm_{test}_{label}")))
        .collect()
}

fn queue_database(test: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("q_rm_{test}")))
}

fn rolling_app(test: &'static str, labels: &'static [&'static str]) -> Application {
    let url = url_or_unreachable();
    let queue_url = support::with_database_name(&url, &queue_database(test));
    let keys = tenant_keys(test, labels);

    database_builder_on(&url, &queue_url.clone(), |_| {})
        .replace_env(laravel::config::Env::from_iter([("APP_ENV", "testing")]))
        .with_config(move |config, _env| {
            let mut connection = ConnectionConfig::new(queue_url).acquire_timeout(5.seconds());
            connection.max_connections = 4;
            config.database.add_connection(QUEUE_DB, connection);

            config.queue.default = "database".into();
            for connection in config.queue.connections.values_mut() {
                if let queue::ConnectionConfig::Database(connection) = connection {
                    connection.connection = Some(QUEUE_DB.into());
                }
            }
            if let queue::FailedJobs::Database(failed) = &mut config.queue.failed {
                failed.connection = Some(QUEUE_DB.into());
            }
            config.queue.batches.connection = Some(QUEUE_DB.into());
            // The provider already made the default a `tenancy` store wrapping `database`.
            if let Some(StoreConfig::Database(store)) = config.workflow.stores.get_mut("database") {
                store.connection = Some(QUEUE_DB.into());
            }
        })
        .with_services(move |app| {
            app.instance(directory(keys));
            app.instance(migrations());
        })
        .create()
}

/// Create the queue database, then the tenants' databases, and run `body` with the tenants in
/// key order.
async fn with_rollout<F, Fut>(url: &str, test: &str, labels: &[&str], body: F)
where
    F: FnOnce(Vec<Team>) -> Fut,
    Fut: Future<Output = ()>,
{
    let keys = tenant_keys(test, labels);
    support::with_database(url, &queue_database(test), async move {
        let connection = laravel::db::connection(QUEUE_DB).unwrap();
        connection
            .transaction(async |tx| queue_tables::migrate(tx).await)
            .await
            .unwrap();
        connection
            .transaction(async |tx| workflow_tables::migrate(tx).await)
            .await
            .unwrap();
        with_keys(url, keys, body).await;
    })
    .await;
}

async fn work(app: &Application) {
    app.command("queue:work database --stop-when-empty --sleep=0")
        .await
        .assert_successful();
}

/// `tenants:migrate --status --json`.
async fn status(app: &Application) -> Value {
    let result = app.command("tenants:migrate --status --json").await;
    result.assert_successful();
    serde_json::from_str(result.output())
        .unwrap_or_else(|error| panic!("not JSON ({error}): {:?}", result.output()))
}

fn state(progress: &Value) -> &str {
    progress["state"].as_str().unwrap_or_default()
}

fn count(progress: &Value, field: &str) -> u64 {
    progress[field]
        .as_u64()
        .unwrap_or_else(|| panic!("{field} in {progress}"))
}

/// Work the queue until the rollout has finished, waiting out its pauses between batches.
async fn work_until_finished(app: &Application) -> Value {
    for _ in 0..12 {
        work(app).await;
        let progress = status(app).await;
        if progress["finished_at"].is_string() {
            return progress;
        }
        tokio::time::sleep(Duration::from_millis(1200)).await;
    }
    panic!("the rollout didn't finish: {}", status(app).await);
}

/// The tenant migrations recorded in `team`'s database, read directly.
async fn recorded(team: &Team) -> Vec<(String, i64)> {
    let url = url_or_unreachable();
    let connection = support::direct_connection(
        &url,
        &support::database_name(laravel::config().section(), &team.0),
    );
    let applied = support::applied_migrations_on(&connection).await;
    connection.close().await;
    applied
}

/// On MySQL, which can't roll back schema changes, a migration that failed or was interrupted is
/// recorded as partially applied, and the migrator refuses it until it's repaired by hand: do what
/// the error says (the schema needs no repair here), deleting its row. Nothing elsewhere.
async fn repair_on_mysql(team: &Team) {
    if support::driver() != support::TestDriver::MySql {
        return;
    }
    let url = url_or_unreachable();
    let connection = support::direct_connection(
        &url,
        &support::database_name(laravel::config().section(), &team.0),
    );
    connection
        .query(support::q(
            "DELETE FROM tenant_migrations WHERE status <> 'applied'",
        ))
        .statement()
        .await
        .unwrap();
    connection.close().await;
}

/// Whether `team`'s database has a `tenant_migrations` table: whether any migration run reached
/// it.
async fn migrated_ever(team: &Team) -> bool {
    let url = url_or_unreachable();
    let connection = support::direct_connection(
        &url,
        &support::database_name(laravel::config().section(), &team.0),
    );
    let found = connection
        .query(support::q(&support::table_exists_sql("tenant_migrations")))
        .scalar::<i64>()
        .await
        .unwrap()
        .unwrap_or(0);
    connection.close().await;
    found > 0
}

// ---------------------------------------------------------------------------------------------
// A canary that fails stops the rollout before anyone else.

const CANARY: &str = "canary";
const CANARY_TENANTS: &[&str] = &["a", "b", "c", "d"];

fn canary_app() -> Application {
    rolling_app(CANARY, CANARY_TENANTS)
}

#[laravel::test(app = canary_app)]
async fn a_failed_canary_stops_the_rollout_before_anyone_else(app: Application) {
    let Some(url) = database_url("a_failed_canary_stops_the_rollout_before_anyone_else") else {
        return;
    };
    with_rollout(&url, CANARY, CANARY_TENANTS, |teams| async move {
        // A named canary, not the first tenant: b, which fails, and c, which doesn't.
        let (b, c) = (&teams[1].0, &teams[2].0);
        set(&FAILING, b, true);
        app.command(&format!(
            "tenants:migrate --rolling --canary-tenant={b} --canary-tenant={c} --batch=1"
        ))
        .await
        .assert_successful()
        .assert_error_output_contains("2 canary, then 2 batches of up to 1");
        assert_eq!(state(&status(&app).await), "waiting for a worker");

        work(&app).await;
        let progress = status(&app).await;
        assert_eq!(state(&progress), "stopped: a canary failed", "{progress}");
        assert_eq!(count(&progress, "tenants"), 4);
        assert_eq!(count(&progress, "done"), 1);
        assert_eq!(count(&progress, "failed"), 1);
        assert_eq!(count(&progress, "remaining"), 2);
        assert_eq!(progress["failures"][0]["tenant"], b.as_str());
        assert!(
            progress["failures"][0]["error"]
                .as_str()
                .unwrap()
                .contains("fails on purpose"),
            "{progress}"
        );
        // a and d were never touched.
        for team in [&teams[0], &teams[3]] {
            assert_eq!(started(&team.0), 0, "{} was migrated", team.0);
            assert!(
                !migrated_ever(team).await,
                "{} has a migrations table",
                team.0
            );
        }
        assert_eq!(recorded(&teams[2]).await.len(), 1);

        // The plain output names the failure.
        app.command("tenants:migrate --status")
            .await
            .assert_successful()
            .assert_error_output_contains("stopped: a canary failed")
            .assert_output_contains("fails on purpose");
        set(&FAILING, b, false);
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// A worker that dies mid-batch: the next one carries on where it stopped.

const CRASH: &str = "crash";
const CRASH_TENANTS: &[&str] = &["a", "b", "c"];

fn crash_app() -> Application {
    rolling_app(CRASH, CRASH_TENANTS)
}

#[laravel::test(app = crash_app)]
async fn a_crashed_worker_resumes_where_it_stopped(app: Application) {
    let Some(url) = database_url("a_crashed_worker_resumes_where_it_stopped") else {
        return;
    };
    with_rollout(&url, CRASH, CRASH_TENANTS, |teams| async move {
        let (a, b, c) = (&teams[0].0, &teams[1].0, &teams[2].0);
        set(&HANGING, b, true);
        app.command("tenants:migrate --rolling --batch=1")
            .await
            .assert_successful();

        // Advance the run here rather than on a worker, so it can be stopped mid-step: the queue
        // worker runs each job on a task of its own, which dropping the command doesn't stop. It
        // migrates a, then hangs in b's migration; drop it there, as a worker that crashes, or
        // is stopped by a deploy, stops.
        let run: laravel::workflow::RunId = status(&app).await["run"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        let advance = laravel_workflow::workflow::advance(run, HashMap::new());
        let watch = async {
            while started(b) == 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        tokio::select! {
            advanced = advance => panic!("the advance ended, though b's migration hangs: {advanced:?}"),
            () = watch => {}
        }
        set(&HANGING, b, false);
        let progress = status(&app).await;
        assert!(state(&progress).starts_with("running"), "{progress}");
        assert_eq!(count(&progress, "done"), 1, "{progress}");
        assert_eq!(count(&progress, "remaining"), 2);

        // The dead worker's lease runs out after 60 seconds; end it now rather than wait.
        laravel::db::connection(QUEUE_DB)
            .unwrap()
            .query(support::q("UPDATE workflow_runs SET leased_until = NULL"))
            .statement()
            .await
            .unwrap();
        app.command("workflow:recover").await.assert_successful();
        let progress = work_until_finished(&app).await;
        assert_eq!(state(&progress), "completed", "{progress}");

        if support::driver() == support::TestDriver::MySql {
            // MySQL can't roll b's interrupted migration back, so it's partially applied: the
            // rollout records b as failed and carries on to c. Repair it, then retry b.
            assert_eq!(count(&progress, "done"), 2, "{progress}");
            assert_eq!(progress["failures"][0]["tenant"], b.as_str());
            assert!(
                progress["failures"][0]["error"]
                    .as_str()
                    .unwrap()
                    .contains("partially applied"),
                "{progress}"
            );
            assert_eq!(started(b), 1);
            repair_on_mysql(&teams[1]).await;
            app.command("tenants:migrate --retry-failed")
                .await
                .assert_successful();
            let retry = work_until_finished(&app).await;
            assert_eq!(count(&retry, "done"), 1, "{retry}");
        } else {
            assert_eq!(count(&progress, "done"), 3, "{progress}");
            assert_eq!(count(&progress, "failed"), 0);
        }
        // a ran once; b again, after the crash; c once.
        assert_eq!((started(a), started(b), started(c)), (1, 2, 1));
        for team in &teams {
            assert_eq!(recorded(team).await.len(), 1, "{}", team.0);
        }
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// Pause and resume.

const PAUSE: &str = "pause";
const PAUSE_TENANTS: &[&str] = &["a", "b", "c"];

fn pause_app() -> Application {
    rolling_app(PAUSE, PAUSE_TENANTS)
}

#[laravel::test(app = pause_app)]
async fn a_paused_rollout_waits_until_it_is_resumed(app: Application) {
    let Some(url) = database_url("a_paused_rollout_waits_until_it_is_resumed") else {
        return;
    };
    with_rollout(&url, PAUSE, PAUSE_TENANTS, |teams| async move {
        app.command("tenants:migrate --resume")
            .await
            .assert_exit_code(1)
            .assert_error_output_contains("No rolling migration is running");
        app.command("tenants:migrate --rolling --batch=1 --batch-pause=1")
            .await
            .assert_successful();

        // The canary, then the wait before the first batch.
        work(&app).await;
        let progress = status(&app).await;
        assert_eq!(state(&progress), "waiting between batches", "{progress}");
        assert_eq!(count(&progress, "done"), 1);

        app.command("tenants:migrate --pause")
            .await
            .assert_successful()
            .assert_error_output_contains("pauses before its next batch");
        work(&app).await;
        let progress = status(&app).await;
        assert_eq!(state(&progress), "paused", "{progress}");

        // Past the pause between batches: still paused, and nothing more migrated.
        tokio::time::sleep(Duration::from_millis(1300)).await;
        work(&app).await;
        let progress = status(&app).await;
        assert_eq!(state(&progress), "paused", "{progress}");
        assert_eq!(count(&progress, "done"), 1);
        assert_eq!(started(&teams[1].0) + started(&teams[2].0), 0);
        app.command("tenants:migrate --pause")
            .await
            .assert_successful()
            .assert_error_output_contains("already paused");

        app.command("tenants:migrate --resume")
            .await
            .assert_successful();
        let progress = work_until_finished(&app).await;
        assert_eq!(state(&progress), "completed", "{progress}");
        assert_eq!(count(&progress, "done"), 3);
        for team in &teams {
            assert_eq!(recorded(team).await.len(), 1, "{}", team.0);
        }
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// Cancel.

const CANCEL: &str = "cancel";
const CANCEL_TENANTS: &[&str] = &["a", "b", "c"];

fn cancel_app() -> Application {
    rolling_app(CANCEL, CANCEL_TENANTS)
}

#[laravel::test(app = cancel_app)]
async fn a_cancelled_rollout_stops_before_its_next_batch(app: Application) {
    let Some(url) = database_url("a_cancelled_rollout_stops_before_its_next_batch") else {
        return;
    };
    with_rollout(&url, CANCEL, CANCEL_TENANTS, |teams| async move {
        app.command("tenants:migrate --rolling --canary=0 --batch=1 --batch-pause=1")
            .await
            .assert_successful()
            .assert_error_output_contains("3 batches of up to 1");
        work(&app).await;
        app.command("tenants:migrate --cancel")
            .await
            .assert_successful();
        let progress = work_until_finished(&app).await;
        assert_eq!(state(&progress), "cancelled", "{progress}");
        assert_eq!(count(&progress, "done"), 1);
        assert_eq!(count(&progress, "remaining"), 2);
        assert_eq!(started(&teams[1].0) + started(&teams[2].0), 0);
        app.command("tenants:migrate --cancel")
            .await
            .assert_exit_code(1);
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// Failed tenants are skipped, and retried on their own.

const RETRY: &str = "retry";
const RETRY_TENANTS: &[&str] = &["a", "b", "c", "d"];

fn retry_app() -> Application {
    rolling_app(RETRY, RETRY_TENANTS)
}

#[laravel::test(app = retry_app)]
async fn failed_tenants_are_skipped_and_retried_on_their_own(app: Application) {
    let Some(url) = database_url("failed_tenants_are_skipped_and_retried_on_their_own") else {
        return;
    };
    with_rollout(&url, RETRY, RETRY_TENANTS, |teams| async move {
        let keys: Vec<&str> = teams.iter().map(|team| team.0.as_str()).collect();
        app.command("tenants:migrate --retry-failed")
            .await
            .assert_successful()
            .assert_error_output_contains("nothing to retry");
        set(&FAILING, keys[1], true);
        set(&FAILING, keys[3], true);
        app.command("tenants:migrate --rolling --batch=2")
            .await
            .assert_successful();
        let first = work_until_finished(&app).await;
        assert_eq!(state(&first), "completed", "{first}");
        assert_eq!(count(&first, "done"), 2);
        assert_eq!(count(&first, "failed"), 2);
        assert_eq!(count(&first, "remaining"), 0);
        let mut failed: Vec<&str> = first["failures"]
            .as_array()
            .unwrap()
            .iter()
            .map(|failure| failure["tenant"].as_str().unwrap())
            .collect();
        failed.sort_unstable();
        assert_eq!(failed, [keys[1], keys[3]]);

        set(&FAILING, keys[1], false);
        set(&FAILING, keys[3], false);
        repair_on_mysql(&teams[1]).await;
        repair_on_mysql(&teams[3]).await;
        app.command("tenants:migrate --retry-failed --batch=1")
            .await
            .assert_successful()
            .assert_error_output_contains("Started retrying 2 failed tenants");
        let retry = work_until_finished(&app).await;
        assert_eq!(retry["kind"], "retry");
        assert_eq!(retry["retry_of"], first["run"]);
        assert_eq!(state(&retry), "completed", "{retry}");
        assert_eq!(count(&retry, "tenants"), 2);
        assert_eq!(count(&retry, "done"), 2);
        assert_eq!(count(&retry, "failed"), 0);
        // Only the failed tenants ran again.
        assert_eq!(
            keys.iter().map(|key| started(key)).collect::<Vec<_>>(),
            [1, 2, 1, 2]
        );
        for team in &teams {
            assert_eq!(recorded(team).await.len(), 1, "{}", team.0);
        }
        app.command("tenants:migrate --retry-failed")
            .await
            .assert_successful()
            .assert_error_output_contains("no failed tenants");
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// One rollout at a time, and options that don't go together.

const ONCE: &str = "once";
const ONCE_TENANTS: &[&str] = &["a", "b"];

fn once_app() -> Application {
    rolling_app(ONCE, ONCE_TENANTS)
}

#[laravel::test(app = once_app)]
async fn a_second_rollout_is_refused_while_one_is_unfinished(app: Application) {
    let Some(url) = database_url("a_second_rollout_is_refused_while_one_is_unfinished") else {
        return;
    };
    with_rollout(&url, ONCE, ONCE_TENANTS, |teams| async move {
        assert!(status(&app).await.is_null(), "a rollout before any started");
        for (args, message) in [
            ("--rolling --tenant=x", "--tenant doesn't go with --rolling"),
            ("--json", "need --rolling, --retry-failed or --status"),
            ("--status --pause", "choose one of --status, --pause"),
            ("--status --batch=2", "--batch and --batch-pause need"),
            ("--rolling --canary=1 --canary-tenant=x", "not both"),
            (
                "--rolling --canary-tenant=nobody",
                "the canary tenant `nobody`",
            ),
        ] {
            let result = app.command(&format!("tenants:migrate {args}")).await;
            result.assert_failed();
            assert!(
                format!("{}{}", result.output(), result.error_output()).contains(message),
                "{args}: {} {}",
                result.output(),
                result.error_output()
            );
        }

        app.command("tenants:migrate --rolling")
            .await
            .assert_successful();
        app.command("tenants:migrate --rolling")
            .await
            .assert_exit_code(1)
            .assert_error_output_contains("already running");
        app.command("tenants:migrate --retry-failed")
            .await
            .assert_exit_code(1)
            .assert_error_output_contains("still running");
        let first = status(&app).await;

        let progress = work_until_finished(&app).await;
        assert_eq!(progress["run"], first["run"]);
        assert_eq!(count(&progress, "done"), 2);

        // Once it has finished, the next one starts.
        app.command("tenants:migrate --rolling")
            .await
            .assert_successful();
        let progress = work_until_finished(&app).await;
        assert_ne!(progress["run"], first["run"]);
        assert_eq!(count(&progress, "done"), 2);
        for team in &teams {
            assert_eq!(started(&team.0), 1, "{}", team.0);
        }
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// On MySQL, a retry leaves out a tenant whose migration is partially applied.

const REPAIR: &str = "repair";
const REPAIR_TENANTS: &[&str] = &["a", "b", "c"];

fn repair_app() -> Application {
    rolling_app(REPAIR, REPAIR_TENANTS)
}

#[laravel::test(app = repair_app)]
async fn a_retry_skips_a_tenant_whose_migration_is_partially_applied(app: Application) {
    let Some(url) = database_url("a_retry_skips_a_tenant_whose_migration_is_partially_applied")
    else {
        return;
    };
    with_rollout(&url, REPAIR, REPAIR_TENANTS, |teams| async move {
        let (b, c) = (&teams[1].0, &teams[2].0);
        set(&FAILING, b, true);
        set(&FAILING, c, true);
        app.command("tenants:migrate --rolling --canary=0")
            .await
            .assert_successful();
        let first = work_until_finished(&app).await;
        assert_eq!(count(&first, "failed"), 2, "{first}");
        set(&FAILING, b, false);
        set(&FAILING, c, false);
        // c is repaired; b isn't.
        repair_on_mysql(&teams[2]).await;

        let result = app.command("tenants:migrate --retry-failed").await;
        if support::driver() != support::TestDriver::MySql {
            // Only MySQL leaves migrations partially applied: both are retried.
            result
                .assert_successful()
                .assert_error_output_contains("Started retrying 2 failed tenants");
            let retry = work_until_finished(&app).await;
            assert_eq!(count(&retry, "done"), 2, "{retry}");
            return;
        }
        result
            .assert_exit_code(1)
            .assert_error_output_contains(&format!("{b}: skipped, needs repair"))
            .assert_error_output_contains(
                "`2026_12_06_000001_create_projects` is partially applied",
            )
            .assert_error_output_contains(
                "/database/mysql#migrations-mysql-can-t-roll-back-schema-changes",
            )
            .assert_error_output_contains("Started retrying 1 failed tenants");
        let retry = work_until_finished(&app).await;
        assert_eq!(count(&retry, "tenants"), 2, "{retry}");
        assert_eq!(count(&retry, "done"), 1);
        assert_eq!(count(&retry, "failed"), 1);
        assert_eq!(retry["failures"][0]["tenant"], b.as_str());
        assert!(
            retry["failures"][0]["error"]
                .as_str()
                .unwrap()
                .contains("needs repair"),
            "{retry}"
        );
        // b was left alone: its migration didn't run again.
        assert_eq!((started(b), started(c)), (1, 2));

        // Once repaired, the next retry picks it up.
        repair_on_mysql(&teams[1]).await;
        app.command("tenants:migrate --retry-failed")
            .await
            .assert_successful()
            .assert_error_output_contains("Started retrying 1 failed tenants");
        let again = work_until_finished(&app).await;
        assert_eq!(count(&again, "done"), 1, "{again}");
        assert_eq!(started(b), 2);
        for team in &teams {
            assert_eq!(recorded(team).await.len(), 1, "{}", team.0);
        }
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// Finding the rollout among other runs (check of 0.2.0-beta.7, findings 1 and 2).

const WORKFLOW: &str = "tenancy.migrate.rolling";

/// The application's (tenant-aware) workflow store.
fn store() -> Arc<dyn laravel_workflow::workflow::ErasedStore> {
    let context = laravel::context::Context::current().expect("a context");
    laravel_workflow::workflow::Manager::of(context.services())
        .store()
        .unwrap()
}

/// A new run of `workflow`, with `context` and `attributes`, created through the store as is.
fn new_run(workflow: &str, context: &str, attributes: &[(&str, &str)]) -> NewRun {
    let current = laravel::context::Context::current().expect("a context");
    let mut run = laravel_workflow::workflow::starting_run(
        workflow.to_owned(),
        "{}".to_owned(),
        &current,
        ("database".to_owned(), "default".to_owned()),
        Vec::new(),
    );
    context.clone_into(&mut run.context);
    for (name, value) in attributes {
        run.attributes
            .insert((*name).to_owned(), (*value).to_owned());
    }
    run
}

/// Attributes that make a run look like a finished rollout.
const LOOKALIKE: &[(&str, &str)] = &[
    ("rollout.kind", "rollout"),
    ("rollout.tenants", "99"),
    ("rollout.state", "completed"),
];

/// A context that says `central` wherever a reader might look, and in the text a query might
/// search for.
const CENTRAL_CONTEXT: &str =
    r#"{"hidden":{"tenancy.segment":"central"},"logged":{"tenancy.segment":"central"}}"#;

fn quoted(column: &str) -> String {
    match support::driver() {
        support::TestDriver::MySql => format!("`{column}`"),
        _ => format!("\"{column}\""),
    }
}

async fn on_queue_db(sql: &str) {
    laravel::db::connection(QUEUE_DB)
        .unwrap()
        .query(support::q(sql))
        .statement()
        .await
        .unwrap_or_else(|error| panic!("{sql}: {error}"));
}

/// A run as releases before 0.2.0-beta.6 left it, or as one whose context was purged: written
/// straight to the runs table as a copy of `copy_of`'s row, newer, with `context`, `status`,
/// `attributes` and a failed step for `failed`.
async fn old_row(
    copy_of: &str,
    context: &str,
    status: &str,
    attributes: &[(&str, &str)],
    failed: &str,
) -> String {
    let id = laravel::str::uuid7().to_string();
    let (connection, queue) = (quoted("connection"), quoted("queue"));
    on_queue_db(&format!(
        "INSERT INTO workflow_runs (id, workflow, input, context, {connection}, {queue}, status, \
         created_at, finished_at, wake_at, purge_data) \
         SELECT '{id}', workflow, input, '{context}', {connection}, {queue}, '{status}', \
         created_at, finished_at, NULL, purge_data FROM workflow_runs WHERE id = '{copy_of}'"
    ))
    .await;
    for (name, value) in attributes {
        on_queue_db(&format!(
            "INSERT INTO workflow_attributes (run_id, name, value) VALUES ('{id}', '{name}', '{value}')"
        ))
        .await;
    }
    on_queue_db(&format!(
        "INSERT INTO workflow_steps (run_id, kind, name, status, tries, error, started_at, finished_at) \
         SELECT '{id}', 'step', 'migrate {failed}', 'failed', 1, 'an old failure', started_at, \
         finished_at FROM workflow_steps WHERE run_id = '{copy_of}' AND kind = 'step' LIMIT 1"
    ))
    .await;
    id
}

/// Start a rollout of `teams` in which the second fails, and work it to the end: its run ID.
async fn rollout_with_a_failure(app: &Application, teams: &[Team]) -> String {
    set(&FAILING, &teams[1].0, true);
    app.command("tenants:migrate --rolling --canary=0 --batch=2")
        .await
        .assert_successful();
    let progress = work_until_finished(app).await;
    assert_eq!(count(&progress, "failed"), 1, "{progress}");
    set(&FAILING, &teams[1].0, false);
    repair_on_mysql(&teams[1]).await;
    progress["run"].as_str().unwrap().to_owned()
}

const HIDDEN: &str = "hidden";
const HIDDEN_TENANTS: &[&str] = &["a", "b"];

fn hidden_app() -> Application {
    rolling_app(HIDDEN, HIDDEN_TENANTS)
}

/// More newer runs than any lookup window: a tenant's runs of the same name that say `central`
/// everywhere they can (the store overwrites their hidden segment), and central runs of
/// workflows whose names differ only in case or a trailing space, which MySQL's `=` matches.
#[laravel::test(app = hidden_app)]
async fn no_number_of_other_runs_hides_the_rollout(app: Application) {
    let Some(url) = database_url("no_number_of_other_runs_hides_the_rollout") else {
        return;
    };
    with_rollout(&url, HIDDEN, HIDDEN_TENANTS, |teams| async move {
        let rollout = rollout_with_a_failure(&app, &teams).await;
        // Past a page of 100 that the query matches and the store's reading rejects.
        for _ in 0..105 {
            let run = new_run(WORKFLOW, CENTRAL_CONTEXT, LOOKALIKE);
            tenancy::run(&teams[0], async { store().create(run).await })
                .await
                .unwrap()
                .unwrap();
        }
        for name in [
            "TENANCY.MIGRATE.ROLLING",
            "Tenancy.Migrate.Rolling",
            "tenancy.migrate.rolling ",
        ] {
            for _ in 0..4 {
                let run = new_run(name, "{}", LOOKALIKE);
                tenancy::central(async { store().create(run).await })
                    .await
                    .unwrap();
            }
        }
        let shown = status(&app).await;
        assert_eq!(shown["run"], rollout.as_str(), "{shown}");
        assert_eq!(shown["tenants"], 2, "{shown}");
        app.command("tenants:migrate --retry-failed")
            .await
            .assert_successful()
            .assert_error_output_contains("Started retrying 1 failed tenants");
        let retry = work_until_finished(&app).await;
        assert_eq!(retry["retry_of"], rollout.as_str(), "{retry}");
        assert_eq!(count(&retry, "done"), 1, "{retry}");
    })
    .await;
}

const OLD: &str = "old";
const OLD_TENANTS: &[&str] = &["a", "b"];

fn old_app() -> Application {
    rolling_app(OLD, OLD_TENANTS)
}

/// A run without the segment the store stamps into its row is never central, whatever its
/// attributes say: not a run from before 0.2.0-beta.6, and not one whose context was purged.
#[laravel::test(app = old_app)]
async fn an_old_run_is_never_taken_for_the_rollout(app: Application) {
    let Some(url) = database_url("an_old_run_is_never_taken_for_the_rollout") else {
        return;
    };
    with_rollout(&url, OLD, OLD_TENANTS, |teams| async move {
        let rollout = rollout_with_a_failure(&app, &teams).await;
        let central = [("tenancy.segment", "central")];
        // A finished one, and an unfinished one a pause would reach, each failing tenant a.
        old_row(&rollout, "{}", "failed", &central, &teams[0].0).await;
        old_row(&rollout, "{}", "waiting", &central, &teams[0].0).await;

        let shown = status(&app).await;
        assert_eq!(shown["run"], rollout.as_str(), "{shown}");
        app.command("tenants:migrate --pause")
            .await
            .assert_exit_code(1)
            .assert_error_output_contains("No rolling migration is running");
        app.command("tenants:migrate --retry-failed")
            .await
            .assert_successful()
            .assert_error_output_contains("Started retrying 1 failed tenants");
        let retry = work_until_finished(&app).await;
        assert_eq!(retry["retry_of"], rollout.as_str(), "{retry}");
        // Only b, the rollout's own failure, ran again.
        assert_eq!(started(&teams[0].0), 1);
        assert_eq!(started(&teams[1].0), 2);
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// The `tenant` log label after a batch's overlapping scopes (check of 0.2.0-beta.7, finding 3).

const LABEL: &str = "label";
const LABEL_TENANTS: &[&str] = &["a", "b"];

fn label_app() -> Application {
    rolling_app(LABEL, LABEL_TENANTS)
}

fn label() -> Option<String> {
    laravel::context::get::<String>("tenant")
}

/// Two scopes overlap and end out of order, as a batch's tenants can: A starts, B starts, A
/// ends, B ends. The label names a tenant only while one runs alone, and is gone afterwards, so a
/// workflow call with no scope is refused as having none, not as having lost a tenant's.
#[laravel::test(app = label_app)]
async fn overlapping_scopes_leave_no_label_behind(app: Application) {
    let Some(url) = database_url("overlapping_scopes_leave_no_label_behind") else {
        return;
    };
    let _ = &app;
    with_rollout(&url, LABEL, LABEL_TENANTS, |teams| async move {
        let (a, b) = (&teams[0], &teams[1]);
        assert_eq!(label(), None);

        // Nested scopes: the innermost names the label, and each restores the one around it.
        tenancy::run(a, async {
            assert_eq!(label().as_deref(), Some(a.0.as_str()));
            tenancy::central(async { assert_eq!(label(), None) }).await;
            tenancy::run(b, async {
                assert_eq!(label().as_deref(), Some(b.0.as_str()));
            })
            .await
            .unwrap();
            assert_eq!(label().as_deref(), Some(a.0.as_str()));
        })
        .await
        .unwrap();
        assert_eq!(label(), None);

        let (a_in, b_in, a_out) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        let seen = Arc::new(Mutex::new(Vec::new()));
        let first = {
            let (a_in, b_in, seen) = (Arc::clone(&a_in), Arc::clone(&b_in), Arc::clone(&seen));
            tenancy::run(a, async move {
                a_in.notify_one();
                b_in.notified().await;
                seen.lock().unwrap().push(("both", label()));
            })
        };
        let second = {
            let (a_in, b_in, a_out, seen) = (
                Arc::clone(&a_in),
                Arc::clone(&b_in),
                Arc::clone(&a_out),
                Arc::clone(&seen),
            );
            tenancy::run(b, async move {
                a_in.notified().await;
                b_in.notify_one();
                a_out.notified().await;
                seen.lock().unwrap().push(("b alone", label()));
            })
        };
        let first = async {
            let ended = first.await;
            a_out.notify_one();
            ended
        };
        let (first, second) = futures_util::join!(first, second);
        first.unwrap();
        second.unwrap();

        assert_eq!(
            *seen.lock().unwrap(),
            [("both", None), ("b alone", Some(b.0.clone()))]
        );
        assert_eq!(label(), None, "a finished scope's key was left behind");
        let refused = laravel::workflow::resume("tenancy_test.label", serde_json::json!(null))
            .await
            .unwrap_err();
        assert!(
            matches!(
                refused.downcast_ref::<TenancyError>(),
                Some(TenancyError::WorkflowWithoutScope)
            ),
            "{refused}"
        );
    })
    .await;
}
