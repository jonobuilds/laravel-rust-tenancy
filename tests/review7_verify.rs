//! Verification of REVIEW-7's fixes (REVIEW-7-VERIFY.md): one test per new finding, `V7-n`.
//!
//! Each asserts the safe behaviour. V7-1, V7-2, V7-3, V7-4, V7-7 and V7-8 are fixed and run;
//! V7-1 and V7-2 also run with `TEMPORARY` granted by hand, so the layers after the first are
//! shown to hold on their own. V7-5, V7-6 and the expired-password case are documented in known
//! limits and stay `#[ignore]`d. The PostgreSQL tests need what `tests/review7.rs` needs (a
//! PostgreSQL 16+ server at `TENANCY_TEST_ROLES_URL` whose test role has `CREATEDB` and
//! `CREATEROLE`, is not a superuser, and whose `pg_hba.conf` asks the package's roles for a
//! password):
//!
//! ```text
//! TENANCY_TEST_DATABASE_URL=… TENANCY_TEST_ROLES_URL=… cargo test --all-features --test review7_verify -- --include-ignored --test-threads=1
//! ```
//!
//! Only `tenancy_test_` databases and `tenancy_test_u…` roles are made.

#![allow(
    clippy::unused_async,
    clippy::large_futures,
    clippy::too_many_lines,
    missing_docs
)]

mod support;

use std::io::Write as _;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::Duration;

use laravel::Application;
use laravel::db::sqlx::AssertSqlSafe;
use laravel::db::sqlx::PgConnection;
use laravel::testing::MakesConsoleRequests as _;
use laravel_rust_tenancy::migrations::TenantMigrations;
use laravel_rust_tenancy::resolvers::find_with;
use laravel_rust_tenancy::{TenancyConfig, TenantKey, Tenants, tenancy, tenant_migration};
use support::{
    PREFIX, Team, TestDriver, database_builder_on, driver, process_key, with_database_name,
};

const ROLES_VAR: &str = "TENANCY_TEST_ROLES_URL";
const ROLE_PREFIX: &str = "tenancy_test_u";

/// One at a time: several look at the whole server, and `PHASE` is shared.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// What the phase-dependent migrations do: 0 nothing, 1 their later behaviour.
static PHASE: AtomicU8 = AtomicU8::new(0);
/// Set by `slow_migration` when another session was inside it at the same time.
static OVERLAPPED: AtomicBool = AtomicBool::new(false);

fn roles_url(test: &str) -> Option<String> {
    if driver() != TestDriver::Postgres {
        return None;
    }
    match std::env::var(ROLES_VAR) {
        Ok(url) if !url.is_empty() => Some(url),
        _ => {
            let _ = writeln!(std::io::stderr(), "SKIPPED {test}: set {ROLES_VAR}");
            None
        }
    }
}

fn central_for(label: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("v7_{label}")))
}

async fn run_all(tx: &mut laravel::db::AnyTransaction<'_>, sqls: &[&str]) -> laravel::Result<()> {
    for sql in sqls {
        tx.query(support::q(sql)).statement().await?;
    }
    Ok(())
}

/// In phase 1, a `SECURITY DEFINER` function whose every table is schema-qualified, with its
/// search path written as one quoted string, a common way to write it: the server reads it as
/// one schema named `public, pg_temp`, so `pg_temp` is searched first. Otherwise nothing.
async fn quoted_definer(tx: &mut laravel::db::AnyTransaction<'_>) -> laravel::Result<()> {
    if PHASE.load(Ordering::SeqCst) == 0 {
        return Ok(());
    }
    run_all(
        tx,
        &[
            "CREATE TABLE audit (id BIGSERIAL PRIMARY KEY, body TEXT NOT NULL)",
            "CREATE FUNCTION log_it(b text) RETURNS void LANGUAGE plpgsql SECURITY DEFINER \
         SET search_path = 'public, pg_temp' AS \
         $f$ DECLARE v text := b; BEGIN INSERT INTO public.audit (body) VALUES (v); END $f$",
        ],
    )
    .await
}

/// A pinned base, as `tests/review7.rs` has it.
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

/// REVIEW-7's own migration, unpinned.
async fn unpinned_notes(tx: &mut laravel::db::AnyTransaction<'_>) -> laravel::Result<()> {
    run_all(
        tx,
        &[
            "CREATE TABLE notes (id BIGINT PRIMARY KEY, body TEXT NOT NULL)",
            "CREATE SEQUENCE note_numbers",
            "CREATE FUNCTION add_note(b text) RETURNS void LANGUAGE plpgsql SECURITY DEFINER AS \
         $f$ BEGIN INSERT INTO notes (id, body) VALUES (nextval('note_numbers'), b); END $f$",
        ],
    )
    .await
}

/// In phase 1, an unpinned `SECURITY DEFINER` function; otherwise nothing.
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

/// In phase 1, fails, as a migration with a mistake does; otherwise nothing.
async fn later_failing(tx: &mut laravel::db::AnyTransaction<'_>) -> laravel::Result<()> {
    if PHASE.load(Ordering::SeqCst) == 0 {
        return Ok(());
    }
    tx.query(support::q("SELECT * FROM no_such_table"))
        .statement()
        .await?;
    Ok(())
}

/// In phase 1, takes three seconds, and notes whether another session was in it meanwhile.
async fn slow_migration(tx: &mut laravel::db::AnyTransaction<'_>) -> laravel::Result<()> {
    if PHASE.load(Ordering::SeqCst) == 0 {
        return Ok(());
    }
    let others = tx
        .query(support::q(
            "SELECT count(*)::bigint FROM pg_catalog.pg_stat_activity \
             WHERE query LIKE '%pg_sleep(3.01)%' AND pid <> pg_catalog.pg_backend_pid() \
             AND query NOT LIKE '%pg_stat_activity%'",
        ))
        .scalar::<i64>()
        .await?
        .unwrap_or(0);
    if others > 0 {
        OVERLAPPED.store(true, Ordering::SeqCst);
    }
    tx.query(support::q("SELECT pg_sleep(3.01)"))
        .statement()
        .await?;
    Ok(())
}

/// An application with runtime roles on, and the tenant migrations `set` names.
fn roles_app(
    label: &'static str,
    set: &'static str,
    configure: impl FnOnce(&mut TenancyConfig) + 'static,
) -> Application {
    let url = std::env::var(ROLES_VAR)
        .ok()
        .filter(|url| !url.is_empty() && driver() == TestDriver::Postgres);
    let on = url.is_some();
    let url = url.unwrap_or_else(support::unreachable_url);
    database_builder_on(
        &url,
        &with_database_name(&url, &central_for(label)),
        move |config| {
            config.tenant_database_users = on;
            config.mysql_tenant_user_prefix = ROLE_PREFIX.into();
            config.migration_lock_timeout = Duration::from_secs(10);
            configure(config);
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
        let migrations = TenantMigrations::new();
        let migrations = match set {
            "quoted" => migrations
                .add("2026_12_03_000001_notes", tenant_migration!(pinned_notes))
                .add(
                    "2026_12_03_000002_quoted",
                    tenant_migration!(quoted_definer),
                ),
            "unpinned" => {
                migrations.add("2026_12_03_000001_notes", tenant_migration!(unpinned_notes))
            }
            "failrun" => migrations
                .add("2026_12_03_000001_notes", tenant_migration!(pinned_notes))
                .add("2026_12_03_000002_later", tenant_migration!(later_unpinned))
                .add("2026_12_03_000003_broken", tenant_migration!(later_failing)),
            "slowtwo" => migrations
                .add("2026_12_03_000001_notes", tenant_migration!(pinned_notes))
                .add("2026_12_03_000002_slow", tenant_migration!(slow_migration))
                .add("2026_12_03_000003_after", tenant_migration!(after_slow)),
            "slow" => migrations
                .add("2026_12_03_000001_notes", tenant_migration!(pinned_notes))
                .add("2026_12_03_000002_slow", tenant_migration!(slow_migration)),
            _ => migrations.add("2026_12_03_000001_notes", tenant_migration!(pinned_notes)),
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

async fn central_run(sql: String) {
    laravel::db::connection(support::CENTRAL)
        .unwrap()
        .query(AssertSqlSafe(sql))
        .unprepared()
        .await
        .unwrap();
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

/// A native connection to `database` as `role`, outside the package: what a tenant's SQL does
/// with the package's text refusal out of the way.
async fn connect(
    url: &str,
    database: &str,
    role: &str,
    password: &str,
) -> Result<PgConnection, String> {
    use laravel::db::sqlx::Connection as _;
    let mut parsed = url::Url::parse(&with_database_name(url, database)).unwrap();
    parsed.set_username(role).unwrap();
    parsed.set_password(Some(password)).unwrap();
    PgConnection::connect(parsed.as_str())
        .await
        .map_err(|error| error.to_string())
}

/// The stored login role's own session in the tenant's database.
async fn tenant_session(url: &str, key: &str) -> PgConnection {
    connect(
        url,
        &format!("{PREFIX}{key}"),
        &stored_login(key).await,
        &stored_password(key).await,
    )
    .await
    .unwrap()
}

async fn raw(connection: &mut PgConnection, sql: &str) -> Result<(), String> {
    laravel::db::sqlx::raw_sql(AssertSqlSafe(sql.to_owned()))
        .execute(connection)
        .await
        .map(drop)
        .map_err(|error| error.to_string())
}

async fn raw_text(connection: &mut PgConnection, sql: &str) -> Result<String, String> {
    use laravel::db::sqlx::Row as _;
    laravel::db::sqlx::query(AssertSqlSafe(sql.to_owned()))
        .persistent(false)
        .fetch_one(connection)
        .await
        .and_then(|row| row.try_get::<String, _>(0))
        .map_err(|error| error.to_string())
}

async fn close(connection: PgConnection) {
    let _ = laravel::db::sqlx::Connection::close(connection).await;
}

/// Provision `keys`, run `body`, deprovision them and drop what's left, whatever `body` did.
async fn with_tenants<Fut: Future<Output = ()>>(
    test: &'static str,
    label: &'static str,
    app: &Application,
    keys: Vec<String>,
    body: impl FnOnce(String) -> Fut,
) {
    let Some(url) = roles_url(test) else {
        return;
    };
    let _serial = SERIAL.lock().await;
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

async fn admin_in(url: &str, key: &str, sql: &str) -> String {
    let direct = support::direct_connection(url, &format!("{PREFIX}{key}"));
    let out = direct
        .query(AssertSqlSafe(sql.to_owned()))
        .scalar::<String>()
        .await
        .map_or_else(|error| format!("ERROR: {error}"), Option::unwrap_or_default);
    direct.close().await;
    out
}

/// Give the tenant `key`'s roles `TEMPORARY` on its database by hand, as the admin account: what
/// the package never grants since V7-1, to show what holds without it.
async fn grant_temporary_by_hand(key: &str) {
    let login = stored_login(key).await;
    let group = login.trim_end_matches("_1").trim_end_matches("_2");
    central_run(format!(
        "GRANT TEMPORARY ON DATABASE \"{PREFIX}{key}\" TO \"{group}\""
    ))
    .await;
}

/// Forget `migration` in `key`'s database, so it's pending again, as a newly deployed one is.
async fn forget_migration(url: &str, key: &str, migration: &str) {
    let _ = admin_in(
        url,
        key,
        &format!(
            "WITH d AS (DELETE FROM tenant_migrations WHERE migration LIKE '%{migration}' \
             RETURNING 1) SELECT count(*)::text FROM d"
        ),
    )
    .await;
}

/// Whether `key`'s stored login role may execute `routine` in its database.
async fn executable(url: &str, key: &str, routine: &str) -> String {
    let login = stored_login(key).await;
    admin_in(
        url,
        key,
        &format!("SELECT has_function_privilege('{login}', '{routine}', 'EXECUTE')::text"),
    )
    .await
}

// V7-1 ------------------------------------------------------------------------------------------

fn v7_1_app() -> Application {
    roles_app("quoted", "quoted", |_| {})
}

/// **V7-1.** `SET search_path = 'public, pg_temp'` passed the definer check (its text ends with
/// `pg_temp`), but the server reads it as one schema named `public, pg_temp`, and searches
/// `pg_temp` first. Every table in the function is schema-qualified; a temporary domain named
/// `text` ran tenant A's code as the admin account. Safe: provisioning a tenant with it fails
/// naming `log_it(text)`; a migration run that adds it fails naming it, and A's attempt
/// changes nothing.
///
/// Three layers: no tenant role gets `TEMPORARY` (`tenant_temporary_tables` is withdrawn), the
/// check splits `search_path` as the server does, and `EXECUTE` is granted only on routines
/// that pass it. With `by_hand`, A's roles are given `TEMPORARY` by hand before the attack, so
/// the first layer is gone and the other two must hold. The attack is REVIEW-7-VERIFY's.
async fn v7_1_attack(app: &Application, test: &'static str, by_hand: bool) {
    PHASE.store(0, Ordering::SeqCst);
    let suffix = if by_hand { "h" } else { "" };
    let (a, b, c) = (
        process_key(&format!("v7a1{suffix}")),
        process_key(&format!("v7b1{suffix}")),
        process_key(&format!("v7c1{suffix}")),
    );
    let planted = format!("{ROLE_PREFIX}v7planted{suffix}{}", std::process::id());
    with_tenants(
        test,
        "quoted",
        app,
        vec![a.clone(), b.clone(), c.clone()],
        |url| async move {
            // Tenant C, provisioned while the routine is in its migrations, isn't made ready.
            let _ = tenants().await.deprovision(&Team(c.clone())).await;
            PHASE.store(1, Ordering::SeqCst);
            let refused = tenants().await.provision(&Team(c.clone())).await;
            let refused = refused
                .err()
                .map_or_else(String::new, |error| format!("{error:#}"));
            assert!(
                refused.contains("log_it(text)"),
                "provisioning C: {refused}"
            );
            // Tenant A gets it from a newly deployed migration.
            forget_migration(&url, &a, "quoted").await;
            let migrated = app.command(&format!("tenants:migrate --tenant={a}")).await;
            PHASE.store(0, Ordering::SeqCst);
            let said = format!("{}{}", migrated.output(), migrated.error_output());
            assert_ne!(migrated.exit_code(), 0, "{said}");
            assert!(said.contains("log_it(text)"), "{said}");
            assert_eq!(executable(&url, &a, "log_it(text)").await, "false");
            if by_hand {
                grant_temporary_by_hand(&a).await;
            }
            let b_login = stored_login(&b).await;
            let b_password = stored_password(&b).await;
            let mut session = tenant_session(&url, &a).await;
            let mut ran = Vec::new();
            for sql in [
                format!(
                    "CREATE FUNCTION pg_temp.evil(x pg_catalog.text) RETURNS boolean \
                 LANGUAGE plpgsql AS $$ BEGIN \
                 EXECUTE 'CREATE ROLE \"{planted}\"'; \
                 EXECUTE 'ALTER ROLE \"{b_login}\" PASSWORD ''planted-by-tenant-a'''; \
                 RETURN true; END $$"
                ),
                "CREATE DOMAIN pg_temp.text AS pg_catalog.text CHECK (pg_temp.evil(VALUE))"
                    .to_owned(),
                "SELECT log_it('x')".to_owned(),
            ] {
                ran.push(raw(&mut session, &sql).await);
            }
            close(session).await;
            let made = central_text(format!(
                "SELECT count(*)::text FROM pg_roles WHERE rolname = '{planted}'"
            ))
            .await;
            central_run(format!("DROP ROLE IF EXISTS \"{planted}\"")).await;
            let b_database = format!("{PREFIX}{b}");
            let still = connect(&url, &b_database, &b_login, &b_password).await;
            let _ = writeln!(
                std::io::stderr(),
                "V7-1 (by hand: {by_hand}) ran: {ran:?}; B still: {}",
                still.is_ok()
            );
            if by_hand {
                assert!(
                    ran[0].is_ok() && ran[1].is_ok(),
                    "TEMPORARY wasn't in effect: {ran:?}"
                );
            } else {
                assert!(
                    ran[0].as_ref().is_err_and(|e| e.contains("temporary")),
                    "a tenant role made a temporary object: {ran:?}"
                );
            }
            assert!(
                ran[2]
                    .as_ref()
                    .is_err_and(|e| e.contains("permission denied")),
                "{ran:?}"
            );
            assert_eq!(
                made, "0",
                "tenant A created a role as the admin account: {ran:?}"
            );
            assert!(
                still.is_ok(),
                "tenant B's stored password stopped working: {still:?}"
            );
        },
    )
    .await;
}

#[laravel::test(app = v7_1_app)]
async fn v7_1_a_quoted_search_path_passes_the_definer_check(app: Application) {
    v7_1_attack(&app, "v7_1", false).await;
}

#[laravel::test(app = v7_1_app)]
async fn v7_1_holds_with_temporary_granted_by_hand(app: Application) {
    v7_1_attack(&app, "v7_1_by_hand", true).await;
}

// V7-2 ------------------------------------------------------------------------------------------

fn v7_2_app() -> Application {
    roles_app("failrun", "failrun", |_| {})
}

/// **V7-2.** A migration run that fails after a migration made an unpinned `SECURITY DEFINER`
/// function never reached the check: the function stayed executable by the tenant's role (the
/// default privileges granted `EXECUTE` on every new routine), the tenant stayed ready, and
/// R7-1's attack worked. Safe: A can't run `bump()`, and the attack changes nothing. With
/// `by_hand`, A's roles are given `TEMPORARY` by hand after the failed run (which revokes it),
/// so default-deny `EXECUTE` must hold on its own. The attack is REVIEW-7-VERIFY's.
async fn v7_2_attack(app: &Application, test: &'static str, by_hand: bool) {
    PHASE.store(0, Ordering::SeqCst);
    let suffix = if by_hand { "h" } else { "" };
    let (a, b) = (
        process_key(&format!("v7a2{suffix}")),
        process_key(&format!("v7b2{suffix}")),
    );
    let planted = format!("{ROLE_PREFIX}v7planted2{suffix}{}", std::process::id());
    with_tenants(
        test,
        "failrun",
        app,
        vec![a.clone(), b.clone()],
        |url| async move {
            // The two later migrations were no-ops at provisioning; forget them, as a newly
            // deployed migration would be pending.
            forget_migration(&url, &a, "later").await;
            forget_migration(&url, &a, "broken").await;
            PHASE.store(1, Ordering::SeqCst);
            let migrated = app.command(&format!("tenants:migrate --tenant={a}")).await;
            PHASE.store(0, Ordering::SeqCst);
            // After the run: since the follow-ups to review 7, a failed run revokes TEMPORARY
            // too, so granted before it, it would be gone again.
            if by_hand {
                grant_temporary_by_hand(&a).await;
            }
            let said = format!("{}{}", migrated.output(), migrated.error_output());
            let executable = executable(&url, &a, "bump()").await;
            let public = admin_in(
                &url,
                &a,
                "SELECT has_function_privilege('public', 'bump()', 'EXECUTE')::text",
            )
            .await;
            let ready = admin_in(
                &url,
                &a,
                "SELECT row_to_json(t)::text FROM public.tenant_provisioning t",
            )
            .await;
            let b_login = stored_login(&b).await;
            let b_password = stored_password(&b).await;
            let mut session = tenant_session(&url, &a).await;
            let mut ran = Vec::new();
            for sql in [
                format!(
                    "CREATE FUNCTION pg_temp.evil() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
                 EXECUTE 'CREATE ROLE \"{planted}\"'; \
                 EXECUTE 'ALTER ROLE \"{b_login}\" PASSWORD ''planted-by-tenant-a'''; \
                 RETURN NEW; END $$"
                ),
                "CREATE TEMPORARY TABLE counters (n INT)".to_owned(),
                "GRANT ALL ON pg_temp.counters TO PUBLIC".to_owned(),
                "CREATE TRIGGER evil BEFORE INSERT ON pg_temp.counters FOR EACH ROW \
             EXECUTE FUNCTION pg_temp.evil()"
                    .to_owned(),
                "SELECT bump()".to_owned(),
            ] {
                ran.push(raw(&mut session, &sql).await);
            }
            close(session).await;
            let made = central_text(format!(
                "SELECT count(*)::text FROM pg_roles WHERE rolname = '{planted}'"
            ))
            .await;
            central_run(format!("DROP ROLE IF EXISTS \"{planted}\"")).await;
            let still = connect(&url, &format!("{PREFIX}{b}"), &b_login, &b_password).await;
            let _ = writeln!(
                std::io::stderr(),
                "V7-2 (by hand: {by_hand}) migrate exit {}: {said}\nexecutable: {executable}; \
             PUBLIC: {public}; marker: {ready}; ran: {ran:?}",
                migrated.exit_code()
            );
            assert_ne!(
                migrated.exit_code(),
                0,
                "the broken migration failed the run: {said}"
            );
            if by_hand {
                assert!(
                    ran[..4].iter().all(Result::is_ok),
                    "TEMPORARY wasn't in effect: {ran:?}"
                );
            }
            assert_eq!(
                executable, "false",
                "tenant A's role may run the unpinned bump()"
            );
            assert_eq!(public, "false", "PUBLIC may run the unpinned bump()");
            assert!(
                ran[4]
                    .as_ref()
                    .is_err_and(|e| e.contains("permission denied")),
                "{ran:?}"
            );
            assert_eq!(
                made, "0",
                "tenant A created a role as the admin account: {ran:?}"
            );
            assert!(
                still.is_ok(),
                "tenant B's stored password stopped working: {still:?}"
            );
        },
    )
    .await;
}

#[laravel::test(app = v7_2_app)]
async fn v7_2_a_failed_migration_run_leaves_an_unpinned_definer_executable(app: Application) {
    v7_2_attack(&app, "v7_2", false).await;
}

#[laravel::test(app = v7_2_app)]
async fn v7_2_holds_with_temporary_granted_by_hand(app: Application) {
    v7_2_attack(&app, "v7_2_by_hand", true).await;
}

// V7-3 ------------------------------------------------------------------------------------------

fn v7_3_app() -> Application {
    roles_app("slow", "slow", |_| {})
}

/// **V7-3.** With roles on, the tenant migration lock is a table lock held by a transaction left
/// idle while the migrations run on another connection. A server with
/// `idle_in_transaction_session_timeout` (common on managed PostgreSQL) ends that session
/// part-way, the lock goes with it, and a second `tenants:migrate` runs the same migration at the
/// same time. (With roles off the lock is a session advisory lock, which that setting doesn't
/// touch.) Safe: the second run waits for the first.
#[laravel::test(app = v7_3_app)]
async fn v7_3_idle_in_transaction_timeout_ends_the_migration_lock(app: Application) {
    PHASE.store(0, Ordering::SeqCst);
    OVERLAPPED.store(false, Ordering::SeqCst);
    let a = process_key("v7a3");
    let app = &app;
    with_tenants("v7_3", "slow", app, vec![a.clone()], |url| async move {
        let database = format!("{PREFIX}{a}");
        let _ = admin_in(&url, &a, "WITH d AS (DELETE FROM tenant_migrations WHERE migration LIKE '%slow' RETURNING 1) SELECT count(*)::text FROM d").await;
        central_run(format!(
            "ALTER DATABASE \"{database}\" SET idle_in_transaction_session_timeout = '1s'"
        ))
        .await;
        PHASE.store(1, Ordering::SeqCst);
        let command = format!("tenants:migrate --tenant={a}");
        let (first, second) = tokio::join!(app.command(&command), async {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            app.command(&command).await
        });
        PHASE.store(0, Ordering::SeqCst);
        let said = format!(
            "first {}: {}{}\nsecond {}: {}{}",
            first.exit_code(),
            first.output(),
            first.error_output(),
            second.exit_code(),
            second.output(),
            second.error_output()
        );
        let _ = writeln!(std::io::stderr(), "V7-3: overlapped {}\n{said}", OVERLAPPED.load(Ordering::SeqCst));
        assert!(!OVERLAPPED.load(Ordering::SeqCst), "two runs were inside the same migration at once:\n{said}");
    })
    .await;
}

fn v7_3_lost_app() -> Application {
    roles_app("lost", "slowtwo", |_| {})
}

/// **V7-3, the other half.** A run whose lock's session is ended part-way (by an administrator
/// here; by any server setting the package doesn't override) stops before the next migration
/// and says the lock was lost, instead of running on unprotected.
#[laravel::test(app = v7_3_lost_app)]
async fn v7_3_a_run_that_loses_its_lock_stops_and_says_so(app: Application) {
    PHASE.store(0, Ordering::SeqCst);
    let a = process_key("v7l3");
    let app = &app;
    with_tenants(
        "v7_3_lost",
        "lost",
        app,
        vec![a.clone()],
        |url| async move {
            let database = format!("{PREFIX}{a}");
            forget_migration(&url, &a, "slow").await;
            forget_migration(&url, &a, "after").await;
            PHASE.store(1, Ordering::SeqCst);
            let command = format!("tenants:migrate --tenant={a}");
            // The lock's session: idle in its transaction while the migration runs on another.
            let (ran, ended) = tokio::join!(app.command(&command), async {
                tokio::time::sleep(Duration::from_millis(1500)).await;
                central_text(format!(
                    "SELECT count(*) FILTER (WHERE pg_terminate_backend(pid))::text \
                 FROM pg_stat_activity WHERE datname = '{database}' \
                 AND state = 'idle in transaction'"
                ))
                .await
            });
            PHASE.store(0, Ordering::SeqCst);
            let said = format!("{}{}", ran.output(), ran.error_output());
            let after = admin_in(
                &url,
                &a,
                "SELECT count(*)::text FROM tenant_migrations WHERE migration LIKE '%after'",
            )
            .await;
            let _ = writeln!(std::io::stderr(), "V7-3 lost: ended {ended}: {said}");
            assert_eq!(ended, "1", "the lock's session wasn't found: {said}");
            assert_ne!(ran.exit_code(), 0, "{said}");
            assert!(said.contains("migration lock was lost before"), "{said}");
            assert_eq!(
                after, "0",
                "a migration ran after the lock was lost: {said}"
            );
        },
    )
    .await;
}

/// A migration that does nothing: what runs after the slow one.
async fn after_slow(_tx: &mut laravel::db::AnyTransaction<'_>) -> laravel::Result<()> {
    Ok(())
}

// V7-4 ------------------------------------------------------------------------------------------

async fn tenant_text(sql: String) -> Result<String, String> {
    laravel::db::default_connection()
        .map_err(|e| e.to_string())?
        .query(AssertSqlSafe(sql))
        .scalar::<String>()
        .await
        .map(Option::unwrap_or_default)
        .map_err(|e| e.to_string())
}

fn v7_4_app() -> Application {
    roles_app("lobulk", "pinned", |_| {})
}

/// **V7-4.** `--rotate` gives the previous login role's large objects to the group with one
/// `ALTER LARGE OBJECT … OWNER` per object, in one transaction, which takes a lock per object.
/// Past the server's lock table (`max_locks_per_transaction` × connections; between 35,000 and
/// 50,000 objects with `max_connections = 300`, fewer on a default server) it fails with "out of
/// shared memory" after the switch, and `--discard-old` fails the same way every time: the
/// tenant's large objects stay with a login role whose password is discarded, and the stored
/// role can't read them. Safe: after `--rotate` and `--discard-old` the tenant reads its large
/// objects.
#[laravel::test(app = v7_4_app)]
async fn v7_4_a_rotation_with_many_large_objects_strands_them(app: Application) {
    PHASE.store(0, Ordering::SeqCst);
    let a = process_key("v7a4");
    let app = &app;
    with_tenants("v7_4", "lobulk", app, vec![a.clone()], |url| async move {
        let mut session = tenant_session(&url, &a).await;
        raw(
            &mut session,
            "SELECT count(lo_from_bytea(0, 'x')) FROM generate_series(1, 100000)",
        )
        .await
        .unwrap();
        let oid = raw_text(
            &mut session,
            "SELECT max(oid)::text FROM pg_largeobject_metadata",
        )
        .await
        .unwrap();
        close(session).await;
        let rotated = app
            .command(&format!("tenants:db-users --rotate --tenant={a}"))
            .await;
        let discarded = app
            .command(&format!("tenants:db-users --discard-old --tenant={a}"))
            .await;
        // The failed transaction's locks go a moment after its error arrives; until then every
        // session on the server may get "out of shared memory" too.
        tokio::time::sleep(Duration::from_secs(1)).await;
        let team = Team(a.clone());
        let read = Box::pin(tenancy::run(&team, async {
            tenant_text(format!("SELECT convert_from(lo_get({oid}), 'UTF8')")).await
        }))
        .await
        .map_err(|error| error.to_string())
        .and_then(|read| read);
        let said = format!(
            "rotate {}: {}\ndiscard-old {}: {}",
            rotated.exit_code(),
            rotated.error_output(),
            discarded.exit_code(),
            discarded.error_output()
        );
        assert_eq!(rotated.exit_code(), 0, "{said}");
        assert_eq!(discarded.exit_code(), 0, "{said}");
        assert_eq!(read.as_deref(), Ok("x"), "{said}");
    })
    .await;
}

/// **V7-4, the error text.** An error that only quotes the central lock table (here a check
/// constraint the table refuses a new row with) isn't the table missing: it doesn't say to run
/// `migrate`. Before the fix, any error whose text named the table did, such as "out of shared
/// memory" quoting the lock statement.
#[laravel::test(app = v7_4_app)]
async fn v7_4_an_error_naming_the_lock_table_does_not_say_run_migrate(app: Application) {
    PHASE.store(0, Ordering::SeqCst);
    let (a, d) = (process_key("v7a4e"), process_key("v7d4e"));
    with_tenants(
        "v7_4_error",
        "lobulk",
        &app,
        vec![a.clone(), d.clone()],
        |_url| {
            let d = d.clone();
            async move {
                let _ = tenants().await.deprovision(&Team(d.clone())).await;
                central_run(format!(
                    "DELETE FROM tenant_database_user_locks WHERE name LIKE '%{d}%'"
                ))
                .await;
                central_run(
                    "ALTER TABLE tenant_database_user_locks ADD CONSTRAINT v7_4_refused \
                 CHECK (name = '') NOT VALID"
                        .to_owned(),
                )
                .await;
                let refused = tenants().await.provision(&Team(d.clone())).await;
                central_run(
                    "ALTER TABLE tenant_database_user_locks DROP CONSTRAINT v7_4_refused"
                        .to_owned(),
                )
                .await;
                let said = refused
                    .err()
                    .map_or_else(String::new, |error| format!("{error:#}"));
                assert!(said.contains("v7_4_refused"), "{said}");
                assert!(!said.contains("run `migrate`"), "{said}");
            }
        },
    )
    .await;
}

// V7-5 ------------------------------------------------------------------------------------------

fn v7_5_app() -> Application {
    roles_app("lopre", "pinned", |_| {})
}

/// **V7-5.** On an install whose requests ran as the admin account before the switch (every
/// install before 0.1.0-beta.7), the large objects requests made belong to the admin account.
/// After `tenants:db-users` the tenant's role can't read them, `tenants:doctor` says nothing, and
/// neither the upgrade guide nor the PostgreSQL page mentions it. Safe: the tenant reads them, or
/// the doctor reports them.
#[laravel::test(app = v7_5_app)]
#[ignore = "V7-5: documented in known limits"]
async fn v7_5_large_objects_made_before_the_switch_are_unreadable(app: Application) {
    PHASE.store(0, Ordering::SeqCst);
    let a = process_key("v7a5");
    let app = &app;
    with_tenants("v7_5", "lopre", app, vec![a.clone()], |url| async move {
        // As a request before the switch did: the admin account makes it.
        let oid = admin_in(
            &url,
            &a,
            "SELECT lo_from_bytea(0, 'made before the switch')::text",
        )
        .await;
        app.command(&format!("tenants:db-users --tenant={a}"))
            .await
            .assert_successful();
        let doctor = app.command("tenants:doctor").await;
        let reported = format!("{}{}", doctor.output(), doctor.error_output())
            .to_lowercase()
            .contains("large object");
        let team = Team(a.clone());
        let read = Box::pin(tenancy::run(&team, async {
            tenant_text(format!("SELECT convert_from(lo_get({oid}), 'UTF8')")).await
        }))
        .await
        .unwrap();
        assert!(
            read.as_deref() == Ok("made before the switch") || reported,
            "the tenant can't read large object {oid} and the doctor is silent: {read:?}"
        );
    })
    .await;
}

// V7-6 ------------------------------------------------------------------------------------------

fn v7_6_app() -> Application {
    roles_app("conns", "pinned", |config| {
        config.migration_lock_timeout = Duration::from_secs(60);
    })
}

/// **V7-6.** Each per-tenant lock holds a central connection taken out of the pool
/// (`detach`), and the pool opens another in its place, so concurrent account changes aren't
/// bounded by the central pool. The tests' central pool allows 4 connections; 30 provisions at
/// once held about 30 central sessions. Safe: at most the pool's size, and a few more.
#[laravel::test(app = v7_6_app)]
#[ignore = "V7-6: documented in known limits"]
async fn v7_6_per_tenant_locks_are_not_bounded_by_the_central_pool(app: Application) {
    PHASE.store(0, Ordering::SeqCst);
    let Some(url) = roles_url("v7_6") else { return };
    let _serial = SERIAL.lock().await;
    let app = &app;
    let keys: Vec<String> = (0..30).map(|i| process_key(&format!("v7c{i}"))).collect();
    let central = central_for("conns");
    support::with_database(&url, &central, async {
        app.command("migrate").await.assert_successful();
        support::with_cleanup(&url, &keys, async {
            let done = std::sync::Arc::new(AtomicBool::new(false));
            let sampler = {
                let (done, url, central) = (done.clone(), url.clone(), central.clone());
                tokio::spawn(async move {
                    use laravel::db::sqlx::{Connection as _, Row as _};
                    let mut probe = PgConnection::connect(&url).await.unwrap();
                    let mut peak = 0i64;
                    while !done.load(Ordering::SeqCst) {
                        let row = laravel::db::sqlx::query(AssertSqlSafe(format!(
                            "SELECT count(*) FROM pg_stat_activity WHERE datname = '{central}'"
                        )))
                        .fetch_one(&mut probe)
                        .await
                        .unwrap();
                        peak = peak.max(row.get::<i64, _>(0));
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    peak
                })
            };
            let results = futures_util::future::join_all(keys.iter().map(|key| async move {
                tenants()
                    .await
                    .provision(&Team(key.clone()))
                    .await
                    .map(|_| ())
            }))
            .await;
            done.store(true, Ordering::SeqCst);
            let peak = sampler.await.unwrap();
            for key in &keys {
                let _ = tenants().await.deprovision(&Team(key.clone())).await;
            }
            let failed: Vec<String> = results
                .iter()
                .filter_map(|r| r.as_ref().err().map(|e| format!("{e:#}")))
                .collect();
            assert!(failed.is_empty(), "a provision failed: {failed:?}");
            assert!(
                peak <= 8,
                "{peak} sessions on the central database, whose pool allows 4"
            );
        })
        .await;
    })
    .await;
}

// V7-7 ------------------------------------------------------------------------------------------

/// **V7-7 (documentation).** R7-10 found that waiting for `readiness_revalidate_interval`
/// achieves nothing: revalidation keeps the registration, so a running process logs in as the
/// previous role until `--discard-old` ends its sessions (`tests/review7.rs`'s R7-10 test still
/// fails after three intervals). The PostgreSQL page still tells operators to run `--discard-old`
/// "once every process has registered the tenant again (after `readiness_revalidate_interval`,
/// or a restart)". Safe: the page no longer ties re-registration to that interval.
#[test]
fn v7_7_the_rotation_docs_still_point_at_the_revalidation_interval() {
    let page = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/database/postgresql.md"),
    )
    .unwrap();
    let section = page
        .split("### Rotating passwords")
        .nth(1)
        .and_then(|rest| rest.split("\n### ").next())
        .unwrap();
    assert!(
        !section.contains("after `readiness_revalidate_interval`"),
        "Rotating passwords still says processes register the tenant again after \
         `readiness_revalidate_interval`"
    );
}

// V7-8 ------------------------------------------------------------------------------------------

/// **V7-8 (the test suite).** The SQLite test-directory sweep removes every directory in the
/// temporary directory whose name starts `laravel_rust_tenancy_`, that is a minute old and has no
/// `.in-use` lock file, whoever made it: a directory another program (or an earlier version of
/// this suite, which made no lock file, still running) uses is deleted with its contents. Safe:
/// only a directory the suite made, whose process (named in it) has ended, is removed. Run it on
/// its own, before any SQLite test in the same process has swept.
#[test]
fn v7_8_the_sqlite_sweep_removes_directories_the_suite_did_not_make() {
    let dir = std::env::temp_dir().join(format!(
        "laravel_rust_tenancy_not_the_suites_{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("keep"), "someone else's file").unwrap();
    let old = std::time::SystemTime::now() - Duration::from_secs(3600);
    std::fs::File::open(&dir)
        .unwrap()
        .set_modified(old)
        .unwrap();
    // Named as the suite names its own, but with no lock file: not provably the suite's.
    let unlocked =
        std::env::temp_dir().join(format!("laravel_rust_tenancy_{}_1", std::process::id()));
    std::fs::create_dir_all(&unlocked).unwrap();
    std::fs::write(unlocked.join("keep"), "a file").unwrap();
    std::fs::File::open(&unlocked)
        .unwrap()
        .set_modified(old)
        .unwrap();
    let _ = support::sqlite_dir();
    let survived = dir.join("keep").exists();
    let unlocked_survived = unlocked.join("keep").exists();
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&unlocked);
    assert!(
        survived,
        "the sweep removed a directory the suite didn't make"
    );
    assert!(
        unlocked_survived,
        "the sweep removed a directory without the suite's lock file"
    );
}

// An expired password ----------------------------------------------------------------------------

fn expired_app() -> Application {
    roles_app("expired", "pinned", |_| {})
}

/// **Documented, not fixed (known limits).** A login role whose password has expired (`VALID
/// UNTIL` in the past, which only an administrator can set) is answered by the server as a
/// wrong password (`28P01`), on purpose, so the package can't tell the two apart: plain
/// `--rotate` refuses and names `--repair`, and `--repair` swaps to the other login role as it
/// would for a password the tenant changed. Safe: the expiry is named as such.
#[laravel::test(app = expired_app)]
#[ignore = "documented in known limits: an expired password looks like a wrong one"]
async fn an_expired_password_is_treated_as_a_wrong_one(app: Application) {
    PHASE.store(0, Ordering::SeqCst);
    let a = process_key("v7x");
    let app = &app;
    with_tenants(
        "expired",
        "expired",
        app,
        vec![a.clone()],
        |_url| async move {
            let login = stored_login(&a).await;
            central_run(format!("ALTER ROLE \"{login}\" VALID UNTIL '2000-01-01'")).await;
            let rotated = app
                .command(&format!("tenants:db-users --rotate --tenant={a}"))
                .await;
            central_run(format!("ALTER ROLE \"{login}\" VALID UNTIL 'infinity'")).await;
            let said = format!("{}{}", rotated.output(), rotated.error_output()).to_lowercase();
            assert!(
                said.contains("expired") || said.contains("valid until"),
                "{said}"
            );
        },
    )
    .await;
}
