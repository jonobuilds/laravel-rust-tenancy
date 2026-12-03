//! Single-database mode, inside a tenant's scope, refuses what database-per-tenant mode refuses
//! on a tenant connection for reaching or managing other databases (0.1.0-beta.6): on MySQL
//! `USE` and database statements, on SQLite `ATTACH`, `DETACH` and `VACUUM INTO`. PostgreSQL's
//! server-wide statements are in `postgres_server_statements.rs`. Central code isn't checked.
//!
//! Only `tenancy_test_` databases (on SQLite, files in the test directory) are involved.

#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use laravel::Application;
use laravel::db::sqlx::AssertSqlSafe;
use laravel_rust_tenancy::resolvers::find_with;
use laravel_rust_tenancy::{Mode, TenancyError, TenantKey, Tenants, tenancy};
use support::{
    PREFIX, Team, TestDriver, database_builder_on, database_url, driver, process_key,
    url_or_unreachable, with_database_name,
};

fn central_name() -> String {
    format!("{PREFIX}{}", process_key("sdo_central"))
}

fn single_app() -> Application {
    let url = url_or_unreachable();
    database_builder_on(&url, &with_database_name(&url, &central_name()), |config| {
        config.mode = Mode::SingleDatabase;
    })
    .with_services(|app| {
        app.instance(Tenants::new(find_with(|key: TenantKey| async move {
            Ok(Some(Team(key.into())))
        })));
    })
    .create()
}

async fn run(sql: String) -> laravel::Result<()> {
    laravel::db::default_connection()?
        .outside_transaction()
        .query(AssertSqlSafe(sql))
        .unprepared()
        .await
        .map(|_| ())
}

async fn in_scope(sql: String) -> laravel::Result<()> {
    Box::pin(tenancy::run(&Team("acme".into()), run(sql))).await?
}

fn refused(result: &laravel::Result<()>) -> bool {
    result.as_ref().is_err_and(|error| {
        error
            .downcast_ref::<TenancyError>()
            .is_some_and(|error| matches!(error, TenancyError::OutsideTenantDatabase { .. }))
    })
}

/// Refused by the single-database write guard, which refuses a statement it can't read inside
/// a tenant scope. SQLite reads `VACUUM INTO '…'`'s string as a name, so this guard already
/// refused it before 0.1.0-beta.6.
fn refused_as_unreadable(result: &laravel::Result<()>) -> bool {
    result.as_ref().is_err_and(|error| {
        error
            .downcast_ref::<TenancyError>()
            .is_some_and(|error| matches!(error, TenancyError::UncheckedTenantWrite { .. }))
    })
}

async fn text(sql: &str) -> String {
    laravel::db::default_connection()
        .unwrap()
        .query(AssertSqlSafe(sql.to_owned()))
        .scalar::<String>()
        .await
        .expect("a snapshot query")
        .unwrap_or_default()
}

#[laravel::test(app = single_app)]
async fn mysql_single_database_scope_refuses_database_statements(app: Application) {
    if driver() != TestDriver::MySql {
        return;
    }
    let Some(url) = database_url("mysql_single_database_scope_refuses_database_statements") else {
        return;
    };
    let central = central_name();
    support::with_database(&url, &central, async {
        let _ = &app;
        let other = format!("{PREFIX}{}", process_key("sdo_other"));
        let snapshot = format!(
            "SELECT CONCAT(COALESCE(GROUP_CONCAT(CONCAT(SCHEMA_NAME, ':', DEFAULT_COLLATION_NAME) \
             ORDER BY SCHEMA_NAME), 'none'), ' / ', DATABASE()) FROM information_schema.SCHEMATA \
             WHERE SCHEMA_NAME IN ('{central}', '{other}')"
        );
        let before = text(&snapshot).await;
        for sql in [
            format!("CREATE DATABASE `{other}`"),
            format!("CREATE SCHEMA `{other}`"),
            format!("DROP DATABASE `{central}`"),
            format!("DROP SCHEMA IF EXISTS `{central}`"),
            format!("ALTER DATABASE `{central}` COLLATE utf8mb4_bin"),
            format!("dRoP/* x */DaTaBaSe `{central}`"),
            format!("SELECT 1; DROP DATABASE `{central}`"),
            format!("USE `{other}`"),
        ] {
            let result = in_scope(sql.clone()).await;
            assert!(refused(&result), "{sql:?}: {result:?}");
        }
        assert_eq!(text(&snapshot).await, before);

        // Central code isn't checked: a no-op database statement runs outside a scope.
        let collation = text(&format!(
            "SELECT DEFAULT_COLLATION_NAME FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = '{central}'"
        ))
        .await;
        run(format!("ALTER DATABASE `{central}` COLLATE {collation}"))
            .await
            .expect("central code may manage what its user may");
    })
    .await;
}

#[laravel::test(app = single_app)]
async fn sqlite_single_database_scope_refuses_other_files(app: Application) {
    if driver() != TestDriver::Sqlite {
        return;
    }
    let Some(url) = database_url("sqlite_single_database_scope_refuses_other_files") else {
        return;
    };
    let central = central_name();
    support::with_database(&url, &central, async {
        let _ = &app;
        let dir = support::sqlite_dir();
        let attached = dir.join(format!("{PREFIX}{}.sqlite", process_key("sdo_attached")));
        let copy = dir.join(format!("{PREFIX}{}.sqlite", process_key("sdo_copy")));
        let (attached, copy) = (attached.display(), copy.display());
        let databases = "SELECT group_concat(name, ',') FROM pragma_database_list";
        let before = text(databases).await;
        for sql in [
            format!("ATTACH DATABASE '{attached}' AS other"),
            format!("attach '{attached}' as other"),
            "DETACH other".to_owned(),
            format!("SELECT 1; ATTACH '{attached}' AS other"),
        ] {
            let result = in_scope(sql.clone()).await;
            assert!(refused(&result), "{sql:?}: {result:?}");
        }
        for sql in [
            format!("VACUUM INTO '{copy}'"),
            format!("VACUUM main INTO '{copy}'"),
        ] {
            let result = in_scope(sql.clone()).await;
            assert!(refused_as_unreadable(&result), "{sql:?}: {result:?}");
        }
        assert_eq!(text(databases).await, before);
        assert!(
            !std::path::Path::new(&copy.to_string()).exists(),
            "VACUUM INTO wrote a copy"
        );
        assert!(
            !std::path::Path::new(&attached.to_string()).exists(),
            "ATTACH made a file"
        );
    })
    .await;
}
