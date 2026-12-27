//! Laravel Rust 0.4's isolated commands (`#[command(isolated)]`, and `isolatable` commands run
//! with `--isolated`), run as tenants through `tenants:run` and run centrally.
//!
//! The framework takes the isolation lock `framework/command:{len}:{name}` through the default
//! cache store, in its console's `run_command`. `tenants:run` runs a registered command itself, so
//! the package takes the same lock, inside each tenant's scope: with a `TenantStore` default it is
//! in the tenant's segment, so one tenant's run never skips another's, and a central run (in the
//! central segment) skips neither. Each test runs in database-per-tenant and single-database mode,
//! on an unreachable URL: nothing here needs a database.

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
use laravel::testing::MakesConsoleRequests;
use laravel::time::ToSpan;
use laravel_rust_tenancy::resolvers::find_with;
use laravel_rust_tenancy::tenant_commands::TenantCommands;
use laravel_rust_tenancy::{Mode, TenantKey, Tenants, tenancy};
use support::{Team, database_builder, process_key, unreachable_url};

/// What each run saw: `(command, where, whether its lock was held in its own segment)`, where
/// `where` is the tenant's key or `central`.
static RUNS: Mutex<Vec<(String, String, bool)>> = Mutex::new(Vec::new());

fn runs_for(keys: &[&str]) -> Vec<(String, String, bool)> {
    let mut runs: Vec<_> = RUNS
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, at, _)| keys.contains(&at.as_str()))
        .cloned()
        .collect();
    runs.sort();
    runs
}

/// The framework's isolation lock name for the command `name`.
fn lock_name(name: &str) -> String {
    format!("framework/command:{}:{name}", name.len())
}

/// Records the run, and whether `name`'s isolation lock is held in the current segment: if this
/// run holds it, no one else can take it here.
async fn record(name: &str) -> laravel::Result<u8> {
    let at = tenancy::checked_key()?.unwrap_or_else(|| "central".to_owned());
    let probe = laravel::cache::lock(&lock_name(name), 1.minutes())?;
    let taken = probe.acquire().await?;
    if taken {
        probe.release().await?;
    }
    RUNS.lock().unwrap().push((name.to_owned(), at, !taken));
    Ok(0)
}

/// Always isolated.
#[derive(clap::Parser)]
#[command(name = "probe:isolated")]
struct Isolated;

#[command(isolated)]
impl Isolated {
    async fn handle(self, _console: &mut Console) -> laravel::Result<u8> {
        record("probe:isolated").await
    }
}

/// Isolated only with `--isolated`.
#[derive(clap::Parser)]
#[command(name = "probe:isolatable")]
struct Isolatable;

#[command(isolatable)]
impl Isolatable {
    async fn handle(self, _console: &mut Console) -> laravel::Result<u8> {
        record("probe:isolatable").await
    }
}

/// Its lock lasts a second, by the attribute's option, and it runs for longer.
#[derive(clap::Parser)]
#[command(name = "probe:brief")]
struct Brief;

#[command(isolated, isolated_for = 1.seconds())]
impl Brief {
    async fn handle(self, _console: &mut Console) -> laravel::Result<u8> {
        outlive_the_lock("probe:brief").await
    }
}

/// Its lock lasts as long as its own method says, from its arguments.
#[derive(clap::Parser)]
#[command(name = "probe:chosen")]
struct Chosen {
    #[arg(long)]
    seconds: i64,
}

#[command(isolated)]
impl Chosen {
    fn isolated_for(&self) -> laravel::time::Span {
        self.seconds.seconds()
    }

    async fn handle(self, _console: &mut Console) -> laravel::Result<u8> {
        outlive_the_lock("probe:chosen").await
    }
}

/// Records whether the lock is held as the command starts, and again after a second and a half.
async fn outlive_the_lock(name: &str) -> laravel::Result<u8> {
    record(name).await?;
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    record(name).await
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

fn keys(label: &str) -> [String; 2] {
    [
        process_key(&format!("iso_{label}_a")),
        process_key(&format!("iso_{label}_b")),
    ]
}

fn app(label: &str, mode: Mode) -> Application {
    app_with(label, mode, false)
}

/// With `plain`, the default cache store is Laravel's memory store, not a `TenantStore`.
fn app_with(label: &str, mode: Mode, plain: bool) -> Application {
    let keys = keys(label).to_vec();
    database_builder(&unreachable_url(), move |config| {
        config.mode = mode;
        config.allow_shared_default_cache = plain;
    })
    .with_config(move |config, _env| {
        if plain {
            config
                .cache
                .add_store("plain", laravel::config::cache::StoreConfig::Memory);
            config.cache.default = "plain".into();
        }
    })
    .with_services(move |app| {
        app.instance(directory(keys));
        app.instance(
            TenantCommands::new()
                .add::<Isolated>()
                .add::<Isolatable>()
                .add::<Brief>()
                .add::<Chosen>(),
        );
    })
    .with_commands(|commands, _config| {
        commands.add::<Isolated>();
        commands.add::<Isolatable>();
    })
    .create()
}

/// Holds `name`'s isolation lock in `tenant`'s segment, or the central one, until dropped and
/// released.
async fn hold(name: &str, tenant: Option<&str>) -> laravel::cache::Lock {
    let take = async {
        let lock = laravel::cache::lock(&lock_name(name), 1.minutes()).unwrap();
        assert!(lock.acquire().await.unwrap());
        lock
    };
    match tenant {
        Some(tenant) => tenancy::run(&Team(tenant.to_owned()), take).await.unwrap(),
        None => take.await,
    }
}

async fn release(lock: laravel::cache::Lock, tenant: Option<&str>) {
    match tenant {
        Some(tenant) => tenancy::run(&Team(tenant.to_owned()), lock.release())
            .await
            .unwrap()
            .unwrap(),
        None => lock.release().await.unwrap(),
    };
}

/// Each tenant's run holds the lock in its own segment.
async fn each_tenant_holds_its_own_lock(app: &Application, [a, b]: &[String; 2]) {
    app.command("tenants:run probe:isolated")
        .await
        .assert_successful();
    let ran = |at: &String| ("probe:isolated".to_owned(), at.clone(), true);
    assert_eq!(runs_for(&[a, b]), vec![ran(a), ran(b)]);
}

/// A run held in tenant `a` skips only `a`; one held centrally skips neither tenant.
async fn a_held_lock_skips_only_its_tenant(app: &Application, [a, b]: &[String; 2]) {
    let held = hold("probe:isolated", Some(a)).await;
    app.command("tenants:run probe:isolated")
        .await
        .assert_successful()
        .assert_output_contains("The [probe:isolated] command is already running.")
        .assert_error_output_contains(&format!(
            "Ran `probe:isolated` for 1 tenants, 0 failed. Skipped, already running: {a}."
        ))
        .assert_error_output_missing("isn't per tenant");
    release(held, Some(a)).await;
    assert_eq!(
        runs_for(&[a, b]),
        vec![("probe:isolated".to_owned(), b.clone(), true)]
    );

    let held = hold("probe:isolated", None).await;
    app.command("tenants:run probe:isolated")
        .await
        .assert_successful()
        .assert_output_missing("already running");
    release(held, None).await;
    assert_eq!(runs_for(&[a, b]).len(), 3);
}

/// `--isolated=CODE` reaches an `isolatable` command through `tenants:run`; without it, the lock
/// isn't taken.
async fn isolatable_commands_take_the_flag(app: &Application, [a, b]: &[String; 2]) {
    app.command("tenants:run probe:isolatable")
        .await
        .assert_successful();
    let unlocked = |at: &String| ("probe:isolatable".to_owned(), at.clone(), false);
    assert_eq!(runs_for(&[a, b]), vec![unlocked(a), unlocked(b)]);

    let held = hold("probe:isolatable", Some(a)).await;
    app.command("tenants:run probe:isolatable -- --isolated=3")
        .await
        .assert_exit_code(1)
        .assert_error_output_contains(&format!("{a}: exited with status 3"));
    release(held, Some(a)).await;
    let locked = ("probe:isolatable".to_owned(), b.clone(), true);
    assert!(runs_for(&[a, b]).contains(&locked));
}

/// Run directly, outside any tenant, the lock is the central segment's, and nothing fails.
async fn a_central_run_holds_the_central_lock(app: &Application) {
    let before = runs_for(&["central"]).len();
    app.command("probe:isolated").await.assert_successful();
    let runs = runs_for(&["central"]);
    // The other mode's central test may run at the same time, and records here too.
    assert!(runs.len() > before);
    assert!(runs.iter().all(|(_, _, held)| *held));
}

fn db_each_app() -> Application {
    app("db_each", Mode::Database)
}

#[laravel::test(app = db_each_app)]
async fn each_tenant_holds_its_isolation_lock_in_its_own_segment_per_tenant_database(
    app: Application,
) {
    each_tenant_holds_its_own_lock(&app, &keys("db_each")).await;
}

fn db_held_app() -> Application {
    app("db_held", Mode::Database)
}

#[laravel::test(app = db_held_app)]
async fn a_held_isolation_lock_skips_only_its_tenant_per_tenant_database(app: Application) {
    a_held_lock_skips_only_its_tenant(&app, &keys("db_held")).await;
}

fn db_flag_app() -> Application {
    app("db_flag", Mode::Database)
}

#[laravel::test(app = db_flag_app)]
async fn isolatable_commands_take_isolated_through_tenants_run_per_tenant_database(
    app: Application,
) {
    isolatable_commands_take_the_flag(&app, &keys("db_flag")).await;
}

fn db_central_app() -> Application {
    app("db_central", Mode::Database)
}

#[laravel::test(app = db_central_app)]
async fn a_central_isolated_run_holds_the_central_lock_per_tenant_database(app: Application) {
    a_central_run_holds_the_central_lock(&app).await;
}

fn single_each_app() -> Application {
    app("single_each", Mode::SingleDatabase)
}

#[laravel::test(app = single_each_app)]
async fn each_tenant_holds_its_isolation_lock_in_its_own_segment_single_database(app: Application) {
    each_tenant_holds_its_own_lock(&app, &keys("single_each")).await;
}

fn single_held_app() -> Application {
    app("single_held", Mode::SingleDatabase)
}

#[laravel::test(app = single_held_app)]
async fn a_held_isolation_lock_skips_only_its_tenant_single_database(app: Application) {
    a_held_lock_skips_only_its_tenant(&app, &keys("single_held")).await;
}

fn single_flag_app() -> Application {
    app("single_flag", Mode::SingleDatabase)
}

#[laravel::test(app = single_flag_app)]
async fn isolatable_commands_take_isolated_through_tenants_run_single_database(app: Application) {
    isolatable_commands_take_the_flag(&app, &keys("single_flag")).await;
}

fn single_central_app() -> Application {
    app("single_central", Mode::SingleDatabase)
}

#[laravel::test(app = single_central_app)]
async fn a_central_isolated_run_holds_the_central_lock_single_database(app: Application) {
    a_central_run_holds_the_central_lock(&app).await;
}

fn single_plain_app() -> Application {
    app_with("single_plain", Mode::SingleDatabase, true)
}

/// With `allow_shared_default_cache` and a plain default store, every tenant shares the lock:
/// `tenants:run` warns, and a lock held centrally skips every tenant, reported as skipped.
#[laravel::test(app = single_plain_app)]
async fn known_limit_a_plain_default_store_shares_isolation_locks_single_database(
    app: Application,
) {
    let [a, b] = keys("single_plain");
    let held = hold("probe:isolated", None).await;
    app.command("tenants:run probe:isolated")
        .await
        .assert_successful()
        .assert_error_output_contains("isn't per tenant")
        .assert_error_output_contains(&format!(
            "Ran `probe:isolated` for 0 tenants, 0 failed. Skipped, already running: {a}, {b}."
        ));
    release(held, None).await;
    assert_eq!(runs_for(&[&a, &b]), Vec::new());
}

/// `tenants:run` takes the lock for as long as the command says, by `isolated_for` in its
/// attribute or a method of its own. Without that, the lock would last the default hour, and a
/// run whose process died would keep the tenant's next ones out for as long.
async fn the_lock_lasts_as_long_as_the_command_says(app: &Application, [a, b]: &[String; 2]) {
    let ran = |name: &str, at: &String, held| (name.to_owned(), at.clone(), held);
    for (name, command) in [
        ("probe:brief", "tenants:run probe:brief"),
        ("probe:chosen", "tenants:run probe:chosen -- --seconds=1"),
    ] {
        app.command(command).await.assert_successful();
        let runs: Vec<_> = runs_for(&[a, b])
            .into_iter()
            .filter(|(ran, _, _)| ran == name)
            .collect();
        assert_eq!(
            runs,
            [
                ran(name, a, false),
                ran(name, a, true),
                ran(name, b, false),
                ran(name, b, true)
            ],
            "{name}: held as it starts, and free again before it ends"
        );
    }
    // The method's own answer is used, not one second for every command.
    app.command("tenants:run probe:chosen -- --seconds=30")
        .await
        .assert_successful();
    let free = runs_for(&[a, b])
        .into_iter()
        .filter(|(ran, _, held)| ran == "probe:chosen" && !held)
        .count();
    assert_eq!(free, 2, "a longer lock is still held at the end");
}

fn db_lasts_app() -> Application {
    app("db_lasts", Mode::Database)
}

#[laravel::test(app = db_lasts_app)]
async fn an_isolation_lock_lasts_as_long_as_the_command_says_per_tenant_database(app: Application) {
    the_lock_lasts_as_long_as_the_command_says(&app, &keys("db_lasts")).await;
}

fn single_lasts_app() -> Application {
    app("single_lasts", Mode::SingleDatabase)
}

#[laravel::test(app = single_lasts_app)]
async fn an_isolation_lock_lasts_as_long_as_the_command_says_single_database(app: Application) {
    the_lock_lasts_as_long_as_the_command_says(&app, &keys("single_lasts")).await;
}
