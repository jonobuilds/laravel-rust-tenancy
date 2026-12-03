//! Seventh security review (REVIEW-7.md): per-tenant PostgreSQL runtime roles, 0.1.0-beta.7.
//!
//! Every `r7_*` test is a finding, and asserts the safe behaviour. Fixed in 0.1.0-beta.7, each
//! runs with the suite; R7-10 and R7-11, answered in the documentation rather than in code, stay
//! `#[ignore]`d, their assertions unchanged. Run them with:
//!
//! ```text
//! TENANCY_TEST_ROLES_URL=postgres://…  cargo test --all-features --test review7
//! ```
//!
//! They need what `tests/postgres_runtime_roles.rs` needs: a PostgreSQL 16+ server whose test
//! role has `CREATEDB` and `CREATEROLE` and isn't a superuser, at `TENANCY_TEST_ROLES_URL`, with
//! password authentication for the roles the package creates (under `trust` a wrong password
//! logs in, and the password tests prove nothing). Without the variable they return at once.
//! Only `tenancy_test_` databases and `tenancy_test_u…` roles are made.

#![allow(
    clippy::unused_async,
    clippy::large_futures,
    clippy::too_many_lines,
    missing_docs
)]

mod support;

use std::io::Write as _;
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
/// Set for the child process `r7_10` starts: the parent's central database.
const CENTRAL_VAR: &str = "R7_HELPER_CENTRAL";
/// Set for the child process `r7_10` starts: the tenant to rotate.
const TENANT_VAR: &str = "R7_HELPER_TENANT";

/// One at a time: several look at the whole server.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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
    std::env::var(CENTRAL_VAR)
        .unwrap_or_else(|_| format!("{PREFIX}{}", process_key(&format!("r7_{label}"))))
}

/// `notes`, a sequence, and a `SECURITY DEFINER` function of the kind applications write, owned
/// by whoever ran the migration (the admin account). Its `search_path` is pinned with `pg_temp`
/// last: since R7-1's fix a migration run fails on one that isn't, so `r7_1` unpins it itself.
async fn create_notes(tx: &mut laravel::db::AnyTransaction<'_>) -> laravel::Result<()> {
    for sql in [
        "CREATE TABLE notes (id BIGINT PRIMARY KEY, body TEXT NOT NULL)",
        "CREATE SEQUENCE note_numbers",
        "CREATE FUNCTION add_note(b text) RETURNS void LANGUAGE plpgsql SECURITY DEFINER \
         SET search_path = public, pg_temp AS \
         $f$ BEGIN INSERT INTO notes (id, body) VALUES (nextval('note_numbers'), b); END $f$",
    ] {
        tx.query(support::q(sql)).statement().await?;
    }
    Ok(())
}

async fn add_later(tx: &mut laravel::db::AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query(support::q("CREATE TABLE later (id BIGINT PRIMARY KEY)"))
        .statement()
        .await?;
    Ok(())
}

/// An application with runtime roles on. `later` registers a second tenant migration.
fn roles_app(
    label: &'static str,
    later: bool,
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
        let mut migrations = TenantMigrations::new().add(
            "2026_12_03_000001_create_notes",
            tenant_migration!(create_notes),
        );
        if later {
            migrations =
                migrations.add("2026_12_04_000001_add_later", tenant_migration!(add_later));
        }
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

/// The group and the other login role of the login role `login`.
fn group_and_sibling(login: &str) -> (String, String) {
    let group = login[..login.len() - 2].to_owned();
    let sibling = if login.ends_with("_1") { "_2" } else { "_1" };
    (group.clone(), format!("{group}{sibling}"))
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

// R7-1 ------------------------------------------------------------------------------------------

fn r7_1_app() -> Application {
    roles_app("one", false, |_| {})
}

/// **R7-1 (high, with `tenant_temporary_tables` on).** A tenant's role ran statements as the
/// admin account through any `SECURITY DEFINER` function a tenant migration made without `SET
/// search_path`: it shadows the function's table with a temporary one that carries a trigger.
/// Here tenant A changes tenant B's login password. Safe: B's stored password still logs in.
///
/// Since the fix a migration run that leaves such a function fails, so provisioning can't make
/// one, and since V7-1 no tenant role is given `TEMPORARY` (`tenant_temporary_tables` is
/// withdrawn), so the attack's first temporary object is refused too;
/// `tests/review7_verify.rs` runs the same class of attack with `TEMPORARY` granted by hand. As a migration would, the admin account unpins A's `add_note` after provisioning; the
/// next migration run must fail naming it, and the attack then runs as before.
#[laravel::test(app = r7_1_app)]
async fn r7_1_temporary_tables_let_a_tenant_act_as_the_admin_account(app: Application) {
    let (a, b) = (process_key("r7a1"), process_key("r7b1"));
    let planted = format!("{ROLE_PREFIX}r7planted{}", std::process::id());
    let app = &app;
    with_tenants(
        "r7_1",
        "one",
        app,
        vec![a.clone(), b.clone()],
        |url| async move {
            let direct = support::direct_connection(&url, &format!("{PREFIX}{a}"));
            direct
                .query(support::q(
                    "ALTER FUNCTION add_note(text) RESET search_path",
                ))
                .unprepared()
                .await
                .unwrap();
            direct.close().await;
            let migrated = app.command(&format!("tenants:migrate --tenant={a}")).await;
            let said = format!("{}{}", migrated.output(), migrated.error_output());
            assert_ne!(migrated.exit_code(), 0, "{said}");
            assert!(said.contains("add_note(text)"), "{said}");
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
                "CREATE TEMPORARY TABLE notes (id BIGINT, body TEXT)".to_owned(),
                "GRANT ALL ON pg_temp.notes TO PUBLIC".to_owned(),
                "CREATE TRIGGER evil BEFORE INSERT ON pg_temp.notes FOR EACH ROW \
             EXECUTE FUNCTION pg_temp.evil()"
                    .to_owned(),
                "SELECT add_note('x')".to_owned(),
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
            let taken = connect(&url, &b_database, &b_login, "planted-by-tenant-a").await;
            assert_eq!(
                made, "0",
                "tenant A created a role as the admin account: {ran:?}"
            );
            assert!(
                still.is_ok(),
                "tenant B's stored password stopped working: {still:?}"
            );
            assert!(
                taken.is_err(),
                "tenant A's password logs in to tenant B's database"
            );
        },
    )
    .await;
}

// R7-2 ------------------------------------------------------------------------------------------

fn r7_2_app() -> Application {
    roles_app("two", true, |config| {
        config.migration_lock_timeout = Duration::from_secs(2);
    })
}

/// **R7-2 (medium).** The migrator's PostgreSQL advisory lock has a fixed key in the tenant's
/// own database and no timeout. The tenant's role can take it (a session lock stays on a pooled
/// connection), and `tenants:migrate` then waits for as long as that session lives, as does
/// every tenant queued behind it. Safe: the wait ends within `migration_lock_timeout`.
#[laravel::test(app = r7_2_app)]
async fn r7_2_a_tenant_role_holds_the_migration_lock_and_migrate_waits_forever(app: Application) {
    let a = process_key("r7a2");
    let app = &app;
    with_tenants("r7_2", "two", app, vec![a.clone()], |url| async move {
        // Provisioning ran only the first migration set this app knows; make one pending.
        let mut session = tenant_session(&url, &a).await;
        raw(
            &mut session,
            &format!(
                "SELECT pg_advisory_lock({})",
                laravel_rust_tenancy::migrations::LOCK_KEY
            ),
        )
        .await
        .expect("the tenant's role may take any advisory lock in its database");
        let finished = tokio::time::timeout(
            Duration::from_secs(8),
            app.command(&format!("tenants:migrate --tenant={a}")),
        )
        .await;
        close(session).await;
        assert!(
            finished.is_ok(),
            "`tenants:migrate` was still waiting after 8 s with `migration_lock_timeout` at 2 s"
        );
    })
    .await;
}

// R7-3 ------------------------------------------------------------------------------------------

fn r7_3_app() -> Application {
    roles_app("three", false, |_| {})
}

/// **R7-3 (medium).** `--rotate` takes any failure to log in with the stored credential (or to
/// decrypt it) as "the tenant changed its password", and discards the working role and ends its
/// sessions. Here the login fails for another reason (the role's connection limit). Safe: only an
/// authentication failure is repaired; anything else fails without touching the role.
#[laravel::test(app = r7_3_app)]
async fn r7_3_rotate_discards_a_working_password_when_login_fails_for_another_reason(
    app: Application,
) {
    let a = process_key("r7a3");
    let app = &app;
    with_tenants("r7_3", "three", app, vec![a.clone()], |url| async move {
        let (login, password) = (stored_login(&a).await, stored_password(&a).await);
        let mut open = tenant_session(&url, &a).await;
        central_run(format!("ALTER ROLE \"{login}\" CONNECTION LIMIT 0")).await;
        let rotated = app
            .command(&format!("tenants:db-users --rotate --tenant={a}"))
            .await;
        let output = format!("{}{}", rotated.output(), rotated.error_output());
        central_run(format!("ALTER ROLE \"{login}\" CONNECTION LIMIT -1")).await;
        let survived = raw(&mut open, "SELECT 1").await;
        let still = connect(&url, &format!("{PREFIX}{a}"), &login, &password).await;
        assert!(!output.contains("repaired"), "{output}");
        assert!(
            survived.is_ok(),
            "the working role's session was ended: {survived:?}"
        );
        assert!(
            still.is_ok(),
            "the working password was discarded: {still:?}"
        );
    })
    .await;
}

// R7-4 ------------------------------------------------------------------------------------------

fn r7_4_app() -> Application {
    roles_app("four", false, |_| {})
}

/// **R7-4 (medium).** `--rotate` and `--discard-old` read the credentials row before they take
/// the tenant's lock. Run together, the rotation switches to the idle role and the discard, which
/// read the row first, then discards that same role. Both report success and the stored password
/// no longer logs in. Safe: whatever the order, the stored credential works afterwards.
#[laravel::test(app = r7_4_app)]
async fn r7_4_rotate_and_discard_old_together_leave_a_dead_credential(app: Application) {
    let a = process_key("r7a4");
    let app = &app;
    with_tenants("r7_4", "four", app, vec![a.clone()], |url| async move {
        use laravel::db::sqlx::Connection as _;
        // Another process holds the tenant's lock while both commands start. Since R7-5's fix
        // the lock is a row of the central `tenant_database_user_locks`, not an advisory lock.
        let mut holder = PgConnection::connect(&with_database_name(&url, &central_for("four")))
            .await
            .unwrap();
        raw(
            &mut holder,
            &format!(
                "BEGIN; INSERT INTO tenant_database_user_locks (name) VALUES ('roles:{a}') \
                 ON CONFLICT (name) DO NOTHING; \
                 SELECT name FROM tenant_database_user_locks WHERE name = 'roles:{a}' FOR UPDATE"
            ),
        )
        .await
        .unwrap();
        let rotate = format!("tenants:db-users --rotate --tenant={a}");
        let discard = format!("tenants:db-users --discard-old --tenant={a}");
        let (rotated, discarded, ()) = tokio::join!(
            app.command(&rotate),
            async {
                tokio::time::sleep(Duration::from_millis(500)).await;
                app.command(&discard).await
            },
            async {
                tokio::time::sleep(Duration::from_millis(1500)).await;
                raw(&mut holder, "COMMIT").await.unwrap();
            }
        );
        close(holder).await;
        rotated.assert_successful();
        discarded.assert_successful();
        let works = connect(
            &url,
            &format!("{PREFIX}{a}"),
            &stored_login(&a).await,
            &stored_password(&a).await,
        )
        .await;
        assert!(
            works.is_ok(),
            "both commands succeeded, and the stored credential doesn't log in: {works:?}"
        );
    })
    .await;
}

// R7-5 ------------------------------------------------------------------------------------------

fn r7_5_app() -> Application {
    roles_app("five", false, |config| {
        config.migration_lock_timeout = Duration::from_secs(2);
    })
}

/// **R7-5 (medium, needs a route to the server).** The per-tenant roles lock is an advisory
/// lock in the admin connection's database, keyed by a role name every role can read. `PUBLIC`
/// may connect to `postgres` by default, so a tenant login (whose password the tenant can set)
/// can hold any tenant's lock there: that tenant can then not be rotated, repaired or
/// deprovisioned. Safe: a tenant role can't make another tenant's `--rotate` fail.
#[laravel::test(app = r7_5_app)]
async fn r7_5_a_tenant_login_blocks_another_tenants_rotation_and_deprovisioning(app: Application) {
    let (a, b) = (process_key("r7a5"), process_key("r7b5"));
    let app = &app;
    with_tenants("r7_5", "five", app, vec![a.clone(), b.clone()], |url| async move {
        let (b_group, _) = group_and_sibling(&stored_login(&b).await);
        let admin_database = support::url_database(&url);
        let session = connect(
            &url,
            &admin_database,
            &stored_login(&a).await,
            &stored_password(&a).await,
        )
        .await;
        let Ok(mut session) = session else {
            // `PUBLIC` can't connect to the admin connection's database on this server.
            return;
        };
        raw(
            &mut session,
            &format!(
                "SELECT pg_advisory_lock(hashtextextended('laravel_rust_tenancy:roles:{b_group}', 0))"
            ),
        )
        .await
        .unwrap();
        let rotated = app.command(&format!("tenants:db-users --rotate --tenant={b}")).await;
        let output = format!("{}{}", rotated.output(), rotated.error_output());
        close(session).await;
        assert_eq!(rotated.exit_code(), 0, "tenant A blocked tenant B's rotation: {output}");
    })
    .await;
}

// R7-6 ------------------------------------------------------------------------------------------

fn r7_6_app() -> Application {
    roles_app("six", false, |_| {})
}

/// **R7-6 (medium).** A large object belongs to the login role that made it, and nothing grants
/// it to the group. After a rotation the tenant logs in as the other login role, which can't
/// read it; nor can the admin account, and `tenants:doctor` says nothing. Safe: the tenant still
/// reads its data after `--rotate`.
#[laravel::test(app = r7_6_app)]
async fn r7_6_a_rotation_loses_the_tenants_large_objects(app: Application) {
    let a = process_key("r7a6");
    let app = &app;
    with_tenants("r7_6", "six", app, vec![a.clone()], |_url| async move {
        let team = Team(a.clone());
        let oid = Box::pin(tenancy::run(&team, async {
            support::scalar("SELECT lo_from_bytea(0, 'tenant data')::text").await
        }))
        .await
        .unwrap();
        app.command(&format!("tenants:db-users --rotate --tenant={a}"))
            .await
            .assert_successful();
        let read = Box::pin(tenancy::run(&team, async move {
            laravel::db::default_connection()
                .unwrap()
                .query(AssertSqlSafe(format!(
                    "SELECT convert_from(lo_get({oid}), 'UTF8')"
                )))
                .scalar::<String>()
                .await
                .map_err(|error| error.to_string())
        }))
        .await
        .unwrap();
        assert_eq!(read, Ok(Some("tenant data".to_owned())));
    })
    .await;
}

// R7-7 ------------------------------------------------------------------------------------------

fn r7_7_app() -> Application {
    roles_app("seven", false, |_| {})
}

/// **R7-7 (medium).** When a tenant's idle login role is missing (dropped by hand, or left by a
/// crash), `tenants:doctor` doesn't mention it, `tenants:db-users` reports "has roles", and
/// `--rotate` fails for good: the tenant's password can no longer be rotated or repaired with
/// the package. Safe: `tenants:db-users` puts the role back, and `--rotate` then works.
#[laravel::test(app = r7_7_app)]
async fn r7_7_a_missing_login_role_is_not_reported_or_repaired(app: Application) {
    let a = process_key("r7a7");
    let app = &app;
    with_tenants("r7_7", "seven", app, vec![a.clone()], |_url| async move {
        let (_, idle) = group_and_sibling(&stored_login(&a).await);
        central_run(format!("DROP ROLE \"{idle}\"")).await;
        let doctor = app.command("tenants:doctor").await;
        let reported = format!("{}{}", doctor.output(), doctor.error_output()).contains(&idle);
        app.command(&format!("tenants:db-users --tenant={a}"))
            .await
            .assert_successful();
        let rotated = app
            .command(&format!("tenants:db-users --rotate --tenant={a}"))
            .await;
        let output = format!("{}{}", rotated.output(), rotated.error_output());
        assert!(
            reported,
            "`tenants:doctor` doesn't mention the missing role `{idle}`"
        );
        assert_eq!(rotated.exit_code(), 0, "{output}");
    })
    .await;
}

// R7-8 ------------------------------------------------------------------------------------------

fn r7_8_app() -> Application {
    roles_app("eight", false, |_| {})
}

/// **R7-8 (low).** `--dry-run` doesn't show everything the real run does. With a tenant whose
/// stored password no longer logs in, `--rotate --dry-run` prints "would rotate its password";
/// the real run discards the stored role's password and ends its sessions. (Creating roles also
/// revokes `PUBLIC`'s `CONNECT` and `TEMPORARY` on the tenant's database and `CREATE` on its
/// `public` schema, which `--dry-run` doesn't print either.) Safe: the dry run says so.
#[laravel::test(app = r7_8_app)]
async fn r7_8_dry_run_does_not_show_what_a_repair_does(app: Application) {
    let a = process_key("r7a8");
    let app = &app;
    with_tenants("r7_8", "eight", app, vec![a.clone()], |url| async move {
        let mut session = tenant_session(&url, &a).await;
        raw(
            &mut session,
            "ALTER ROLE CURRENT_USER PASSWORD 'chosen-by-the-tenant'",
        )
        .await
        .unwrap();
        close(session).await;
        let planned = app
            .command(&format!("tenants:db-users --rotate --dry-run --tenant={a}"))
            .await;
        let output = format!("{}{}", planned.output(), planned.error_output());
        assert!(
            output.contains("repair") || output.contains("discard") || output.contains("sessions"),
            "the dry run of a repair says only: {output}"
        );
    })
    .await;
}

// R7-9 ------------------------------------------------------------------------------------------

fn r7_9_app() -> Application {
    roles_app("nine", false, |_| {})
}

/// **R7-9 (low).** A tenant database that holds a table another role owns (an install where
/// something other than the template's role once created objects) can't be given roles:
/// `tenants:db-users` fails with the server's bare "permission denied for table …", names neither
/// the owner nor the fix, and `--dry-run` had said it would work. Safe: the error names the
/// table's owner, as the database-owner check does.
#[laravel::test(app = r7_9_app)]
async fn r7_9_an_object_another_role_owns_fails_db_users_without_advice(app: Application) {
    let a = process_key("r7a9");
    let owner = format!("{ROLE_PREFIX}r7own{}", std::process::id());
    let role = owner.clone();
    let app = &app;
    with_tenants("r7_9", "nine", app, vec![a.clone()], |url| async move {
        let direct = support::direct_connection(&url, &format!("{PREFIX}{a}"));
        direct
            .query(AssertSqlSafe(format!(
                "CREATE ROLE \"{owner}\" NOLOGIN; \
                 GRANT \"{owner}\" TO CURRENT_USER WITH INHERIT FALSE, SET TRUE; \
                 GRANT CREATE ON SCHEMA public TO \"{owner}\"; \
                 CREATE TABLE public.theirs (id INTEGER); \
                 ALTER TABLE public.theirs OWNER TO \"{owner}\"; \
                 REVOKE \"{owner}\" FROM CURRENT_USER"
            )))
            .unprepared()
            .await
            .unwrap();
        direct.close().await;
        let planned = app
            .command(&format!("tenants:db-users --dry-run --tenant={a}"))
            .await;
        let granted = app.command(&format!("tenants:db-users --tenant={a}")).await;
        let output = format!("{}{}", granted.output(), granted.error_output());
        // Before asserting: the table and its role go, whatever the assertions find. The admin
        // account owns `public` (through `pg_database_owner`), so it may drop the table.
        let direct = support::direct_connection(&url, &format!("{PREFIX}{a}"));
        let dropped = direct
            .query(AssertSqlSafe(format!(
                "DROP TABLE IF EXISTS public.theirs; \
                 REVOKE ALL ON SCHEMA public FROM \"{role}\"; DROP ROLE IF EXISTS \"{role}\""
            )))
            .unprepared()
            .await;
        direct.close().await;
        dropped.unwrap();
        assert!(
            granted.exit_code() == 0 || output.contains(&owner),
            "after a dry run that said `{}`: {output}",
            planned.output().trim()
        );
    })
    .await;
}

// R7-10 -----------------------------------------------------------------------------------------

fn r7_10_app() -> Application {
    roles_app("ten", false, |config| {
        config.readiness_revalidate_interval = Duration::from_secs(1);
    })
}

/// The other process of `r7_10`: rotates the tenant `R7_HELPER_TENANT` names. Does nothing when
/// run on its own.
#[laravel::test(app = r7_10_app)]
#[ignore = "helper for R7-10: started by it as a second process"]
async fn r7_10_helper_rotates_in_another_process(app: Application) {
    let Ok(tenant) = std::env::var(TENANT_VAR) else {
        return;
    };
    app.command(&format!("tenants:db-users --rotate --tenant={tenant}"))
        .await
        .assert_successful();
}

/// **R7-10 (low, documentation).** The PostgreSQL page says to run `--discard-old` "once every
/// process has registered the tenant again (after `readiness_revalidate_interval`, or a
/// restart)". A running process never does: revalidation checks the registration it has, with
/// the old role, which still works. It keeps the old role until `--discard-old` ends its
/// sessions under it. Safe (as documented): after the interval, the process logs in as the new
/// role.
#[laravel::test(app = r7_10_app)]
#[ignore = "R7-10: documented, not changed (see the PostgreSQL page's Rotating passwords): a running process keeps the old login role until --discard-old ends its sessions"]
async fn r7_10_a_running_process_keeps_the_old_role_after_a_rotation(app: Application) {
    let a = process_key("r7a10");
    let app = &app;
    with_tenants("r7_10", "ten", app, vec![a.clone()], |_url| async move {
        let team = Team(a.clone());
        let current = || async {
            Box::pin(tenancy::run(&team, async {
                support::scalar("SELECT current_user::text").await
            }))
            .await
            .unwrap()
        };
        let before = current().await;
        // Another process rotates.
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "r7_10_helper_rotates_in_another_process",
                "--ignored",
                "--exact",
            ])
            .env(TENANT_VAR, &a)
            .env(CENTRAL_VAR, central_for("ten"))
            .output()
            .unwrap();
        assert!(
            child.status.success(),
            "{}",
            String::from_utf8_lossy(&child.stdout)
        );
        let rotated_to = stored_login(&a).await;
        assert_ne!(rotated_to, before, "the other process rotated");
        // Three revalidation intervals later, with a request in each.
        for _ in 0..3 {
            tokio::time::sleep(Duration::from_millis(1200)).await;
            let _ = current().await;
        }
        assert_eq!(
            current().await,
            rotated_to,
            "this process still logs in as `{before}`"
        );
    })
    .await;
}

// R7-11 -----------------------------------------------------------------------------------------

fn r7_11_app() -> Application {
    roles_app("eleven", false, |_| {})
}

/// **R7-11 (low, documentation).** Every tenant role can list every other tenant: database
/// names (which carry tenant keys) in `pg_database` and `pg_stat_database` with their activity
/// counters, role names in `pg_roles`, and other tenants' sessions (database and role, not the
/// query) in `pg_stat_activity`. PostgreSQL shows these to every role; the PostgreSQL page
/// doesn't say so. Safe: tenant A can't see tenant B's database or roles.
#[laravel::test(app = r7_11_app)]
#[ignore = "R7-11: documented, not changed (see the PostgreSQL page's What every tenant role can see): PostgreSQL shows these catalogs to every role"]
async fn r7_11_a_tenant_role_lists_the_other_tenants(app: Application) {
    let (a, b) = (process_key("r7a11"), process_key("r7b11"));
    let app = &app;
    with_tenants("r7_11", "eleven", app, vec![a.clone(), b.clone()], |url| async move {
        let b_database = format!("{PREFIX}{b}");
        let b_login = stored_login(&b).await;
        let mut other = tenant_session(&url, &b).await;
        let mut session = tenant_session(&url, &a).await;
        let seen = raw_text(
            &mut session,
            &format!(
                "SELECT concat_ws(', ', \
                 (SELECT 'pg_database: ' || datname FROM pg_database WHERE datname = '{b_database}'), \
                 (SELECT 'pg_stat_database: ' || xact_commit || ' commits' FROM pg_stat_database WHERE datname = '{b_database}'), \
                 (SELECT 'pg_roles: ' || rolname FROM pg_roles WHERE rolname = '{b_login}'), \
                 (SELECT 'pg_stat_activity: ' || usename || '@' || datname FROM pg_stat_activity WHERE datname = '{b_database}' LIMIT 1))"
            ),
        )
        .await
        .unwrap();
        let _ = raw(&mut other, "SELECT 1").await;
        close(other).await;
        close(session).await;
        assert_eq!(seen, "", "tenant A sees tenant B");
    })
    .await;
}

// R7-12 -----------------------------------------------------------------------------------------

fn r7_12_app() -> Application {
    roles_app("twelve", false, |_| {})
}

/// **R7-12 (low).** The documents say a tenant's role holds "nothing on `tenant_migrations`".
/// Its sequence is granted with every other sequence (`USAGE`, `SELECT`), so the tenant's role
/// can advance the migrations table's id counter. Safe: `nextval` on it is refused.
#[laravel::test(app = r7_12_app)]
async fn r7_12_the_migrations_tables_sequence_is_granted_to_the_tenant(app: Application) {
    let a = process_key("r7a12");
    let app = &app;
    with_tenants("r7_12", "twelve", app, vec![a.clone()], |url| async move {
        let mut session = tenant_session(&url, &a).await;
        let advanced = raw(
            &mut session,
            "SELECT nextval('public.tenant_migrations_id_seq')",
        )
        .await;
        close(session).await;
        assert!(
            advanced.is_err(),
            "the tenant's role advanced tenant_migrations' sequence"
        );
    })
    .await;
}
