//! PostgreSQL: a tenant connection, or single-database code inside a tenant's scope, doesn't
//! manage the server (0.1.0-beta.6). The template's role can create, alter and drop databases it
//! owns, set its own role's defaults and grant on its databases; none of that is bound to the
//! database a connection is in. The guard refuses those statements; the tests marked ignored
//! record, by design, what a text filter can't see.
//!
//! Only `tenancy_test_` databases are involved: central is a throwaway one per test.

#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use laravel::Application;
use laravel::config::database::ConnectionConfig;
use laravel::db::AnyConnection;
use laravel::db::sqlx::AssertSqlSafe;
use laravel::testing::MakesConsoleRequests as _;
use laravel_rust_tenancy::resolvers::find_with;
use laravel_rust_tenancy::{Mode, TenancyConfig, TenancyError, TenantKey, Tenants, tenancy};
use support::{
    PREFIX, Team, TestDriver, database_builder_on, database_url, driver, process_key,
    url_or_unreachable, with_database_name,
};

fn central_name(label: &str) -> String {
    format!("{PREFIX}{}", process_key(label))
}

fn app_on(label: &str, mode: Mode) -> Application {
    let url = url_or_unreachable();
    database_builder_on(
        &url,
        &with_database_name(&url, &central_name(label)),
        move |config| {
            config.mode = mode;
        },
    )
    .with_services(|app| {
        app.instance(Tenants::new(find_with(|key: TenantKey| async move {
            Ok(Some(Team(key.into())))
        })));
    })
    .create()
}

fn database_app() -> Application {
    app_on("pgs_db", Mode::Database)
}

fn single_app() -> Application {
    app_on("pgs_single", Mode::SingleDatabase)
}

fn do_block_app() -> Application {
    app_on("pgs_do", Mode::Database)
}

fn functions_app() -> Application {
    app_on("pgs_fn", Mode::Database)
}

fn quoted(name: &str) -> String {
    format!("\"{name}\"")
}

/// Run `sql` on the default connection inside `key`'s scope: raw (`unprepared`), or prepared.
async fn in_scope(key: &str, sql: String, prepared: bool) -> laravel::Result<()> {
    Box::pin(tenancy::run(&Team(key.to_owned()), async move {
        let connection = laravel::db::default_connection()?.outside_transaction();
        let query = connection.query(AssertSqlSafe(sql));
        if prepared {
            query.statement().await.map(|_| ())
        } else {
            query.unprepared().await.map(|_| ())
        }
    }))
    .await?
}

fn refused(result: &laravel::Result<()>) -> bool {
    result.as_ref().is_err_and(|error| {
        error
            .downcast_ref::<TenancyError>()
            .is_some_and(|error| matches!(error, TenancyError::OutsideTenantDatabase { .. }))
    })
}

async fn text(admin: &AnyConnection, sql: &str) -> String {
    admin
        .query(AssertSqlSafe(format!(
            "SELECT coalesce(({sql})::text, 'none')"
        )))
        .scalar::<String>()
        .await
        .expect("a snapshot query")
        .unwrap_or_default()
}

/// What the statements below could change: the databases, this role's defaults, and B's ACL.
async fn snapshot(admin: &AnyConnection, central: &str, b: &str) -> String {
    text(
        admin,
        &format!(
            "SELECT (SELECT string_agg(datname || '=' || coalesce(datacl::text, 'default'), ',' \
             ORDER BY datname) FROM pg_database WHERE datname IN ('{central}', '{b}')) || ' / ' || \
             coalesce((SELECT string_agg(coalesce(setdatabase::text, '*') || ':' || \
             array_to_string(setconfig, ','), ',') FROM pg_db_role_setting WHERE setrole = \
             (SELECT oid FROM pg_roles WHERE rolname = current_user) OR setdatabase IN \
             (SELECT oid FROM pg_database WHERE datname IN ('{central}', '{b}'))), 'no settings') \
             || ' / ' || (SELECT string_agg(r.rolname, ',') FROM pg_auth_members m JOIN pg_roles r \
             ON r.oid = m.roleid WHERE m.member = (SELECT oid FROM pg_roles WHERE rolname = \
             current_user))"
        ),
    )
    .await
}

/// The statements from the 0.1.0-beta.6 probe that the server allows the template's role, and
/// the server-wide forms around them, against tenant B's and the central database.
fn server_statements(central: &str, b: &str) -> Vec<String> {
    let (central, b) = (quoted(central), quoted(b));
    vec![
        format!("CREATE DATABASE {}", quoted(&format!("{PREFIX}pgs_new"))),
        format!("ALTER DATABASE {central} SET work_mem = '64kB'"),
        format!("ALTER DATABASE {b} SET work_mem = '64kB'"),
        format!(
            "ALTER DATABASE {b} RENAME TO {}",
            quoted(&format!("{PREFIX}pgs_renamed"))
        ),
        format!("DROP DATABASE {b} WITH (FORCE)"),
        format!("DROP DATABASE {central} WITH (FORCE)"),
        format!("dRoP/* hidden */DaTaBaSe {b} -- trailing\n WiTh (FoRcE)"),
        format!("SELECT 1; DROP DATABASE {b} WITH (FORCE)"),
        "ALTER ROLE CURRENT_USER SET statement_timeout = '123s'".into(),
        format!("ALTER ROLE CURRENT_USER IN DATABASE {b} SET search_path = 'x'"),
        "ALTER USER CURRENT_USER SET search_path = 'x'".into(),
        format!("CREATE ROLE {}", quoted(&format!("{PREFIX}pgs_role"))),
        "DROP ROLE pg_monitor".into(),
        "GRANT pg_read_all_data TO CURRENT_USER".into(),
        "REVOKE pg_monitor FROM CURRENT_USER".into(),
        "ALTER SYSTEM SET work_mem = '64kB'".into(),
        format!("CREATE TABLESPACE {PREFIX}pgs_space LOCATION '/tmp'"),
        "REASSIGN OWNED BY CURRENT_USER TO postgres".into(),
        "DROP OWNED BY CURRENT_USER".into(),
        format!("REVOKE CONNECT ON DATABASE {b} FROM PUBLIC"),
        format!("GRANT ALL ON DATABASE {b} TO PUBLIC"),
    ]
}

#[laravel::test(app = database_app)]
async fn a_tenant_connection_does_not_manage_the_server(app: Application) {
    if driver() != TestDriver::Postgres {
        return;
    }
    let Some(url) = database_url("a_tenant_connection_does_not_manage_the_server") else {
        return;
    };
    let central = central_name("pgs_db");
    support::with_database(&url, &central, async {
        app.command("migrate").await.assert_successful();
        let (a, b) = (process_key("pgsa"), process_key("pgsb"));
        let keys = vec![a.clone(), b.clone()];
        support::with_cleanup(&url, &keys, async {
            let tenants = laravel::resolve::<Tenants>().await.unwrap();
            for key in &keys {
                tenants.provision(&Team(key.clone())).await.unwrap();
            }
            let config = laravel::config();
            let db_b = support::database_name(config.section::<TenancyConfig>(), &b);
            let (_manager, admin) = support::admin_manager(&url);
            let admin = admin.expect("an admin connection");
            let before = snapshot(&admin, &central, &db_b).await;

            // The test role has CREATEDB (or is a superuser) and owns the throwaway central
            // database, so `tenants:doctor` warns, without failing.
            app.command("tenants:doctor")
                .await
                .assert_successful()
                .assert_error_output_contains("tenant connections on PostgreSQL log in as role")
                .assert_error_output_contains(&format!("owns the central database `{central}`"));

            for sql in server_statements(&central, &db_b) {
                for prepared in [false, true] {
                    let result = in_scope(&a, sql.clone(), prepared).await;
                    assert!(refused(&result), "{sql:?} (prepared: {prepared}): {result:?}");
                }
            }
            assert_eq!(snapshot(&admin, &central, &db_b).await, before);

            // A tenant's own work is untouched: extensions, schemas and grants on its tables.
            for sql in [
                "CREATE EXTENSION IF NOT EXISTS plpgsql",
                "CREATE SCHEMA IF NOT EXISTS pgs_reports",
                "GRANT USAGE ON SCHEMA pgs_reports TO CURRENT_USER",
                "GRANT SELECT ON ALL TABLES IN SCHEMA public TO CURRENT_USER",
                "ALTER DEFAULT PRIVILEGES IN SCHEMA pgs_reports GRANT SELECT ON TABLES TO CURRENT_USER",
                "DO $$ BEGIN PERFORM 1; END $$",
            ] {
                let result = in_scope(&a, sql.to_owned(), false).await;
                assert!(result.is_ok(), "{sql:?}: {result:?}");
            }
            admin.close().await;
        })
        .await;
    })
    .await;
}

#[laravel::test(app = single_app)]
async fn single_database_code_in_a_tenant_scope_does_not_manage_the_server(app: Application) {
    if driver() != TestDriver::Postgres {
        return;
    }
    let Some(url) =
        database_url("single_database_code_in_a_tenant_scope_does_not_manage_the_server")
    else {
        return;
    };
    let central = central_name("pgs_single");
    support::with_database(&url, &central, async {
        let _ = &app;
        let (_manager, admin) = support::admin_manager(&url);
        let admin = admin.expect("an admin connection");
        let other = format!("{PREFIX}{}", process_key("pgs_other"));
        let before = snapshot(&admin, &central, &other).await;
        for sql in server_statements(&central, &other) {
            for prepared in [false, true] {
                let result = in_scope("acme", sql.clone(), prepared).await;
                assert!(
                    refused(&result),
                    "{sql:?} (prepared: {prepared}): {result:?}"
                );
            }
        }
        assert_eq!(snapshot(&admin, &central, &other).await, before);

        // Central code isn't checked: the same statement runs outside a tenant's scope.
        let central_grant = format!("GRANT CONNECT ON DATABASE {} TO PUBLIC", quoted(&central));
        laravel::db::default_connection()
            .unwrap()
            .query(AssertSqlSafe(central_grant))
            .unprepared()
            .await
            .expect("central code may manage what its role may");
        admin.close().await;
    })
    .await;
}

/// Run `body` with tenants A and B provisioned on a throwaway central database: `body` gets A's
/// key, B's database name and an admin connection.
async fn with_two_tenants<F, Fut>(app: &Application, label: &str, body: F)
where
    F: FnOnce(String, String, AnyConnection) -> Fut,
    Fut: Future<Output = ()>,
{
    let Some(url) = database_url(label) else {
        return;
    };
    let central = central_name(label);
    support::with_database(&url, &central, async {
        app.command("migrate").await.assert_successful();
        let (a, b) = (
            process_key(&format!("{label}a")),
            process_key(&format!("{label}b")),
        );
        let keys = vec![a.clone(), b.clone()];
        support::with_cleanup(&url, &keys, async {
            let tenants = laravel::resolve::<Tenants>().await.unwrap();
            for key in &keys {
                tenants.provision(&Team(key.clone())).await.unwrap();
            }
            let config = laravel::config();
            let db_b = support::database_name(config.section::<TenancyConfig>(), &b);
            let (_manager, admin) = support::admin_manager(&url);
            body(a, db_b, admin.expect("an admin connection")).await;
        })
        .await;
    })
    .await;
}

async fn settings_of(admin: &AnyConnection, database: &str) -> String {
    text(
        admin,
        &format!(
            "SELECT string_agg(array_to_string(setconfig, ','), ',') FROM pg_db_role_setting \
             WHERE setdatabase = (SELECT oid FROM pg_database WHERE datname = '{database}')"
        ),
    )
    .await
}

/// Known limit: a `DO` block's body is dollar-quoted and run by the server, so the guard never
/// reads it, and `DO` isn't refused on PostgreSQL because tenant migrations use it. This records
/// that a server-wide statement inside one still runs. It passes while the limit stands.
#[laravel::test(app = do_block_app)]
#[ignore = "by design: records a known limit (a DO block runs SQL the guard can't read); the fix is a runtime role that owns no other database"]
async fn known_limit_a_do_block_runs_server_statements_unseen(app: Application) {
    if driver() != TestDriver::Postgres {
        return;
    }
    with_two_tenants(&app, "pgs_do", |a, db_b, admin| async move {
        let sql = format!(
            "DO $$ BEGIN EXECUTE format('ALTER DATABASE %I SET work_mem = %L', '{db_b}', '64kB'); END $$"
        );
        in_scope(&a, sql, false).await.expect("the DO block runs");
        assert_eq!(settings_of(&admin, &db_b).await, "work_mem=64kB");

        // Renaming another tenant's database, after ending its sessions: a database served
        // under another tenant's name, unless the tenant stores its database identity.
        let renamed = format!("{db_b}_r");
        let sql = format!(
            "DO $$ BEGIN PERFORM pg_terminate_backend(pid) FROM pg_stat_activity \
             WHERE datname = '{db_b}' AND pid <> pg_backend_pid(); \
             EXECUTE format('ALTER DATABASE %I RENAME TO %I', '{db_b}', '{renamed}'); END $$"
        );
        let result = in_scope(&a, sql, false).await;
        let exists = text(
            &admin,
            &format!("SELECT count(*) FROM pg_database WHERE datname = '{renamed}'"),
        )
        .await;
        if exists == "1" {
            admin
                .query(AssertSqlSafe(format!(
                    "ALTER DATABASE {} RENAME TO {}",
                    quoted(&renamed),
                    quoted(&db_b)
                )))
                .unprepared()
                .await
                .expect("renaming B back");
        }
        result.expect("the DO block renames B");
        assert_eq!(exists, "1");
        admin.close().await;
    })
    .await;
}

/// Known limit: functions act on the server without any statement the guard reads. A function a
/// tenant creates may `EXECUTE` server-wide SQL, and `pg_terminate_backend` ends another
/// database's sessions when the role is the same. This records both. It passes while the limit
/// stands.
#[laravel::test(app = functions_app)]
#[ignore = "by design: records a known limit (functions act on the server unseen); the fix is a runtime role per tenant"]
async fn known_limit_functions_act_on_the_server_unseen(app: Application) {
    if driver() != TestDriver::Postgres {
        return;
    }
    let url = database_url("known_limit_functions").unwrap_or_default();
    with_two_tenants(&app, "pgs_fn", |a, db_b, admin| async move {
        let function = format!(
            "CREATE FUNCTION pgs_reach() RETURNS void LANGUAGE plpgsql AS $$ BEGIN \
             EXECUTE format('ALTER DATABASE %I SET work_mem = %L', '{db_b}', '64kB'); END $$"
        );
        in_scope(&a, function, false)
            .await
            .expect("creating the function");
        in_scope(&a, "SELECT pgs_reach()".into(), false)
            .await
            .expect("calling it");
        assert_eq!(settings_of(&admin, &db_b).await, "work_mem=64kB");

        // A session in tenant B, ended from tenant A's scope.
        let b_session = laravel::db::manager()
            .connect(ConnectionConfig::new(with_database_name(&url, &db_b)))
            .expect("a connection to B");
        b_session
            .query(AssertSqlSafe("SELECT 1".to_owned()))
            .unprepared()
            .await
            .expect("B's session starts");
        let sql = format!(
            // `FILTER` runs after `WHERE`: in a `WHERE … AND pg_terminate_backend(pid)` the
            // planner may call it on every row first.
            "SELECT count(*) FILTER (WHERE pg_terminate_backend(pid)) FROM pg_stat_activity \
             WHERE datname = '{db_b}' AND pid <> pg_backend_pid()"
        );
        let ended = Box::pin(tenancy::run(&Team(a.clone()), async move {
            laravel::db::default_connection()?
                .outside_transaction()
                .query(AssertSqlSafe(sql))
                .scalar::<i64>()
                .await
        }))
        .await
        .and_then(|result| result)
        .expect("ending B's sessions");
        assert!(
            ended.unwrap_or(0) >= 1,
            "B's sessions were ended: {ended:?}"
        );
        b_session.close().await;
        admin.close().await;
    })
    .await;
}
