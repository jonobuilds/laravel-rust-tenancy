//! The tenant lifecycle: `Tenants::provision`, `Tenants::deprovision`, the `ProvisionTenant` job,
//! and requests for tenants that aren't ready, on the driver `TENANCY_TEST_DRIVER` selects.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use std::sync::atomic::{AtomicBool, Ordering};

use laravel::Application;
use laravel::config::database::ConnectionConfig;
use laravel::config::queue;
use laravel::db::AnyTransaction;
use laravel::routing::Router;
use laravel::testing::{MakesConsoleRequests, MakesHttpRequests};
use laravel::time::ToSpan as _;
use laravel_rust_tenancy::database::TenantDatabaseManager as _;
use laravel_rust_tenancy::middleware::InitializeTenancy;
use laravel_rust_tenancy::migrations::TenantMigrations;
use laravel_rust_tenancy::provisioning::{IfReady, ProvisionTenant};
use laravel_rust_tenancy::resolvers::{FindWith, HeaderResolver, find_with};
use laravel_rust_tenancy::{Mode, TenancyError, TenantKey, Tenants, tenancy, tenant_migration};
use support::{
    PREFIX, Team, TestDriver, database_builder, database_url, driver, process_key,
    url_or_unreachable, with_cleanup, with_keys,
};

const QUEUE_DB: &str = "queue_db";

mod queue_tables {
    laravel::queue::tables!();
}

type Finder = FindWith<Team, fn(TenantKey) -> std::future::Ready<laravel::Result<Option<Team>>>>;

/// Knows every tenant except keys starting with `ghost`: a tenant's row "exists" unless it's a
/// ghost.
fn teams() -> Finder {
    fn find(key: TenantKey) -> std::future::Ready<laravel::Result<Option<Team>>> {
        let known = !key.as_str().starts_with("ghost");
        std::future::ready(Ok(known.then(|| Team(key.into()))))
    }
    find_with(find as fn(_) -> _)
}

async fn create_notes(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query(support::q(
        "CREATE TABLE notes (id BIGSERIAL PRIMARY KEY, body TEXT NOT NULL)",
    ))
    .statement()
    .await?;
    Ok(())
}

/// Lets `flaky_*` tenants finish their second migration.
static FLAKY_FIXED: AtomicBool = AtomicBool::new(false);
static GATE_STARTED: tokio::sync::Notify = tokio::sync::Notify::const_new();
static GATE: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// Creates a table, then fails for `flaky_*` tenants until fixed, or waits at a gate for
/// `gated_*` tenants.
async fn second(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    let key = tenancy::current_key().unwrap_or_default();
    tx.query(support::q(
        "CREATE TABLE second_half (id BIGINT PRIMARY KEY)",
    ))
    .statement()
    .await?;
    if key.starts_with("flaky") && !FLAKY_FIXED.load(Ordering::SeqCst) {
        return Err(laravel::Error::msg(
            "the migration fails part-way on purpose",
        ));
    }
    if key.starts_with("gated") {
        GATE_STARTED.notify_one();
        GATE.notified().await;
    }
    Ok(())
}

fn migrations() -> TenantMigrations {
    TenantMigrations::new()
        .add(
            "2026_12_02_000001_create_notes",
            tenant_migration!(create_notes),
        )
        .add("2026_12_02_000002_second", tenant_migration!(second))
}

static IN_FLIGHT_STARTED: tokio::sync::Notify = tokio::sync::Notify::const_new();
static IN_FLIGHT_RELEASE: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// The queue database's key for `test`: each test has its own.
fn queue_key(test: &str) -> String {
    process_key(&format!("q_life_{test}"))
}

fn app(test: &str) -> Application {
    let url = url_or_unreachable();
    let queue_url = support::with_database_name(&url, &format!("{PREFIX}{}", queue_key(test)));
    database_builder(&url, |_| {})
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
        })
        .with_services(|app| {
            app.instance(Tenants::new(teams()));
            app.instance(migrations());
        })
        .with_routing(|routing, _config| {
            routing.routes(|route: &mut Router| {
                route
                    .middleware(InitializeTenancy::new(HeaderResolver::new(), teams()))
                    .group(|route| {
                        route.get("/db", || async { support::current_database().await });
                        route.get("/slow", || async {
                            let before = support::current_database().await;
                            IN_FLIGHT_STARTED.notify_one();
                            IN_FLIGHT_RELEASE.notified().await;
                            // The tenant's database is gone by now.
                            let after = laravel::db::default_connection()
                                .map(|connection| {
                                    connection.query(support::q("SELECT current_database()::text"))
                                })
                                .map_err(|error| error.to_string());
                            let after = match after {
                                Ok(query) => match query.scalar::<String>().await {
                                    Ok(value) => value.unwrap_or_default(),
                                    Err(error) => format!("error: {error}"),
                                },
                                Err(error) => format!("error: {error}"),
                            };
                            format!("{before}|{after}")
                        });
                    });
            });
        })
        .create()
}

async fn get(app: &Application, path: &str, team: &Team) -> (u16, String) {
    let response = app.get(path).header("x-tenant", &team.0).await;
    (response.status().as_u16(), response.text())
}

fn tenants() -> Tenants {
    Tenants::new(teams())
}

fn database(team: &Team) -> String {
    format!("{PREFIX}{}", team.0)
}

/// Run `body` with a queue database ready, and drop the tenant databases of `keys` afterwards.
async fn with_lifecycle<Fut: Future<Output = ()>>(
    test: &str,
    url: &str,
    keys: &[String],
    body: impl FnOnce() -> Fut,
) {
    with_keys(url, vec![queue_key(test)], |_| async move {
        let connection = laravel::db::connection(QUEUE_DB).unwrap();
        connection
            .transaction(async |tx| queue_tables::migrate(tx).await)
            .await
            .unwrap();
        with_cleanup(url, keys, body()).await;
    })
    .await;
}

fn basic_app() -> Application {
    app("basic")
}

#[laravel::test(app = basic_app)]
async fn provision_and_deprovision_on_each_driver(app: Application) {
    let Some(url) = database_url("provision_and_deprovision_on_each_driver") else {
        return;
    };
    let team = Team(process_key("life"));
    let central = support::url_database(&url);
    with_lifecycle("basic", &url, std::slice::from_ref(&team.0), || async {
        // The row exists, the database doesn't: not ready, and nothing reached a database.
        assert_eq!(get(&app, "/db", &team).await.0, 503);

        let report = tenants().provision(&team).await.unwrap();
        assert!(report.created);
        assert!(report.ready);
        assert_eq!(
            report.migrated,
            ["2026_12_02_000001_create_notes", "2026_12_02_000002_second"]
        );
        assert_eq!(get(&app, "/db", &team).await, (200, database(&team)));

        // Provisioning a new tenant again is refused: its database exists. It stays ready.
        let again = tenants().provision(&team).await.unwrap_err();
        assert!(
            matches!(
                again.downcast_ref(),
                Some(TenancyError::DatabaseExists { .. })
            ),
            "{again}"
        );
        assert_eq!(get(&app, "/db", &team).await.0, 200);
        // Resuming refuses a ready database unless told to migrate it.
        let resumed = tenants()
            .resume_provisioning(&team, IfReady::Refuse)
            .await
            .unwrap_err();
        assert!(
            matches!(
                resumed.downcast_ref(),
                Some(TenancyError::AlreadyProvisioned { .. })
            ),
            "{resumed}"
        );
        let migrated = tenants()
            .resume_provisioning(&team, IfReady::Migrate)
            .await
            .unwrap();
        assert!(!migrated.created && migrated.ready && migrated.migrated.is_empty());
        assert_eq!(get(&app, "/db", &team).await.0, 200);

        let dropped = tenants().deprovision(&team).await.unwrap();
        assert!(dropped.dropped);
        let (status, body) = get(&app, "/db", &team).await;
        assert_eq!(status, 503, "{body}");
        assert!(!body.contains(&central), "{body}");
        assert!(!tenants().deprovision(&team).await.unwrap().dropped);
    })
    .await;
}

fn rerun_app() -> Application {
    app("rerun")
}

#[laravel::test(app = rerun_app)]
async fn provision_can_be_rerun_after_a_forced_mid_migration_failure(app: Application) {
    let Some(url) = database_url("provision_can_be_rerun_after_a_forced_mid_migration_failure")
    else {
        return;
    };
    let team = Team(process_key("flaky"));
    with_lifecycle("rerun", &url, std::slice::from_ref(&team.0), || async {
        let error = tenants().provision(&team).await.unwrap_err();
        assert!(error.to_string().contains("second"), "{error}");
        assert_eq!(get(&app, "/db", &team).await.0, 503, "half-provisioned");

        // Run again before the cause is fixed: still failing, still not ready, nothing worse.
        let resumer = tenants();
        let resume = || resumer.resume_provisioning(&team, IfReady::Refuse);
        assert!(resume().await.is_err());
        assert_eq!(get(&app, "/db", &team).await.0, 503);

        FLAKY_FIXED.store(true, Ordering::SeqCst);
        if driver() == TestDriver::MySql {
            // MySQL kept the half-done migration's table and reports it partially applied: the
            // run refuses to pass it until it's repaired.
            let error = resume().await.unwrap_err();
            assert!(
                matches!(
                    error.downcast_ref(),
                    Some(TenancyError::PartiallyApplied { .. })
                ),
                "{error}"
            );
            let connection = support::direct_connection(&url, &database(&team));
            for sql in [
                "DROP TABLE second_half",
                "DELETE FROM tenant_migrations WHERE status <> 'applied'",
            ] {
                connection.query(sql).statement().await.unwrap();
            }
            connection.close().await;
        }

        let report = resume().await.unwrap();
        assert!(!report.created, "the database was kept");
        assert_eq!(report.migrated, ["2026_12_02_000002_second"]);
        assert_eq!(get(&app, "/db", &team).await, (200, database(&team)));
    })
    .await;
}

fn early_app() -> Application {
    app("early")
}

#[laravel::test(app = early_app)]
async fn a_request_before_provisioning_finishes_is_refused_and_reaches_no_database(
    app: Application,
) {
    let Some(url) =
        database_url("a_request_before_provisioning_finishes_is_refused_and_reaches_no_database")
    else {
        return;
    };
    let early = Team(process_key("early"));
    let gated = Team(process_key("gated"));
    let central = support::url_database(&url);
    with_lifecycle(
        "early",
        &url,
        &[early.0.clone(), gated.0.clone()],
        || async {
            // The row exists; the database doesn't yet.
            let (status, body) = get(&app, "/db", &early).await;
            assert_eq!(status, 503);
            assert!(!body.contains(&central), "{body}");

            // The database exists but isn't migrated.
            app.command(&format!("tenants:create-database --tenant={}", early.0))
                .await
                .assert_successful();
            assert_eq!(get(&app, "/db", &early).await.0, 503);

            // Provisioning in this very process, part-way through its migrations: a request that
            // arrives now must not reuse the connection provisioning registered.
            let provision = tenants();
            let (provisioned, during) = tokio::join!(provision.provision(&gated), async {
                GATE_STARTED.notified().await;
                let during = get(&app, "/db", &gated).await;
                GATE.notify_one();
                during
            });
            assert_eq!(during.0, 503, "{}", during.1);
            assert!(!during.1.contains(&central), "{}", during.1);
            provisioned.unwrap();
            assert_eq!(get(&app, "/db", &gated).await, (200, database(&gated)));

            // And the early tenant becomes ready once migrated.
            app.command(&format!("tenants:migrate --tenant={}", early.0))
                .await
                .assert_successful();
            assert_eq!(get(&app, "/db", &early).await, (200, database(&early)));
        },
    )
    .await;
}

fn inflight_app() -> Application {
    app("inflight")
}

#[laravel::test(app = inflight_app)]
async fn deprovision_while_a_request_is_in_flight(app: Application) {
    let Some(url) = database_url("deprovision_while_a_request_is_in_flight") else {
        return;
    };
    let team = Team(process_key("inflight"));
    let other = Team(process_key("bystander"));
    let central = support::url_database(&url);
    with_lifecycle(
        "inflight",
        &url,
        &[team.0.clone(), other.0.clone()],
        || async {
            tenants().provision(&team).await.unwrap();
            tenants().provision(&other).await.unwrap();

            let (response, ()) = tokio::join!(get(&app, "/slow", &team), async {
                IN_FLIGHT_STARTED.notified().await;
                tenants().deprovision(&team).await.unwrap();
                IN_FLIGHT_RELEASE.notify_one();
            });

            // The request saw only its own database, before and after the drop: its later query
            // failed or still named the dropped database. Never the central database or another
            // tenant's.
            let (status, body) = response;
            assert_eq!(status, 200, "{body}");
            let (before, after) = body.split_once('|').unwrap();
            assert_eq!(before, database(&team));
            assert!(
                after.starts_with("error") || after.is_empty() || after == database(&team),
                "{after}"
            );
            assert_ne!(after, central);
            assert_ne!(after, database(&other));

            // Later requests for the tenant are refused; the other tenant is untouched.
            assert_eq!(get(&app, "/db", &team).await.0, 503);
            assert_eq!(get(&app, "/db", &other).await, (200, database(&other)));
        },
    )
    .await;
}

fn twice_app() -> Application {
    app("twice")
}

#[laravel::test(app = twice_app)]
async fn two_provision_calls_for_one_tenant_at_once(app: Application) {
    let Some(url) = database_url("two_provision_calls_for_one_tenant_at_once") else {
        return;
    };
    let team = Team(process_key("twice"));
    with_lifecycle("twice", &url, std::slice::from_ref(&team.0), || async {
        let (one, two) = (tenants(), tenants());
        let (first, second) = tokio::join!(one.provision(&team), two.provision(&team));
        // Exactly one call created the database; the other found it and left it alone.
        let (won, lost) = match (first, second) {
            (Ok(won), Err(lost)) | (Err(lost), Ok(won)) => (won, lost),
            other => panic!("expected one success and one refusal: {other:?}"),
        };
        assert!(
            matches!(
                lost.downcast_ref(),
                Some(TenancyError::DatabaseExists { .. })
            ),
            "{lost}"
        );
        assert!(won.created && won.ready);
        assert_eq!(
            won.migrated,
            ["2026_12_02_000001_create_notes", "2026_12_02_000002_second"],
            "each migration ran once"
        );
        assert_eq!(get(&app, "/db", &team).await, (200, database(&team)));
    })
    .await;
}

fn single_app() -> Application {
    database_builder(&support::unreachable_url(), |config| {
        config.mode = Mode::SingleDatabase;
    })
    .create()
}

#[laravel::test(app = single_app)]
async fn provision_and_deprovision_refuse_single_database_mode(_app: Application) {
    let team = Team("acme".into());
    for error in [
        tenants().provision(&team).await.unwrap_err(),
        tenants().deprovision(&team).await.unwrap_err(),
    ] {
        assert!(
            matches!(
                error.downcast_ref(),
                Some(TenancyError::RequiresDatabaseMode { .. })
            ),
            "{error}"
        );
    }
}

fn central_prefixed_key() -> String {
    process_key("life_central")
}

fn protected_app() -> Application {
    let url = url_or_unreachable();
    let central = support::with_database_name(&url, &format!("{PREFIX}{}", central_prefixed_key()));
    support::database_builder_on(&url, &central, |_| {}).create()
}

#[laravel::test(app = protected_app)]
async fn provision_and_deprovision_refuse_a_prefixed_central_database(_app: Application) {
    let Some(url) = database_url("provision_and_deprovision_refuse_a_prefixed_central_database")
    else {
        return;
    };
    let key = central_prefixed_key();
    support::with_database(&url, &format!("{PREFIX}{key}"), async {
        let team = Team(key.clone());
        for error in [
            tenants().provision(&team).await.unwrap_err(),
            tenants().deprovision(&team).await.unwrap_err(),
        ] {
            assert!(
                matches!(
                    error.downcast_ref(),
                    Some(TenancyError::ProtectedDatabase { .. })
                ),
                "{error}"
            );
        }
        // Still there.
        assert_eq!(support::current_database().await, format!("{PREFIX}{key}"));
    })
    .await;
}

/// Work `queue` until it's empty.
async fn work(app: &Application, queue: &str) {
    app.command(&format!(
        "queue:work database --queue={queue} --stop-when-empty --sleep=0"
    ))
    .await
    .assert_successful();
}

fn job_app() -> Application {
    app("job")
}

#[laravel::test(app = job_app)]
async fn the_provision_tenant_job_provisions_and_fails_for_good_without_a_row(app: Application) {
    let Some(url) =
        database_url("the_provision_tenant_job_provisions_and_fails_for_good_without_a_row")
    else {
        return;
    };
    let team = Team(process_key("signup"));
    let ghost = Team(process_key("ghost"));
    let other = Team(process_key("dispatcher"));
    let queue = format!("provision_{}", std::process::id());
    let keys = [team.0.clone(), ghost.0.clone(), other.0.clone()];
    with_lifecycle("job", &url, &keys, || async {
        // Dispatched from inside a tenant scope, as a signup handler might be: it still runs
        // centrally.
        tenants().provision(&other).await.unwrap();
        let key = TenantKey::parse(&team.0).unwrap();
        let ghost_key = TenantKey::parse(&ghost.0).unwrap();
        let queue_name = queue.clone();
        tenancy::run(&other, async move {
            ProvisionTenant::new(&key)
                .dispatch()
                .on_queue(&queue_name)
                .await
                .unwrap();
            ProvisionTenant::new(&ghost_key)
                .dispatch()
                .on_queue(&queue_name)
                .await
                .unwrap();
        })
        .await
        .unwrap();
        work(&app, &queue).await;

        assert_eq!(get(&app, "/db", &team).await, (200, database(&team)));
        let failed = laravel::db::connection(QUEUE_DB)
            .unwrap()
            .query("SELECT count(*) FROM failed_jobs")
            .scalar::<i64>()
            .await
            .unwrap();
        assert_eq!(
            failed,
            Some(1),
            "the ghost's job failed once, without retries"
        );
        let manager = laravel_rust_tenancy::database::AnyDatabaseManager::from_config().unwrap();
        assert!(!manager.exists(&database(&ghost)).await.unwrap());
    })
    .await;
}
