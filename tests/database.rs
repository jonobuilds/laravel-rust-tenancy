//! Milestone 3 against a real PostgreSQL server named by `TENANCY_TEST_DATABASE_URL`.
//!
//! Every database created here is `tenancy_test_*`, and every test drops its databases even when
//! it fails. See `tests/support/mod.rs`.

// Tests stay async so `#[laravel::test]` runs them inside the application's context. Their
// futures hold the framework's query futures, which are large; boxing them would only add noise.
#![allow(clippy::unused_async, clippy::large_futures)]

mod support;

use laravel::Application;
use laravel::db::AnyTransaction;
use laravel::routing::Router;
use laravel::testing::MakesHttpRequests;
use laravel_rust_tenancy::database::{AnyDatabaseManager, TenantDatabaseManager};
use laravel_rust_tenancy::middleware::InitializeTenancy;
use laravel_rust_tenancy::migrations::{MigrationStatus, TenantMigrations};
use laravel_rust_tenancy::resolvers::{HeaderResolver, find_with};
use laravel_rust_tenancy::{TenantKey, tenancy, tenant_migration};
use support::{
    PREFIX, Team, database_app, database_builder, database_url, execute, scalar,
    url_or_unreachable, with_tenants,
};

fn app() -> Application {
    database_app(&url_or_unreachable(), |_| {})
}

/// Create a `marker` table in the current database naming its owner.
async fn mark(team: &Team) {
    execute("CREATE TABLE marker (owner TEXT NOT NULL)").await;
    laravel::db::default_connection()
        .unwrap()
        .query(support::q("INSERT INTO marker (owner) VALUES ($1)"))
        .bind(team.0.as_str())
        .statement()
        .await
        .unwrap();
}

/// What the current scope sees: its database and its marker's owner.
async fn observe() -> (String, String) {
    (
        scalar("SELECT current_database()::text").await,
        scalar("SELECT owner FROM marker").await,
    )
}

// Invariant 2: concurrent tenants never see each other's connection.

/// Check, across awaits, that the current scope only sees `team`'s database.
async fn watch(team: &Team) {
    for _ in 0..20 {
        let (database, owner) = observe().await;
        assert_eq!(database, format!("{PREFIX}{}", team.0));
        assert_eq!(owner, team.0);
        tokio::task::yield_now().await;
    }
}

#[laravel::test(app = app)]
async fn concurrent_scopes_use_their_own_databases(_app: Application) {
    let Some(url) = database_url("concurrent_scopes_use_their_own_databases") else {
        return;
    };

    with_tenants(&url, &["iso_a", "iso_b"], |teams| async move {
        for team in &teams {
            tenancy::run(team, mark(team)).await.unwrap();
        }

        let (a, b) = tokio::join!(
            tenancy::run(&teams[0], watch(&teams[0])),
            tenancy::run(&teams[1], watch(&teams[1])),
        );
        a.unwrap();
        b.unwrap();
    })
    .await;
}

#[laravel::test(app = app)]
async fn central_inside_a_tenant_uses_the_central_database(_app: Application) {
    let Some(url) = database_url("central_inside_a_tenant_uses_the_central_database") else {
        return;
    };

    let central_database = support::url_database(&url);
    with_tenants(&url, &["central"], |teams| async move {
        let team = &teams[0];
        tenancy::run(team, async {
            let central = tenancy::central(scalar("SELECT current_database()::text")).await;
            assert_eq!(central, central_database);

            let tenant = scalar("SELECT current_database()::text").await;
            assert_eq!(tenant, format!("{PREFIX}{}", team.0));
        })
        .await
        .unwrap();
    })
    .await;
}

fn http_app() -> Application {
    database_builder(&url_or_unreachable(), |_| {})
        .with_routing(|routing, _config| {
            routing.routes(|route: &mut Router| {
                let teams = find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) });
                route
                    .middleware(InitializeTenancy::new(HeaderResolver::new(), teams))
                    .group(|route| {
                        route.get("/observe", || async {
                            let (database, first_owner) = observe().await;
                            for _ in 0..10 {
                                tokio::task::yield_now().await;
                            }
                            let (_, second_owner) = observe().await;
                            assert_eq!(first_owner, second_owner);
                            format!("{database}|{first_owner}")
                        });
                    });
            });
        })
        .create()
}

#[laravel::test(app = http_app)]
async fn concurrent_requests_use_their_own_databases(app: Application) {
    let Some(url) = database_url("concurrent_requests_use_their_own_databases") else {
        return;
    };

    with_tenants(&url, &["http_a", "http_b"], |teams| async move {
        for team in &teams {
            tenancy::run(team, mark(team)).await.unwrap();
        }

        let requests = (0..3).flat_map(|_| teams.iter()).map(|team| {
            let request = app.get("/observe").header("x-tenant", &team.0);
            async move { (team, request.await) }
        });
        for (team, response) in futures_util::future::join_all(requests).await {
            response
                .assert_status(200)
                .assert_see(&format!("{PREFIX}{}|{}", team.0, team.0));
        }
    })
    .await;
}

// TenantDatabaseManager

#[laravel::test(app = app)]
async fn the_manager_creates_checks_and_drops_databases(_app: Application) {
    let Some(url) = database_url("the_manager_creates_checks_and_drops_databases") else {
        return;
    };
    support::sweep(&url).await;

    let manager = AnyDatabaseManager::from_config().unwrap();
    let name = format!("{PREFIX}{}", support::unique_key("manager"));

    assert!(!manager.exists(&name).await.unwrap());
    manager.create(&name).await.unwrap();
    let created = manager.exists(&name).await;
    let dropped = manager.drop(&name).await;

    assert!(created.unwrap());
    dropped.unwrap();
    assert!(!manager.exists(&name).await.unwrap());
    assert!(
        manager.drop(&name).await.is_err(),
        "dropping a missing database errors"
    );
}

// The tenant migrator

async fn create_projects(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query(support::q(
        "CREATE TABLE projects (id BIGSERIAL PRIMARY KEY, name TEXT NOT NULL)",
    ))
    .statement()
    .await?;
    Ok(())
}

async fn add_project_owner(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query(support::q("ALTER TABLE projects ADD COLUMN owner TEXT"))
        .statement()
        .await?;
    Ok(())
}

async fn create_tasks(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query(support::q("CREATE TABLE tasks (id BIGSERIAL PRIMARY KEY)"))
        .statement()
        .await?;
    Ok(())
}

async fn create_half_then_fail(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query(support::q(
        "CREATE TABLE half_done (id BIGSERIAL PRIMARY KEY)",
    ))
    .statement()
    .await?;
    Err(laravel::Error::msg("the migration failed on purpose"))
}

async fn create_slowly(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query(support::q("SELECT pg_sleep(0.5)"))
        .statement()
        .await?;
    tx.query(support::q("CREATE TABLE slow (id BIGSERIAL PRIMARY KEY)"))
        .statement()
        .await?;
    Ok(())
}

fn base_migrations() -> TenantMigrations {
    TenantMigrations::new()
        .add(
            "2026_12_01_000001_create_projects",
            tenant_migration!(create_projects),
        )
        .add(
            "2026_12_01_000002_add_project_owner",
            tenant_migration!(add_project_owner),
        )
}

async fn table_exists(table: &'static str) -> bool {
    support::table_exists(table).await
}

async fn recorded() -> Vec<(String, i64)> {
    support::applied_migrations().await
}

#[laravel::test(app = app)]
async fn migrations_run_once_in_batches_and_report_status(_app: Application) {
    let Some(url) = database_url("migrations_run_once_in_batches_and_report_status") else {
        return;
    };

    with_tenants(&url, &["migrate"], |teams| async move {
        tenancy::run(&teams[0], async {
            let connection = laravel::db::default_connection().unwrap();
            let migrations = base_migrations();

            let status = migrations.status(&connection).await.unwrap();
            assert!(status.iter().all(MigrationStatus::is_pending));

            let mut started = Vec::new();
            let ran = migrations
                .migrate_with(&connection, |name| started.push(name.to_owned()))
                .await
                .unwrap();
            assert_eq!(ran, migrations.names());
            assert_eq!(started, migrations.names());
            assert!(table_exists("projects").await);

            assert_eq!(
                migrations.migrate(&connection).await.unwrap(),
                Vec::<&str>::new()
            );

            let more = base_migrations().add(
                "2026_12_01_000003_create_tasks",
                tenant_migration!(create_tasks),
            );
            assert_eq!(
                more.migrate(&connection).await.unwrap(),
                ["2026_12_01_000003_create_tasks"]
            );

            assert_eq!(
                recorded().await,
                [
                    ("2026_12_01_000001_create_projects".to_owned(), 1),
                    ("2026_12_01_000002_add_project_owner".to_owned(), 1),
                    ("2026_12_01_000003_create_tasks".to_owned(), 2),
                ]
            );
            let status = more.status(&connection).await.unwrap();
            assert_eq!(
                status.iter().map(|status| status.batch).collect::<Vec<_>>(),
                [Some(1), Some(1), Some(2)]
            );
            assert!(
                base_migrations()
                    .unknown(&connection)
                    .await
                    .unwrap()
                    .contains("2026_12_01_000003_create_tasks")
            );
        })
        .await
        .unwrap();
    })
    .await;
}

#[laravel::test(app = app)]
async fn a_failed_migration_rolls_back_and_stops_the_run(_app: Application) {
    let Some(url) = database_url("a_failed_migration_rolls_back_and_stops_the_run") else {
        return;
    };

    with_tenants(&url, &["failing"], |teams| async move {
        tenancy::run(&teams[0], async {
            let connection = laravel::db::default_connection().unwrap();
            let migrations = TenantMigrations::new()
                .add(
                    "2026_12_01_000001_create_projects",
                    tenant_migration!(create_projects),
                )
                .add(
                    "2026_12_01_000002_half_then_fail",
                    tenant_migration!(create_half_then_fail),
                )
                .add(
                    "2026_12_01_000003_create_tasks",
                    tenant_migration!(create_tasks),
                );

            let error = migrations.migrate(&connection).await.unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("2026_12_01_000002_half_then_fail"),
                "{error}"
            );

            assert!(
                table_exists("projects").await,
                "the earlier migration stays applied"
            );
            let mysql = support::driver() == support::TestDriver::MySql;
            // MySQL commits schema changes as it goes, so the failed migration's table stays,
            // and the migration is recorded as partially applied rather than rolled back.
            assert_eq!(
                table_exists("half_done").await,
                mysql,
                "the failed migration rolled back (except on MySQL)"
            );
            assert!(!table_exists("tasks").await, "later migrations didn't run");
            assert_eq!(
                recorded().await,
                [("2026_12_01_000001_create_projects".to_owned(), 1)]
            );
            let partial = support::partially_applied().await;
            if mysql {
                assert_eq!(partial, ["2026_12_01_000002_half_then_fail"]);
            } else {
                assert_eq!(partial, [] as [std::string::String; 0]);
            }

            let pending: Vec<_> = migrations
                .status(&connection)
                .await
                .unwrap()
                .into_iter()
                .filter(MigrationStatus::is_pending)
                .map(|status| status.name)
                .collect();
            if mysql {
                assert_eq!(pending, ["2026_12_01_000003_create_tasks"]);
                let statuses = migrations.status(&connection).await.unwrap();
                assert!(statuses[1].partially_applied, "{statuses:?}");
                // A later run refuses to go past it until it's repaired.
                let error = migrations.migrate(&connection).await.unwrap_err();
                assert!(
                    matches!(
                        error.downcast_ref(),
                        Some(laravel_rust_tenancy::TenancyError::PartiallyApplied { .. })
                    ),
                    "{error}"
                );
                support::forget_partial_migrations().await;
            } else {
                assert_eq!(
                    pending,
                    [
                        "2026_12_01_000002_half_then_fail",
                        "2026_12_01_000003_create_tasks"
                    ]
                );
            }

            // The lock was released after the failure, so another run can take it.
            assert!(base_migrations().migrate(&connection).await.is_ok());
        })
        .await
        .unwrap();
    })
    .await;
}

#[laravel::test(app = app)]
async fn concurrent_runs_on_one_tenant_take_turns(_app: Application) {
    let Some(url) = database_url("concurrent_runs_on_one_tenant_take_turns") else {
        return;
    };

    with_tenants(&url, &["locking"], |teams| async move {
        tenancy::run(&teams[0], async {
            let connection = laravel::db::default_connection().unwrap();
            let migrations = TenantMigrations::new().add(
                "2026_12_01_000001_create_slowly",
                tenant_migration!(create_slowly),
            );

            let (first, second) = tokio::join!(
                migrations.migrate(&connection),
                migrations.migrate(&connection)
            );
            let mut ran = [first.unwrap().len(), second.unwrap().len()];
            ran.sort_unstable();

            assert_eq!(ran, [0, 1], "exactly one run applies the migration");
            assert_eq!(
                recorded().await,
                [("2026_12_01_000001_create_slowly".to_owned(), 1)]
            );
        })
        .await
        .unwrap();
    })
    .await;
}

#[laravel::test(app = app)]
async fn tenants_have_separate_migration_state(_app: Application) {
    let Some(url) = database_url("tenants_have_separate_migration_state") else {
        return;
    };

    with_tenants(&url, &["state_a", "state_b"], |teams| async move {
        let migrations = base_migrations();
        tenancy::run(&teams[0], async {
            migrations
                .migrate(&laravel::db::default_connection().unwrap())
                .await
                .unwrap();
        })
        .await
        .unwrap();

        tenancy::run(&teams[1], async {
            let status = migrations
                .status(&laravel::db::default_connection().unwrap())
                .await
                .unwrap();
            assert!(status.iter().all(MigrationStatus::is_pending));
            assert!(!table_exists("projects").await);
        })
        .await
        .unwrap();
    })
    .await;
}

// Eviction closes the evicted tenant's pool.

fn one_connection_app() -> Application {
    database_app(&url_or_unreachable(), |config| {
        config.connection_cache_size = std::num::NonZeroUsize::new(1).unwrap();
    })
}

/// Sessions open on `database`, counted on the central connection.
async fn sessions_on(database: &str) -> i64 {
    support::sessions_on(database).await
}

/// Wait up to five seconds for `database` to have `expected` sessions, and return the last count.
async fn wait_for_sessions(database: &str, expected: i64) -> i64 {
    let mut count = sessions_on(database).await;
    for _ in 0..50 {
        if count == expected {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        count = sessions_on(database).await;
    }
    count
}

#[laravel::test(app = one_connection_app)]
async fn an_evicted_tenant_connection_closes_its_sessions(_app: Application) {
    let Some(url) = database_url("an_evicted_tenant_connection_closes_its_sessions") else {
        return;
    };

    with_tenants(&url, &["evict_a", "evict_b"], |teams| async move {
        let [a, b] = [&teams[0], &teams[1]];
        let (database_a, database_b) = (format!("{PREFIX}{}", a.0), format!("{PREFIX}{}", b.0));

        tenancy::run(a, scalar("SELECT 'a'")).await.unwrap();
        assert!(
            sessions_on(&database_a).await > 0,
            "the check can't see a's idle pool"
        );

        // The cache holds one idle connection, so entering `b` evicts `a`.
        tenancy::run(b, scalar("SELECT 'b'")).await.unwrap();

        assert_eq!(
            wait_for_sessions(&database_a, 0).await,
            0,
            "the evicted pool is still connected"
        );
        assert!(
            sessions_on(&database_b).await > 0,
            "b's pool should stay open"
        );
    })
    .await;
}

// The tenant database is verified once, on first registration.

fn verify_app() -> Application {
    database_app(&url_or_unreachable(), |_| {})
}

#[laravel::test(app = verify_app)]
async fn a_new_tenant_connection_is_verified_once_before_registration(_app: Application) {
    let Some(url) = database_url("a_new_tenant_connection_is_verified_once_before_registration")
    else {
        return;
    };

    with_tenants(&url, &["verify"], |teams| async move {
        let checks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = std::sync::Arc::clone(&checks);
        laravel::db::listen(move |query| {
            if query.connection == "on-demand" && query.sql.contains(support::verify_sql_fragment())
            {
                counted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        });

        for _ in 0..3 {
            Box::pin(tenancy::run(&teams[0], scalar("SELECT 1::text")))
                .await
                .unwrap();
        }
        assert_eq!(checks.load(std::sync::atomic::Ordering::Relaxed), 1);
    })
    .await;
}
