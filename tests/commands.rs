//! Milestone 5: tenant enumeration and the console commands.
//!
//! Tests that create databases need `TENANCY_TEST_DATABASE_URL`; enumeration tests don't.

// Tests stay async so `#[laravel::test]` runs them inside the application's context. Their
// futures hold the framework's query futures, which are large; boxing them would only add noise.
#![allow(clippy::unused_async, clippy::large_futures)]

mod support;

use std::num::NonZeroUsize;
use std::sync::Arc;

use laravel::Application;
use laravel::db::AnyTransaction;
use laravel::testing::MakesConsoleRequests;
use laravel_rust_tenancy::database::{AnyDatabaseManager, TenantDatabaseManager as _};
use laravel_rust_tenancy::migrations::TenantMigrations;
use laravel_rust_tenancy::resolvers::find_with;
use laravel_rust_tenancy::{TenancyError, TenantKey, Tenants, tenancy, tenant_migration};
use support::{
    PREFIX, Team, database_builder, database_builder_on, database_url, process_key,
    unreachable_url, url_or_unreachable, with_cleanup, with_database, with_database_name,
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

/// `tenants:list --json` with `args`: standard output must be one JSON array and nothing else.
async fn listed(app: &Application, args: &str) -> Vec<serde_json::Value> {
    let result = app.command(&format!("tenants:list --json {args}")).await;
    result.assert_successful();
    let listed: serde_json::Value = serde_json::from_str(result.output())
        .unwrap_or_else(|error| panic!("not JSON ({error}): {:?}", result.output()));
    listed.as_array().expect("a JSON array").clone()
}

async fn create_projects(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query(support::q(
        "CREATE TABLE projects (id BIGSERIAL PRIMARY KEY)",
    ))
    .statement()
    .await?;
    Ok(())
}

/// Fails for tenants whose key starts with `broken`.
async fn create_tasks(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    if tenancy::current_key().is_some_and(|key| key.starts_with("broken")) {
        return Err(laravel::Error::msg(
            "this tenant's migration fails on purpose",
        ));
    }
    tx.query(support::q("CREATE TABLE tasks (id BIGSERIAL PRIMARY KEY)"))
        .statement()
        .await?;
    Ok(())
}

/// For tenants whose key starts with `rerun`, fails until an `allow_finish` table exists.
async fn create_reports(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    if tenancy::current_key().is_some_and(|key| key.starts_with("rerun")) {
        let allowed = tx
            .query(support::q(&support::table_exists_sql("allow_finish")))
            .scalar::<i64>()
            .await?
            .unwrap_or(0)
            > 0;
        if !allowed {
            return Err(laravel::Error::msg("not allowed to finish yet"));
        }
    }
    tx.query(support::q(
        "CREATE TABLE reports (id BIGSERIAL PRIMARY KEY)",
    ))
    .statement()
    .await?;
    Ok(())
}

fn migrations() -> TenantMigrations {
    TenantMigrations::new()
        .add(
            "2026_12_01_000001_create_projects",
            tenant_migration!(create_projects),
        )
        .add(
            "2026_12_01_000002_create_tasks",
            tenant_migration!(create_tasks),
        )
        .add(
            "2026_12_01_000003_create_reports",
            tenant_migration!(create_reports),
        )
}

fn commands_app(url: &str, keys: Vec<String>) -> Application {
    database_builder(url, |_| {})
        .with_services(move |app| {
            app.instance(directory(keys));
            app.instance(migrations());
        })
        .create()
}

/// Applied tenant migrations recorded in `team`'s database, read directly, so a tenant that
/// isn't ready can be inspected.
async fn recorded(team: &Team) -> Vec<(String, i64)> {
    let connection = tenant_database(team);
    let applied = support::applied_migrations_on(&connection).await;
    connection.close().await;
    applied
}

fn tenant_database(team: &Team) -> laravel::db::AnyConnection {
    let url = support::url_or_unreachable();
    support::direct_connection(&url, &format!("{PREFIX}{}", team.0))
}

/// Partially applied tenant migrations in `team`'s database (MySQL only).
async fn partial(team: &Team) -> Vec<String> {
    let connection = tenant_database(team);
    let partial = support::partially_applied_on(&connection).await;
    connection.close().await;
    partial
}

/// Whether a request may enter `team` now.
async fn is_ready(team: &Team) -> bool {
    match tenancy::run(team, async {}).await {
        Ok(()) => true,
        Err(error) => {
            assert!(
                matches!(
                    error.downcast_ref(),
                    Some(laravel_rust_tenancy::TenancyError::TenantNotReady { .. })
                ),
                "{error}"
            );
            false
        }
    }
}

// Enumeration, without a server.

fn keys(count: usize) -> Vec<String> {
    (0..count).map(|n| format!("tenant_{n:02}")).collect()
}

fn enumeration_app() -> Application {
    commands_app(&unreachable_url(), keys(7))
}

#[laravel::test(app = enumeration_app)]
async fn walking_visits_every_tenant_once_in_order_for_any_chunk_size(_app: Application) {
    let tenants = laravel::resolve::<Tenants>().await.unwrap();
    for size in [1, 2, 3, 7, 8, 100] {
        let mut seen = Vec::new();
        let mut chunks = 0;
        let mut walk = tenants.walk(NonZeroUsize::new(size).unwrap());
        while let Some(chunk) = walk.next_chunk().await.unwrap() {
            assert!(!chunk.is_empty() && chunk.len() <= size);
            chunks += 1;
            seen.extend(chunk.into_iter().map(|tenant| tenant.key().to_string()));
        }
        assert_eq!(seen, keys(7), "chunk size {size}");
        assert_eq!(chunks, 7usize.div_ceil(size), "chunk size {size}");
    }
}

#[laravel::test(app = enumeration_app)]
async fn tenant_entries_run_as_the_applications_tenant_type(_app: Application) {
    let tenants = laravel::resolve::<Tenants>().await.unwrap();
    let entry = tenants
        .find(&TenantKey::parse("tenant_03").unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(entry.connection_name(), "tenant_tenant_03");

    entry
        .run(async {
            assert_eq!(tenancy::current::<Team>()?, Team("tenant_03".into()));
            Ok(())
        })
        .await
        .unwrap();
}

fn unordered_app() -> Application {
    database_builder(&unreachable_url(), |_| {})
        .with_services(|app| {
            app.instance(Tenants::new(
                find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) }).chunk_with(
                    |_after: Option<TenantKey>, _limit: NonZeroUsize| async {
                        Ok(vec![Team("b".into()), Team("a".into())])
                    },
                ),
            ));
        })
        .create()
}

#[laravel::test(app = unordered_app)]
async fn a_chunk_out_of_order_fails_instead_of_looping(_app: Application) {
    let tenants = laravel::resolve::<Tenants>().await.unwrap();
    let error = tenants
        .walk(NonZeroUsize::new(10).unwrap())
        .next_chunk()
        .await
        .unwrap_err();

    assert!(matches!(
        error.downcast_ref(),
        Some(TenancyError::ChunkOutOfOrder { .. })
    ));
}

fn not_enumerable_app() -> Application {
    database_builder(&unreachable_url(), |_| {})
        .with_services(|app| {
            app.instance(Tenants::new(find_with(|key: TenantKey| async move {
                Ok(Some(Team(key.into())))
            })));
            app.instance(migrations());
        })
        .create()
}

#[laravel::test(app = not_enumerable_app)]
async fn commands_fail_clearly_when_the_finder_cant_enumerate(app: Application) {
    app.command("tenants:migrate")
        .await
        .assert_failed()
        .assert_error_output_contains("implement `TenantFinder::chunk`");
}

#[laravel::test(app = enumeration_app)]
async fn drop_database_refuses_orphan_for_a_known_tenant(app: Application) {
    app.command("tenants:drop-database --tenant=tenant_01 --force --orphan")
        .await
        .assert_exit_code(1)
        .assert_error_output_contains("isn't an orphan");
}

fn central_key() -> String {
    process_key("drop_central")
}

/// A database-per-tenant app whose central connection is the prefixed database of
/// `central_key()`, with a finder that knows no tenants.
fn prefixed_central_app() -> Application {
    let url = url_or_unreachable();
    let central = with_database_name(&url, &format!("{PREFIX}{}", central_key()));
    database_builder_on(&url, &central, |_| {})
        .with_services(|app| {
            app.instance(directory(Vec::new()));
        })
        .create()
}

#[laravel::test(app = prefixed_central_app)]
async fn drop_database_never_drops_the_central_database(app: Application) {
    let Some(url) = database_url("drop_database_never_drops_the_central_database") else {
        return;
    };
    let database = format!("{PREFIX}{}", central_key());
    with_database(&url, &database, async {
        app.command(&format!(
            "tenants:drop-database --tenant={} --force --orphan",
            central_key()
        ))
        .await
        .assert_exit_code(1)
        .assert_error_output_contains("central or template");
        let manager = AnyDatabaseManager::from_config().unwrap();
        assert!(manager.exists(&database).await.unwrap());
    })
    .await;
}

#[laravel::test(app = enumeration_app)]
async fn drop_database_refuses_without_force(app: Application) {
    app.command("tenants:drop-database --tenant=tenant_01")
        .await
        .assert_exit_code(1)
        .assert_error_output_contains("without --force");
}

// tenants:migrate, tenants:migrate:status and tenants:list, against a server.

fn migrate_keys() -> Vec<String> {
    ["good_a", "broken_b", "good_c"].map(process_key).to_vec()
}

fn migrate_app() -> Application {
    commands_app(&url_or_unreachable(), migrate_keys())
}

#[laravel::test(app = migrate_app)]
async fn tenants_migrate_continues_past_a_failing_tenant_and_exits_non_zero(app: Application) {
    let Some(url) =
        database_url("tenants_migrate_continues_past_a_failing_tenant_and_exits_non_zero")
    else {
        return;
    };

    with_keys(&url, migrate_keys(), |teams| async move {
        let [good_a, broken_b, good_c] = [&teams[0], &teams[1], &teams[2]];

        let result = app.command("tenants:migrate --chunk=1").await;
        result
            .assert_exit_code(1)
            .assert_output_contains(&format!("{}: migrated", good_a.0))
            .assert_output_contains(&format!("{}: migrated", good_c.0))
            .assert_error_output_contains(&format!("{}: failed", broken_b.0))
            .assert_error_output_contains("Migrated 2 tenants, 1 failed.");

        let all = vec![
            ("2026_12_01_000001_create_projects".to_owned(), 1),
            ("2026_12_01_000002_create_tasks".to_owned(), 1),
            ("2026_12_01_000003_create_reports".to_owned(), 1),
        ];
        assert_eq!(recorded(good_a).await, all);
        assert_eq!(recorded(good_c).await, all);
        assert_eq!(recorded(broken_b).await, all[..1]);
        let mysql = support::driver() == support::TestDriver::MySql;
        // On MySQL the failed migration is reported as partially applied, never as pending.
        let broken_status = if mysql {
            assert_eq!(partial(broken_b).await, ["2026_12_01_000002_create_tasks"]);
            format!("{}: 1 pending, 1 partially applied", broken_b.0)
        } else {
            format!("{}: 2 pending", broken_b.0)
        };

        let status = app.command("tenants:migrate:status").await;
        status
            .assert_successful()
            .assert_output_contains(&broken_status)
            .assert_output_contains(&format!("{}: 0 pending", good_a.0))
            .assert_output_contains("Pending");

        let list = app.command("tenants:list").await;
        list.assert_successful();
        for team in &teams {
            list.assert_output_contains(&format!("{PREFIX}{}", team.0));
        }

        // As JSON: every tenant in key order, its database there.
        let json = listed(&app, "").await;
        let config = laravel::config();
        let tenancy = config.section::<laravel_rust_tenancy::TenancyConfig>();
        let mut sorted: Vec<&Team> = teams.iter().collect();
        sorted.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(json.len(), sorted.len());
        for (tenant, team) in json.iter().zip(sorted) {
            assert_eq!(tenant["key"], team.0.as_str());
            assert_eq!(tenant["connection"], format!("tenant_{}", team.0).as_str());
            assert_eq!(
                tenant["database"],
                support::database_name(tenancy, &team.0).as_str()
            );
            assert_eq!(tenant["database_exists"], true);
        }
        let one = listed(&app, &format!("--tenant={}", good_a.0)).await;
        assert_eq!(one.len(), 1);
        assert_eq!(one[0]["key"], good_a.0.as_str());

        app.command(&format!("tenants:migrate --tenant={}", good_a.0))
            .await
            .assert_successful()
            .assert_output_contains("nothing to migrate");
    })
    .await;
}

// tenants:create-database --migrate is safe to re-run after a partial failure.

fn rerun_key() -> String {
    process_key("rerun_x")
}

fn rerun_app() -> Application {
    commands_app(&url_or_unreachable(), vec![rerun_key()])
}

#[laravel::test(app = rerun_app)]
async fn create_then_migrate_can_be_rerun_after_a_partial_failure(app: Application) {
    let Some(url) = database_url("create_then_migrate_can_be_rerun_after_a_partial_failure") else {
        return;
    };
    let key = rerun_key();
    let team = Team(key.clone());
    let database = format!("{PREFIX}{key}");

    with_cleanup(&url, std::slice::from_ref(&key), async {
        let command = format!("tenants:create-database --tenant={key} --migrate");

        // First run: the database is created, two migrations apply, the third fails. The tenant
        // isn't ready, so requests for it are refused.
        app.command(&command)
            .await
            .assert_exit_code(1)
            .assert_error_output_contains("not allowed to finish yet");
        assert_eq!(recorded(&team).await.len(), 2);
        assert!(!is_ready(&team).await, "a half-provisioned tenant is ready");

        // Running again before the cause is fixed changes nothing and fails the same way.
        app.command(&command).await.assert_exit_code(1);
        assert_eq!(recorded(&team).await.len(), 2);

        // Fix the cause, then run again: the database is kept, and only the rest migrates. On
        // MySQL the failed migration is partially applied: the run refuses to pass it until it's
        // repaired, which ends with deleting its row.
        if support::driver() == support::TestDriver::MySql {
            assert_eq!(partial(&team).await, ["2026_12_01_000003_create_reports"]);
            app.command(&command)
                .await
                .assert_exit_code(1)
                .assert_error_output_contains("partially applied");
        }
        let connection = tenant_database(&team);
        connection
            .query("CREATE TABLE allow_finish (id INT)")
            .statement()
            .await
            .unwrap();
        if support::driver() == support::TestDriver::MySql {
            connection
                .query("DELETE FROM tenant_migrations WHERE status <> 'applied'")
                .statement()
                .await
                .unwrap();
        }
        connection.close().await;
        app.command(&command)
            .await
            .assert_successful()
            .assert_output_contains(&format!("database {database} exists"))
            .assert_output_contains("migrated 2026_12_01_000003_create_reports");
        assert_eq!(
            recorded(&team).await,
            [
                ("2026_12_01_000001_create_projects".to_owned(), 1),
                ("2026_12_01_000002_create_tasks".to_owned(), 1),
                ("2026_12_01_000003_create_reports".to_owned(), 2),
            ]
        );
        assert!(
            is_ready(&team).await,
            "a finished run leaves the tenant ready"
        );

        // And again: nothing left to do.
        app.command(&command)
            .await
            .assert_successful()
            .assert_output_contains("nothing to migrate");
    })
    .await;
}

// tenants:drop-database

fn drop_key() -> String {
    process_key("drop_x")
}

fn drop_app() -> Application {
    commands_app(&url_or_unreachable(), vec![drop_key()])
}

#[laravel::test(app = drop_app)]
async fn drop_database_drops_one_tenant_and_is_idempotent(app: Application) {
    let Some(url) = database_url("drop_database_drops_one_tenant_and_is_idempotent") else {
        return;
    };
    let key = drop_key();
    let database = format!("{PREFIX}{key}");

    with_cleanup(&url, std::slice::from_ref(&key), async {
        app.command(&format!("tenants:create-database --tenant={key}"))
            .await
            .assert_successful()
            .assert_output_contains(&format!("created database {database}"));
        // Created but not migrated: not ready yet.
        assert!(!is_ready(&Team(key.clone())).await);
        app.command(&format!("tenants:migrate --tenant={key}"))
            .await
            .assert_successful();
        assert!(is_ready(&Team(key.clone())).await);

        // Open the tenant's pool in this process, so dropping must close it first.
        tenancy::run(&Team(key.clone()), support::scalar("SELECT 'open'"))
            .await
            .unwrap();

        app.command(&format!("tenants:drop-database --tenant={key}"))
            .await
            .assert_exit_code(1);
        app.command(&format!("tenants:drop-database --tenant={key} --force"))
            .await
            .assert_successful()
            .assert_error_output_contains(&format!("dropped database {database}"));
        app.command(&format!("tenants:drop-database --tenant={key} --force"))
            .await
            .assert_successful()
            .assert_error_output_contains("doesn't exist");
        app.command("tenants:list")
            .await
            .assert_successful()
            .assert_output_contains("no");
        let json = listed(&app, &format!("--tenant={key}")).await;
        assert_eq!(json[0]["database_exists"], false);
    })
    .await;
}

// tenants:list in single-database mode: no database of a tenant's own.

fn single_list_app() -> Application {
    let keys = ["list_a", "list_b"].map(process_key).to_vec();
    database_builder(&url_or_unreachable(), |config| {
        config.mode = laravel_rust_tenancy::Mode::SingleDatabase;
    })
    .with_services(move |app| {
        app.instance(directory(keys));
    })
    .create()
}

#[laravel::test(app = single_list_app)]
async fn tenants_list_in_single_database_mode(app: Application) {
    if database_url("tenants_list_in_single_database_mode").is_none() {
        return;
    }
    let json = listed(&app, "").await;
    assert_eq!(json.len(), 2);
    for (tenant, label) in json.iter().zip(["list_a", "list_b"]) {
        assert_eq!(tenant["key"], process_key(label).as_str());
        assert!(tenant["database"].is_null(), "{tenant}");
        assert!(tenant["database_exists"].is_null(), "{tenant}");
    }
    app.command("tenants:list")
        .await
        .assert_successful()
        .assert_output_contains(&process_key("list_a"))
        .assert_output_missing("Database")
        .assert_output_missing(PREFIX);
}

fn empty_list_app() -> Application {
    database_builder(&url_or_unreachable(), |_| {})
        .with_services(|app| {
            app.instance(directory(Vec::new()));
        })
        .create()
}

/// No tenants: an empty array, still valid JSON, and the table says so.
#[laravel::test(app = empty_list_app)]
async fn tenants_list_with_no_tenants(app: Application) {
    if database_url("tenants_list_with_no_tenants").is_none() {
        return;
    }
    assert_eq!(listed(&app, "").await, Vec::<serde_json::Value>::new());
    app.command("tenants:list")
        .await
        .assert_successful()
        .assert_error_output_contains("No tenants.");
}
