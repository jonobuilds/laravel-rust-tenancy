//! The three follow-ups agreed after the independent check of review 7's fixes, one test each
//! (two for the first, which has two paths):
//!
//! 1. `TEMPORARY` is revoked on every path: after a failed migration run, and before a tenant is
//!    refused for an unpinned `SECURITY DEFINER` routine, as after a successful one.
//! 2. `EXECUTE` is taken from `PUBLIC` on every routine the admin account owns whose access list
//!    is unset (the implicit `PUBLIC` grant), wherever it lives: here one a superuser made in a
//!    schema of its own and handed to the admin with `ALTER FUNCTION … OWNER TO`.
//! 3. A routine that loses its pin loses the tenant's `EXECUTE` at the next `tenants:migrate`,
//!    even with no migration pending.
//!
//! They need what `tests/review7.rs` needs (`TENANCY_TEST_ROLES_URL`: PostgreSQL 16+, a test
//! role with `CREATEDB` and `CREATEROLE` that isn't a superuser, and a `pg_hba.conf` that asks
//! the package's roles for a password). The second also needs a superuser on that server,
//! `TENANCY_TEST_POSTGRES_SUPERUSER_URL`, and is skipped without one. Only `tenancy_test_`
//! databases, `tenancy_test_u…` roles and, for the second, a schema inside a tenant database
//! are made.

#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use std::io::Write as _;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use laravel::Application;
use laravel::db::sqlx::AssertSqlSafe;
use laravel::db::sqlx::PgConnection;
use laravel::testing::MakesConsoleRequests as _;
use laravel_rust_tenancy::migrations::TenantMigrations;
use laravel_rust_tenancy::resolvers::find_with;
use laravel_rust_tenancy::{TenancyConfig, TenantKey, Tenants, tenant_migration};
use support::{
    PREFIX, Team, TestDriver, database_builder_on, driver, process_key, with_database_name,
};

const ROLES_VAR: &str = "TENANCY_TEST_ROLES_URL";
const SUPERUSER_VAR: &str = "TENANCY_TEST_POSTGRES_SUPERUSER_URL";
const ROLE_PREFIX: &str = "tenancy_test_u";

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// What the phase-dependent migrations do: 0 nothing, 1 their later behaviour.
static PHASE: AtomicU8 = AtomicU8::new(0);

fn var(name: &str, test: &str) -> Option<String> {
    if driver() != TestDriver::Postgres {
        return None;
    }
    match std::env::var(name) {
        Ok(url) if !url.is_empty() => Some(url),
        _ => {
            let _ = writeln!(std::io::stderr(), "SKIPPED {test}: set {name}");
            None
        }
    }
}

fn central_for(label: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("f8_{label}")))
}

async fn run_all(tx: &mut laravel::db::AnyTransaction<'_>, sqls: &[&str]) -> laravel::Result<()> {
    for sql in sqls {
        tx.query(support::q(sql)).statement().await?;
    }
    Ok(())
}

/// A pinned `SECURITY DEFINER` routine, which the tenant may execute.
async fn pinned_notes(tx: &mut laravel::db::AnyTransaction<'_>) -> laravel::Result<()> {
    run_all(
        tx,
        &[
            "CREATE TABLE notes (id BIGINT PRIMARY KEY, body TEXT NOT NULL)",
            "CREATE SEQUENCE note_numbers",
            "CREATE FUNCTION add_note(b text) RETURNS void LANGUAGE plpgsql SECURITY DEFINER \
             SET search_path = public, pg_temp AS \
             $f$ BEGIN INSERT INTO notes (id, body) VALUES (nextval('note_numbers'), b); END $f$",
        ],
    )
    .await
}

/// In phase 1, an unpinned `SECURITY DEFINER` routine; otherwise nothing.
async fn later_unpinned(tx: &mut laravel::db::AnyTransaction<'_>) -> laravel::Result<()> {
    if PHASE.load(Ordering::SeqCst) == 0 {
        return Ok(());
    }
    run_all(
        tx,
        &[
            "CREATE TABLE counters (n INT)",
            "CREATE FUNCTION bump() RETURNS void LANGUAGE plpgsql SECURITY DEFINER AS \
             $f$ BEGIN INSERT INTO counters VALUES (1); END $f$",
        ],
    )
    .await
}

/// In phase 1, fails; otherwise nothing.
async fn later_failing(tx: &mut laravel::db::AnyTransaction<'_>) -> laravel::Result<()> {
    if PHASE.load(Ordering::SeqCst) == 0 {
        return Ok(());
    }
    tx.query(support::q("SELECT * FROM no_such_table"))
        .statement()
        .await?;
    Ok(())
}

fn roles_app(label: &'static str, set: &'static str) -> Application {
    let url = std::env::var(ROLES_VAR)
        .ok()
        .filter(|url| !url.is_empty() && driver() == TestDriver::Postgres);
    let on = url.is_some();
    let url = url.unwrap_or_else(support::unreachable_url);
    database_builder_on(
        &url,
        &with_database_name(&url, &central_for(label)),
        move |config: &mut TenancyConfig| {
            config.tenant_database_users = on;
            config.mysql_tenant_user_prefix = ROLE_PREFIX.into();
            config.migration_lock_timeout = Duration::from_secs(10);
        },
    )
    .replace_env(laravel::config::Env::from_iter([
        ("APP_ENV", "testing"),
        (
            "APP_KEY",
            "base64:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=",
        ),
    ]))
    .with_migrations(laravel_rust_tenancy::mysql_users::migrations())
    .with_services(move |app| {
        app.instance(Tenants::new(find_with(|key: TenantKey| async move {
            Ok(Some(Team(key.into())))
        })));
        let migrations =
            TenantMigrations::new().add("2026_12_04_000001_notes", tenant_migration!(pinned_notes));
        let migrations = match set {
            "failrun" => migrations
                .add("2026_12_04_000002_later", tenant_migration!(later_unpinned))
                .add("2026_12_04_000003_broken", tenant_migration!(later_failing)),
            "refused" => {
                migrations.add("2026_12_04_000002_later", tenant_migration!(later_unpinned))
            }
            _ => migrations,
        };
        app.instance(migrations);
    })
    .create()
}

async fn tenants() -> laravel::container::Inject<Tenants> {
    laravel::resolve::<Tenants>().await.unwrap()
}

async fn central_text(sql: String) -> String {
    laravel::db::connection(support::CENTRAL)
        .unwrap()
        .query(AssertSqlSafe(sql))
        .scalar::<String>()
        .await
        .unwrap()
        .unwrap_or_default()
}

async fn stored_login(key: &str) -> String {
    central_text(format!(
        "SELECT username FROM tenant_database_users WHERE tenant_key = '{key}'"
    ))
    .await
}

async fn stored_password(key: &str) -> String {
    let encrypted = central_text(format!(
        "SELECT password FROM tenant_database_users WHERE tenant_key = '{key}'"
    ))
    .await;
    laravel::crypt::decrypt_string(&encrypted).unwrap()
}

/// A native connection to `database`, as `url`'s user or as `role`.
async fn connect(url: &str, database: &str, login: Option<(&str, &str)>) -> PgConnection {
    use laravel::db::sqlx::Connection as _;
    let mut parsed = url::Url::parse(&with_database_name(url, database)).unwrap();
    if let Some((role, password)) = login {
        parsed.set_username(role).unwrap();
        parsed.set_password(Some(password)).unwrap();
    }
    PgConnection::connect(parsed.as_str()).await.unwrap()
}

async fn raw(connection: &mut PgConnection, sql: &str) -> Result<(), String> {
    laravel::db::sqlx::raw_sql(AssertSqlSafe(sql.to_owned()))
        .execute(connection)
        .await
        .map(drop)
        .map_err(|error| error.to_string())
}

async fn raw_text(connection: &mut PgConnection, sql: &str) -> String {
    use laravel::db::sqlx::Row as _;
    laravel::db::sqlx::query(AssertSqlSafe(sql.to_owned()))
        .persistent(false)
        .fetch_one(connection)
        .await
        .and_then(|row| row.try_get::<String, _>(0))
        .unwrap_or_else(|error| format!("ERROR: {error}"))
}

async fn close(connection: PgConnection) {
    let _ = laravel::db::sqlx::Connection::close(connection).await;
}

/// As the admin account (the test role), in `key`'s database.
async fn admin_text(url: &str, key: &str, sql: &str) -> String {
    let mut admin = connect(url, &format!("{PREFIX}{key}"), None).await;
    let out = raw_text(&mut admin, sql).await;
    close(admin).await;
    out
}

async fn admin_run(url: &str, key: &str, sql: &str) {
    let mut admin = connect(url, &format!("{PREFIX}{key}"), None).await;
    raw(&mut admin, sql).await.unwrap();
    close(admin).await;
}

/// Provision `keys`, run `body`, deprovision them and drop what's left, whatever `body` did.
async fn with_tenants<Fut: Future<Output = ()>>(
    url: String,
    label: &'static str,
    app: &Application,
    keys: Vec<String>,
    body: impl FnOnce(String) -> Fut,
) {
    let _serial = SERIAL.lock().await;
    PHASE.store(0, Ordering::SeqCst);
    let central = central_for(label);
    support::with_database(&url, &central, async {
        app.command("migrate").await.assert_successful();
        support::with_cleanup(&url, &keys, async {
            for key in &keys {
                tenants().await.provision(&Team(key.clone())).await.unwrap();
            }
            let outcome = {
                use futures_util::FutureExt as _;
                std::panic::AssertUnwindSafe(Box::pin(body(url.clone())))
                    .catch_unwind()
                    .await
            };
            PHASE.store(0, Ordering::SeqCst);
            for key in &keys {
                let _ = tenants().await.deprovision(&Team(key.clone())).await;
            }
            if let Err(panic) = outcome {
                std::panic::resume_unwind(panic);
            }
        })
        .await;
    })
    .await;
}

/// Forget `migration` in `key`'s database, so it's pending again.
async fn forget_migration(url: &str, key: &str, migration: &str) {
    admin_run(
        url,
        key,
        &format!("DELETE FROM tenant_migrations WHERE migration LIKE '%{migration}'"),
    )
    .await;
}

/// Give `key`'s group role and its stored login role `TEMPORARY` on its database by hand.
async fn grant_temporary_by_hand(url: &str, key: &str) {
    let login = stored_login(key).await;
    let group = login
        .trim_end_matches("_1")
        .trim_end_matches("_2")
        .to_owned();
    admin_run(
        url,
        key,
        &format!("GRANT TEMPORARY ON DATABASE \"{PREFIX}{key}\" TO \"{group}\", \"{login}\""),
    )
    .await;
}

/// Whether `key`'s group role or its stored login role holds `TEMPORARY` on its database, as
/// `group|login`.
async fn temporary(url: &str, key: &str) -> String {
    let login = stored_login(key).await;
    let group = login
        .trim_end_matches("_1")
        .trim_end_matches("_2")
        .to_owned();
    admin_text(
        url,
        key,
        &format!(
            "SELECT has_database_privilege('{group}', current_database(), 'TEMPORARY')::text \
             || '|' || has_database_privilege('{login}', current_database(), 'TEMPORARY')::text"
        ),
    )
    .await
}

/// Whether `key`'s stored login role may execute `routine`.
async fn executable(url: &str, key: &str, routine: &str) -> String {
    let login = stored_login(key).await;
    admin_text(
        url,
        key,
        &format!("SELECT has_function_privilege('{login}', '{routine}', 'EXECUTE')::text"),
    )
    .await
}

/// Run `tenants:migrate` for `key`: its exit code and everything it said.
async fn migrate(app: &Application, key: &str) -> (u8, String) {
    let ran = app
        .command(&format!("tenants:migrate --tenant={key}"))
        .await;
    (
        ran.exit_code(),
        format!("{}{}", ran.output(), ran.error_output()),
    )
}

// 1. TEMPORARY on every path -------------------------------------------------------------------

fn failrun_app() -> Application {
    roles_app("failrun", "failrun")
}

/// A migration run that fails revokes `TEMPORARY` as a successful one does.
#[laravel::test(app = failrun_app)]
async fn a_failed_migration_run_revokes_temporary(app: Application) {
    let Some(url) = var(ROLES_VAR, "a_failed_migration_run_revokes_temporary") else {
        return;
    };
    let app = &app;
    let a = process_key("f8t1");
    with_tenants(url, "failrun", app, vec![a.clone()], |url| async move {
        forget_migration(&url, &a, "later").await;
        forget_migration(&url, &a, "broken").await;
        grant_temporary_by_hand(&url, &a).await;
        assert_eq!(temporary(&url, &a).await, "true|true");
        PHASE.store(1, Ordering::SeqCst);
        let (code, said) = migrate(app, &a).await;
        PHASE.store(0, Ordering::SeqCst);
        assert_ne!(code, 0, "the broken migration failed the run: {said}");
        assert!(said.contains("no_such_table"), "{said}");
        assert_eq!(
            temporary(&url, &a).await,
            "false|false",
            "TEMPORARY survived a failed run: {said}"
        );
    })
    .await;
}

fn refused_app() -> Application {
    roles_app("refused", "refused")
}

/// A tenant refused for an unpinned `SECURITY DEFINER` routine loses `TEMPORARY` first.
#[laravel::test(app = refused_app)]
async fn a_tenant_refused_for_an_unpinned_definer_loses_temporary(app: Application) {
    let Some(url) = var(
        ROLES_VAR,
        "a_tenant_refused_for_an_unpinned_definer_loses_temporary",
    ) else {
        return;
    };
    let app = &app;
    let a = process_key("f8t2");
    with_tenants(url, "refused", app, vec![a.clone()], |url| async move {
        forget_migration(&url, &a, "later").await;
        grant_temporary_by_hand(&url, &a).await;
        assert_eq!(temporary(&url, &a).await, "true|true");
        PHASE.store(1, Ordering::SeqCst);
        let (code, said) = migrate(app, &a).await;
        PHASE.store(0, Ordering::SeqCst);
        assert_ne!(code, 0, "the unpinned routine refused the tenant: {said}");
        assert!(said.contains("bump()"), "{said}");
        assert_eq!(
            temporary(&url, &a).await,
            "false|false",
            "TEMPORARY survived the refusal: {said}"
        );
        assert_eq!(executable(&url, &a, "bump()").await, "false");
    })
    .await;
}

// 2. Routines whose access list is unset --------------------------------------------------------

fn plain_app() -> Application {
    roles_app("plain", "plain")
}

/// A routine a superuser made in a schema of its own, then handed to the admin account, keeps
/// the implicit `PUBLIC` grant (its access list is unset). The next sweep takes it away.
#[laravel::test(app = plain_app)]
async fn a_routine_handed_to_the_admin_loses_the_implicit_public_grant(app: Application) {
    const TEST: &str = "a_routine_handed_to_the_admin_loses_the_implicit_public_grant";
    let Some(url) = var(ROLES_VAR, TEST) else {
        return;
    };
    let Some(superuser) = var(SUPERUSER_VAR, TEST) else {
        return;
    };
    let app = &app;
    let a = process_key("f8h");
    with_tenants(url, "plain", app, vec![a.clone()], |url| async move {
        let admin = admin_text(&url, &a, "SELECT current_user::text").await;
        let database = format!("{PREFIX}{a}");
        let mut root = connect(&superuser, &database, None).await;
        raw(
            &mut root,
            &format!(
                "CREATE SCHEMA handed; GRANT USAGE ON SCHEMA handed TO PUBLIC; \
                 CREATE FUNCTION handed.answer() RETURNS int LANGUAGE sql AS 'SELECT 42'; \
                 ALTER FUNCTION handed.answer() OWNER TO \"{admin}\""
            ),
        )
        .await
        .unwrap();
        let before = admin_text(
            &url,
            &a,
            "SELECT coalesce(proacl::text, 'NULL') || '|' || \
             has_function_privilege('public', 'handed.answer()', 'EXECUTE')::text \
             FROM pg_proc WHERE oid = 'handed.answer()'::regprocedure",
        )
        .await;
        assert_eq!(before, "NULL|true", "the set-up gave the implicit grant");
        let login = stored_login(&a).await;
        let password = stored_password(&a).await;
        let mut tenant = connect(&url, &database, Some((&login, &password))).await;
        let called = raw_text(&mut tenant, "SELECT handed.answer()::text").await;
        close(tenant).await;
        assert_eq!(called, "42", "the tenant could call it before the sweep");

        let (code, said) = migrate(app, &a).await;
        let public = admin_text(
            &url,
            &a,
            "SELECT has_function_privilege('public', 'handed.answer()', 'EXECUTE')::text",
        )
        .await;
        let mut tenant = connect(&url, &database, Some((&login, &password))).await;
        let called = raw_text(&mut tenant, "SELECT handed.answer()::text").await;
        close(tenant).await;
        raw(&mut root, "DROP SCHEMA handed CASCADE").await.unwrap();
        close(root).await;
        assert_eq!(code, 0, "{said}");
        assert_eq!(public, "false", "PUBLIC keeps EXECUTE: {said}");
        assert!(called.contains("permission denied"), "{called}");
    })
    .await;
}

// 3. A routine that loses its pin ---------------------------------------------------------------

/// With nothing pending, `tenants:migrate` still runs the check: a routine whose pin was
/// removed by hand loses the tenant's `EXECUTE`, and the run fails naming it.
#[laravel::test(app = plain_app)]
async fn a_routine_that_loses_its_pin_loses_the_tenants_grant_with_nothing_pending(
    app: Application,
) {
    let Some(url) = var(
        ROLES_VAR,
        "a_routine_that_loses_its_pin_loses_the_tenants_grant_with_nothing_pending",
    ) else {
        return;
    };
    let app = &app;
    let a = process_key("f8p");
    with_tenants(url, "plain", app, vec![a.clone()], |url| async move {
        assert_eq!(executable(&url, &a, "add_note(text)").await, "true");
        admin_run(&url, &a, "ALTER FUNCTION add_note(text) RESET search_path").await;
        let (code, said) = migrate(app, &a).await;
        let _ = writeln!(std::io::stderr(), "migrate exit {code}: {said}");
        assert!(
            said.contains("nothing to migrate") || said.contains("add_note(text)"),
            "{said}"
        );
        assert_ne!(code, 0, "the unpinned routine failed the check: {said}");
        assert!(said.contains("add_note(text)"), "{said}");
        assert_eq!(
            executable(&url, &a, "add_note(text)").await,
            "false",
            "the tenant kept EXECUTE on a routine that lost its pin: {said}"
        );
    })
    .await;
}
