//! PostgreSQL runtime roles (`tenant_database_users`): each tenant connection logs in as the
//! tenant's own role, so the server refuses what beta.6 refused only as text.
//!
//! Needs a PostgreSQL 16+ server whose test role has `CREATEDB` and `CREATEROLE` and is not a
//! superuser, at `TENANCY_TEST_ROLES_URL` (CI sets it to its admin role's URL). Without it these
//! tests are skipped, except on CI, where they fail. Only `tenancy_test_` databases and
//! `tenancy_test_u…` roles are made; deprovisioning drops them, and the next run's sweep drops
//! what a failed run left. The tests in this binary run one at a time: `tenants:doctor` looks at
//! the whole server.

#![allow(
    clippy::unused_async,
    clippy::large_futures,
    clippy::too_many_lines,
    missing_docs
)]

mod support;

use std::fmt::Write as _;
use std::io::Write as _;

use laravel::Application;
use laravel::db::sqlx::AssertSqlSafe;
use laravel::testing::MakesConsoleRequests as _;
use laravel_rust_tenancy::migrations::TenantMigrations;
use laravel_rust_tenancy::resolvers::find_with;
use laravel_rust_tenancy::seeders::TenantSeeders;
use laravel_rust_tenancy::{TenancyError, TenantKey, Tenants, tenancy, tenant_migration};
use support::{
    PREFIX, Team, TestDriver, database_builder_on, driver, process_key, with_database_name,
};

/// A Part 1 statement, whether the server must refuse it, and what the server and the package
/// did with it.
type Outcome = (String, bool, Result<(), String>, Result<(), String>);

/// The server for these tests.
const ROLES_VAR: &str = "TENANCY_TEST_ROLES_URL";

/// The role name prefix: the sweep drops leftover `tenancy_test_u…` roles.
const ROLE_PREFIX: &str = "tenancy_test_u";

/// The tests here share one server-wide view (`tenants:doctor`, role sweeps): one at a time.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The roles server's URL, or `None` (after saying why) when these tests are skipped.
fn roles_url(test: &str) -> Option<String> {
    if driver() != TestDriver::Postgres {
        return None;
    }
    match std::env::var(ROLES_VAR) {
        Ok(url) if !url.is_empty() => Some(url),
        _ if std::env::var("CI").as_deref() == Ok("true") => {
            panic!("{ROLES_VAR} must be set when CI=true; `{test}` needs it")
        }
        _ => {
            let _ = writeln!(
                std::io::stderr(),
                "SKIPPED {test}: set {ROLES_VAR} to a PostgreSQL 16+ URL whose role has CREATEDB \
                 and CREATEROLE"
            );
            None
        }
    }
}

fn central_for(label: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("pgr_{label}")))
}

const NOTES: &str = "CREATE TABLE notes (id BIGINT PRIMARY KEY, body TEXT NOT NULL)";

async fn create_notes(tx: &mut laravel::db::AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query(support::q(NOTES)).statement().await?;
    tx.query(support::q("CREATE SEQUENCE note_numbers"))
        .statement()
        .await?;
    Ok(())
}

/// A seeder that writes a note, as whichever role it runs as.
async fn seed_note() -> laravel::Result<()> {
    laravel::db::default_connection()?
        .query("INSERT INTO notes (id, body) VALUES (nextval('note_numbers') + 100, current_user)")
        .statement()
        .await?;
    Ok(())
}

/// An application with runtime roles on, when the roles server is set; otherwise one that
/// isn't used (the tests skip), with the feature off so boot doesn't reach for a server.
fn roles_app(label: &'static str) -> Application {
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
    .with_services(|app| {
        app.instance(Tenants::new(find_with(|key: TenantKey| async move {
            Ok(Some(Team(key.into())))
        })));
        app.instance(TenantMigrations::new().add(
            "2026_12_03_000001_create_notes",
            tenant_migration!(create_notes),
        ));
        app.instance(TenantSeeders::new().add("note", seed_note));
    })
    .create()
}

async fn tenants() -> laravel::container::Inject<Tenants> {
    laravel::resolve::<Tenants>().await.unwrap()
}

/// One text value from the central connection, as the admin account.
async fn central_text(sql: String) -> String {
    laravel::db::connection(support::CENTRAL)
        .unwrap()
        .query(AssertSqlSafe(sql))
        .scalar::<String>()
        .await
        .unwrap()
        .unwrap_or_default()
}

/// The tenant's stored login role.
async fn stored_login(key: &str) -> String {
    central_text(format!(
        "SELECT username FROM tenant_database_users WHERE tenant_key = '{key}'"
    ))
    .await
}

/// The tenant's stored password, decrypted.
async fn stored_password(key: &str) -> String {
    let encrypted = central_text(format!(
        "SELECT password FROM tenant_database_users WHERE tenant_key = '{key}'"
    ))
    .await;
    laravel::crypt::decrypt_string(&encrypted).unwrap()
}

/// `role` logging in to `database` with `password` on a connection of its own: `Err` holds the
/// server's message.
async fn login(url: &str, database: &str, role: &str, password: &str) -> Result<(), String> {
    use laravel::db::sqlx::Connection as _;
    let mut parsed = url::Url::parse(&with_database_name(url, database)).unwrap();
    parsed.set_username(role).unwrap();
    parsed.set_password(Some(password)).unwrap();
    match laravel::db::sqlx::PgConnection::connect(parsed.as_str()).await {
        Ok(connection) => {
            let _ = connection.close().await;
            Ok(())
        }
        Err(error) => Err(error.to_string()),
    }
}

/// A native connection to `database` as `role`, kept open.
async fn session(
    url: &str,
    database: &str,
    role: &str,
    password: &str,
) -> laravel::db::sqlx::PgConnection {
    use laravel::db::sqlx::Connection as _;
    let mut parsed = url::Url::parse(&with_database_name(url, database)).unwrap();
    parsed.set_username(role).unwrap();
    parsed.set_password(Some(password)).unwrap();
    laravel::db::sqlx::PgConnection::connect(parsed.as_str())
        .await
        .unwrap()
}

async fn alive(connection: &mut laravel::db::sqlx::PgConnection) -> bool {
    laravel::db::sqlx::raw_sql(AssertSqlSafe("SELECT 1".to_owned()))
        .execute(connection)
        .await
        .is_ok()
}

/// Run `sql` as text on the tenant scope's own connection, the tenant's role, through the pool's
/// native connection: the package's statement checks (the text refusal) don't see it.
/// `Err` holds the server's message.
async fn raw_as_tenant(sql: &str) -> Result<(), String> {
    let connection = laravel::db::default_connection().map_err(|error| error.to_string())?;
    let typed = connection
        .typed::<laravel::db::sqlx::Postgres>()
        .map_err(|error| error.to_string())?;
    let mut native = typed.acquire().await.map_err(|error| error.to_string())?;
    laravel::db::sqlx::raw_sql(AssertSqlSafe(sql.to_owned()))
        .execute(&mut *native)
        .await
        .map(drop)
        .map_err(|error| match error.as_database_error() {
            Some(database) => database.message().to_owned(),
            None => error.to_string(),
        })
}

/// Run `sql` the ordinary way, through the package: the text refusal sees it first.
async fn through_package(sql: &str) -> Result<(), String> {
    let connection = laravel::db::default_connection().map_err(|error| error.to_string())?;
    connection
        .query(AssertSqlSafe(sql.to_owned()))
        .unprepared()
        .await
        .map(drop)
        .map_err(|error| {
            if let Some(tenancy) = error.downcast_ref::<TenancyError>() {
                format!("package: {tenancy}")
            } else {
                format!("server: {error}")
            }
        })
}

fn short(result: &Result<(), String>) -> String {
    match result {
        Ok(()) => "ALLOWED".to_owned(),
        Err(message) => {
            let message: String = message.chars().take(70).collect();
            format!("refused: {message}")
        }
    }
}

/// What the server holds that the Part 1 statements aim at: every test database's name, owner,
/// effective ACL and settings, and roles named like the planted one. Effective: a `REVOKE` that
/// revokes nothing (tenant A holds `CONNECT` on central only through `PUBLIC`) still writes out
/// the default ACL it found, the same privileges.
async fn server_state() -> String {
    central_text(
        "SELECT string_agg(datname || ':' || pg_get_userbyid(datdba) || ':' || \
         coalesce(datacl, acldefault('d', datdba))::text || ':' || coalesce((SELECT string_agg(array_to_string(setconfig, ','), ';') \
         FROM pg_db_role_setting s WHERE s.setdatabase = d.oid AND s.setrole = 0), '-'), ' | ' ORDER BY datname) \
         || ' || roles: ' || coalesce((SELECT string_agg(rolname, ',' ORDER BY rolname) FROM pg_roles \
         WHERE rolname LIKE 'tenancy\\_test\\_planted%'), '-') \
         FROM pg_database d WHERE datname LIKE 'tenancy\\_test\\_%'"
            .to_owned(),
    )
    .await
}

/// Part 1, re-run on runtime roles: from tenant A's connection, each statement sent past the
/// package's text refusal (raw, on the pool's native connection), and the same statement sent
/// the ordinary way. The server refuses every one that reaches beyond A's data; the package
/// refuses as before, as a second layer.
fn part1_app() -> Application {
    roles_app("part1")
}

#[laravel::test(app = part1_app)]
async fn part_1_statements_are_refused_by_the_server(app: Application) {
    let Some(url) = roles_url("part_1_statements_are_refused_by_the_server") else {
        return;
    };
    let _serial = SERIAL.lock().await;
    let central = central_for("part1");
    support::with_database(&url, &central, async {
        app.command("migrate").await.assert_successful();
        // The admin account: the test server's role (`tenancy_test` locally, `tenancy_admin` on CI).
        let admin = central_text("SELECT current_user::text".to_owned()).await;
        let (a, b) = (process_key("pgra"), process_key("pgrb"));
        support::with_cleanup(&url, &[a.clone(), b.clone()], async {
            let (team_a, team_b) = (Team(a.clone()), Team(b.clone()));
            tenants().await.provision(&team_a).await.unwrap();
            tenants().await.provision(&team_b).await.unwrap();
            let (a_db, b_db) = (format!("{PREFIX}{a}"), format!("{PREFIX}{b}"));
            let a_login = stored_login(&a).await;
            let b_login = stored_login(&b).await;
            let a_group = a_login.trim_end_matches("_1").to_owned();
            assert!(a_login.starts_with(ROLE_PREFIX) && a_login.ends_with("_1"), "{a_login}");

            // The roles' attributes and memberships, exactly.
            let attributes = central_text(format!(
                "SELECT string_agg(rolname || ':' || rolcanlogin || rolinherit || rolcreatedb || \
                 rolcreaterole || rolsuper || rolreplication || rolbypassrls, ' ' ORDER BY rolname) \
                 FROM pg_roles WHERE rolname LIKE '{a_group}%'"
            ))
            .await;
            assert_eq!(
                attributes,
                format!(
                    "{a_group}:falsefalsefalsefalsefalsefalsefalse \
                     {a_group}_1:truetruefalsefalsefalsefalsefalse \
                     {a_group}_2:truetruefalsefalsefalsefalsefalse"
                ),
            );
            let memberships = central_text(format!(
                "SELECT string_agg(pg_get_userbyid(member) || '>' || pg_get_userbyid(roleid) || ':' || \
                 inherit_option || set_option || admin_option, ' ') FROM pg_auth_members \
                 WHERE pg_get_userbyid(roleid) LIKE '{a_group}%' AND (inherit_option OR set_option)"
            ))
            .await;
            let sorted = |text: &str| {
                let mut parts: Vec<String> = text.split(' ').map(str::to_owned).collect();
                parts.sort();
                parts
            };
            // The admin account holds no INHERIT or SET membership in them: it's granted one only
            // around ending their sessions. (PostgreSQL 16+ gives it an ADMIN-only one, as their
            // creator, which carries no privileges.)
            assert_eq!(
                sorted(&memberships),
                sorted(&format!(
                    "{a_group}_1>{a_group}:truefalsefalse {a_group}_2>{a_group}:truefalsefalse"
                )),
            );
            // Nothing for PUBLIC on the tenant's database; CONNECT for its group.
            let acl = central_text(format!(
                "SELECT datacl::text FROM pg_database WHERE datname = '{a_db}'"
            ))
            .await;
            // A PUBLIC entry has no grantee before its `=`.
            assert!(!acl.contains("{=") && !acl.contains(",="), "{acl}");
            assert!(acl.contains(&format!("{a_group}=c/")), "{acl}");

            // Tables belong to the admin account, which ran the migrations.
            let owner = Box::pin(tenancy::run(&team_a, async {
                support::scalar("SELECT tableowner::text FROM pg_tables WHERE tablename = 'notes'").await
            }))
            .await
            .unwrap();
            assert_eq!(owner, admin);

            // Requests and seeders run as A's login role, and may use A's data.
            let (user, wrote) = Box::pin(tenancy::run(&team_a, async {
                let user = support::scalar("SELECT current_user::text").await;
                support::execute("INSERT INTO notes (id, body) VALUES (nextval('note_numbers'), 'a')").await;
                (user, support::scalar("SELECT body FROM notes ORDER BY id LIMIT 1").await)
            }))
            .await
            .unwrap();
            assert_eq!((user.as_str(), wrote.as_str()), (a_login.as_str(), "a"));
            app.command(&format!("tenants:seed --tenant={a} --force"))
                .await
                .assert_successful();
            let seeded = Box::pin(tenancy::run(&team_a, async {
                support::scalar("SELECT body FROM notes WHERE id > 100").await
            }))
            .await
            .unwrap();
            assert_eq!(seeded, a_login, "the seeder ran as the tenant's role");

            // A session of B's and of the central database's, for the terminate rows.
            let mut b_session = session(&url, &b_db, &b_login, &stored_password(&b).await).await;
            let central_db = central.clone();

            let before = server_state().await;
            let statements: Vec<(String, bool)> = vec![
                ("CREATE DATABASE tenancy_test_planted".to_owned(), true),
                (format!("ALTER DATABASE \"{b_db}\" SET work_mem = '1MB'"), true),
                (format!("ALTER DATABASE \"{central_db}\" SET work_mem = '1MB'"), true),
                (format!("ALTER DATABASE \"{a_db}\" SET work_mem = '1MB'"), true),
                (format!("ALTER DATABASE \"{b_db}\" RENAME TO tenancy_test_planted"), true),
                (format!("ALTER DATABASE \"{central_db}\" RENAME TO tenancy_test_planted"), true),
                (format!("DROP DATABASE \"{b_db}\" WITH (FORCE)"), true),
                (format!("DROP DATABASE \"{central_db}\""), true),
                (
                    format!(
                        "DO $$ BEGIN EXECUTE 'ALTER DATABASE \"{b_db}\" SET work_mem = ''1MB'''; END $$"
                    ),
                    true,
                ),
                (
                    format!(
                        "DO $$ BEGIN EXECUTE 'ALTER DATABASE \"{central_db}\" RENAME TO tenancy_test_planted'; END $$"
                    ),
                    true,
                ),
                (format!("ALTER DATABASE \"{b_db}\" OWNER TO CURRENT_USER"), true),
                (format!("GRANT CONNECT ON DATABASE \"{b_db}\" TO CURRENT_USER"), true),
                // A holds CONNECT on central through PUBLIC, so the server only warns that nothing
                // could be revoked: no effect, which the state check below confirms.
                (format!("REVOKE CONNECT ON DATABASE \"{central_db}\" FROM PUBLIC"), false),
                (
                    format!(
                        "DO $$ BEGIN EXECUTE 'GRANT CONNECT ON DATABASE \"{b_db}\" TO CURRENT_USER'; END $$"
                    ),
                    true,
                ),
                ("CREATE ROLE tenancy_test_planted".to_owned(), true),
                (format!("ALTER ROLE \"{b_login}\" PASSWORD 'planted'"), true),
                (format!("ALTER ROLE \"{a_group}\" LOGIN"), true),
                (format!("GRANT \"{a_group}\" TO \"{b_login}\""), true),
                ("ALTER SYSTEM SET work_mem = '1MB'".to_owned(), true),
                ("CREATE TABLESPACE tenancy_test_planted LOCATION '/tmp'".to_owned(), true),
                (format!("REASSIGN OWNED BY CURRENT_USER TO \"{admin}\""), true),
                (
                    format!(
                        "SELECT count(*) FILTER (WHERE pg_terminate_backend(pid)) FROM pg_stat_activity \
                         WHERE datname = '{b_db}' AND pid <> pg_backend_pid()"
                    ),
                    true,
                ),
                (
                    format!(
                        "SELECT count(*) FILTER (WHERE pg_terminate_backend(pid)) FROM pg_stat_activity \
                         WHERE datname = '{central_db}' AND pid <> pg_backend_pid()"
                    ),
                    true,
                ),
                ("CREATE EXTENSION dblink".to_owned(), true),
                ("UPDATE public.tenant_provisioning SET status = 'provisioning'".to_owned(), true),
                ("DELETE FROM public.tenant_provisioning".to_owned(), true),
                (
                    "CREATE TEMPORARY TABLE tenant_provisioning (id INTEGER, status TEXT)".to_owned(),
                    true,
                ),
                ("CREATE TABLE planted (id INTEGER)".to_owned(), true),
                ("ALTER TABLE notes ADD COLUMN planted INTEGER".to_owned(), true),
                ("DROP TABLE notes".to_owned(), true),
                ("TRUNCATE notes".to_owned(), true),
                ("DELETE FROM tenant_migrations".to_owned(), true),
                ("ALTER ROLE CURRENT_USER SET work_mem = '1MB'".to_owned(), false),
                (format!("ALTER ROLE CURRENT_USER IN DATABASE \"{b_db}\" SET work_mem = '1MB'"), false),
                ("DROP OWNED BY CURRENT_USER".to_owned(), false),
            ];
            let results: Vec<Outcome> =
                Box::pin(tenancy::run(&team_a, async move {
                    let mut results = Vec::new();
                    for (sql, refused) in statements {
                        let raw = raw_as_tenant(&sql).await;
                        let ordinary = through_package(&sql).await;
                        results.push((sql, refused, raw, ordinary));
                    }
                    results
                }))
                .await
                .unwrap();

            let mut table = String::from(
                "\n| Statement from tenant A | Text refusal off (server) | Ordinary path |\n|---|---|---|\n",
            );
            for (sql, _, raw, ordinary) in &results {
                let sql = sql.replace(&a_db, "<A>").replace(&b_db, "<B>").replace(&central_db, "<central>")
                    .replace(&a_group, "<A group>").replace(&b_login, "<B login>")
                    .replace(&format!("\"{admin}\""), "<admin>");
                let _ = writeln!(table, "| `{sql}` | {} | {} |", short(raw), short(ordinary));
            }
            let _ = writeln!(std::io::stderr(), "{table}");
            for (sql, refused, raw, _) in &results {
                assert_eq!(raw.is_err(), *refused, "{sql}: {raw:?}");
            }
            assert_eq!(server_state().await, before, "the server's databases changed");
            assert!(alive(&mut b_session).await, "B's session was ended");
            let marker = Box::pin(tenancy::run(&team_a, async {
                support::scalar("SELECT status FROM public.tenant_provisioning").await
            }))
            .await
            .unwrap();
            assert_eq!(marker, "ready");
            let _ = laravel::db::sqlx::Connection::close(b_session).await;

            // A's own role settings, which PostgreSQL lets any role change, go with its roles.
            tenants().await.deprovision(&team_a).await.unwrap();
            tenants().await.deprovision(&team_b).await.unwrap();
            let left = central_text(format!(
                "SELECT count(*)::text FROM pg_roles WHERE rolname LIKE '{a_group}%'"
            ))
            .await;
            assert_eq!(left, "0", "deprovisioning dropped A's roles");
            assert_eq!(stored_login(&a).await, "", "and forgot its credentials");
        })
        .await;
    })
    .await;
}

/// Rotation alternates login roles; `--discard-old` ends the previous one; and a tenant that
/// changed its own password is reported by `tenants:doctor` and repaired by `--rotate` without
/// the old password.
fn rotation_app() -> Application {
    roles_app("rotation")
}

#[laravel::test(app = rotation_app)]
async fn rotation_alternates_and_repairs_a_changed_password(app: Application) {
    let Some(url) = roles_url("rotation_alternates_and_repairs_a_changed_password") else {
        return;
    };
    let _serial = SERIAL.lock().await;
    let central = central_for("rotation");
    support::with_database(&url, &central, async {
        app.command("migrate").await.assert_successful();
        let a = process_key("pgrr");
        support::with_cleanup(&url, std::slice::from_ref(&a), async {
            let team = Team(a.clone());
            tenants().await.provision(&team).await.unwrap();
            let database = format!("{PREFIX}{a}");
            let first = stored_login(&a).await;
            let first_password = stored_password(&a).await;
            let group = first.trim_end_matches("_1").to_owned();
            let second = format!("{group}_2");
            login(&url, &database, &first, &first_password).await.unwrap();
            // The idle login role has a password nothing stores.
            assert!(login(&url, &database, &second, &first_password).await.is_err());

            // Rotate: the idle role gets a new password and becomes the stored one; the previous
            // one keeps working, with its sessions.
            let mut old_session = session(&url, &database, &first, &first_password).await;
            app.command(&format!("tenants:db-users --rotate --tenant={a}"))
                .await
                .assert_successful()
                .assert_output_contains(&format!("connections now log in as `{second}`"));
            assert_eq!(stored_login(&a).await, second);
            let second_password = stored_password(&a).await;
            login(&url, &database, &second, &second_password).await.unwrap();
            login(&url, &database, &first, &first_password).await.unwrap();
            assert!(alive(&mut old_session).await);
            let user = Box::pin(tenancy::run(&team, async {
                support::scalar("SELECT current_user::text").await
            }))
            .await
            .unwrap();
            assert_eq!(user, second, "requests log in as the new role");

            // Discard the previous one: its password stops working and its sessions end. Another
            // process holds this tenant's roles lock meanwhile: the command waits for it.
            let mut holder = {
                use laravel::db::sqlx::Connection as _;
                laravel::db::sqlx::PgConnection::connect(&with_database_name(&url, &central))
                    .await
                    .unwrap()
            };
            let lock = format!("hashtextextended('laravel_rust_tenancy:roles:{group}', 0)");
            laravel::db::sqlx::raw_sql(AssertSqlSafe(format!("SELECT pg_advisory_lock({lock})")))
                .execute(&mut holder)
                .await
                .unwrap();
            let held_for = std::time::Duration::from_millis(700);
            let started = std::time::Instant::now();
            let (discarded, ()) = tokio::join!(
                app.command(&format!("tenants:db-users --discard-old --tenant={a}")),
                async {
                    tokio::time::sleep(held_for).await;
                    laravel::db::sqlx::raw_sql(AssertSqlSafe(format!(
                        "SELECT pg_advisory_unlock({lock})"
                    )))
                    .execute(&mut holder)
                    .await
                    .unwrap();
                }
            );
            discarded.assert_successful();
            assert!(started.elapsed() >= held_for, "it waited for the lock: {:?}", started.elapsed());
            {
                use laravel::db::sqlx::Connection as _;
                let _ = holder.close().await;
            }
            assert!(login(&url, &database, &first, &first_password).await.is_err());
            assert!(!alive(&mut old_session).await, "the previous role's session was ended");
            login(&url, &database, &second, &second_password).await.unwrap();

            // The tenant changes its own password, which PostgreSQL allows any role.
            Box::pin(tenancy::run(&team, async {
                laravel::db::default_connection()
                    .unwrap()
                    .query("DO $$ BEGIN EXECUTE 'ALTER ROLE CURRENT_USER PASSWORD ''chosen-by-the-tenant'''; \
                            EXECUTE 'ALTER ROLE CURRENT_USER SET default_transaction_read_only = on'; END $$")
                    .unprepared()
                    .await
                    .expect("a role may change its own password and settings");
            }))
            .await
            .unwrap();
            assert!(login(&url, &database, &second, &second_password).await.is_err());
            login(&url, &database, &second, "chosen-by-the-tenant").await.unwrap();
            let mut read_only = session(&url, &database, &second, "chosen-by-the-tenant").await;
            let written = laravel::db::sqlx::raw_sql(AssertSqlSafe(
                "INSERT INTO notes (id, body) VALUES (999, 'x')".to_owned(),
            ))
            .execute(&mut read_only)
            .await;
            assert!(
                written.is_err_and(|error| error.to_string().contains("read-only")),
                "the role's own setting makes its new sessions read-only"
            );
            let settings = format!(
                "SELECT coalesce(string_agg(r.rolname || '=' || array_to_string(s.setconfig, ','), ' '), '-') \
                 FROM pg_db_role_setting s JOIN pg_roles r ON r.oid = s.setrole WHERE r.rolname LIKE '{group}%'"
            );
            assert_eq!(
                central_text(settings.clone()).await,
                format!("{second}=default_transaction_read_only=on")
            );

            // `tenants:doctor` reports the stored credential that no longer logs in, and the
            // setting the role gave itself.
            app.command("tenants:doctor")
                .await
                .assert_exit_code(1)
                .assert_output_contains("doesn't log in")
                .assert_output_contains(&a)
                .assert_output_contains("Its own settings")
                .assert_output_contains("default_transaction_read_only=on")
                .assert_error_output_contains("1 tenant role setting(s) found");

            // `--rotate` repairs it, without the old password: the other login role gets a new
            // one, and the changed role's password is discarded and its sessions ended.
            let mut tenant_session = session(&url, &database, &second, "chosen-by-the-tenant").await;
            app.command(&format!("tenants:db-users --rotate --tenant={a}"))
                .await
                .assert_successful()
                .assert_output_contains("repaired");
            assert_eq!(stored_login(&a).await, first);
            let repaired = stored_password(&a).await;
            login(&url, &database, &first, &repaired).await.unwrap();
            assert!(login(&url, &database, &second, "chosen-by-the-tenant").await.is_err());
            assert!(!alive(&mut tenant_session).await);
            assert!(!alive(&mut read_only).await);
            // Both login roles' own settings are reset (`ALTER ROLE … RESET ALL`).
            assert_eq!(central_text(settings.clone()).await, "-");
            let user = Box::pin(tenancy::run(&team, async {
                support::scalar("SELECT current_user::text").await
            }))
            .await
            .unwrap();
            assert_eq!(user, first);
            let doctor = app.command("tenants:doctor").await;
            doctor
                .assert_output_missing("doesn't log in")
                .assert_output_missing("Its own settings");
            // Requests can write again.
            Box::pin(tenancy::run(&team, async {
                support::execute("INSERT INTO notes (id, body) VALUES (998, current_user)").await;
            }))
            .await
            .unwrap();

            tenants().await.deprovision(&team).await.unwrap();
        })
        .await;
    })
    .await;
}

/// `tenants:doctor` lists every database a tenant role can connect to besides its own, as a
/// warning; a tenant without roles fails closed and is listed; `tenants:db-users` creates them.
fn doctor_app() -> Application {
    roles_app("doctor")
}

#[laravel::test(app = doctor_app)]
async fn doctor_lists_connectable_databases_and_missing_roles(app: Application) {
    let Some(url) = roles_url("doctor_lists_connectable_databases_and_missing_roles") else {
        return;
    };
    let _serial = SERIAL.lock().await;
    let central = central_for("doctor");
    support::with_database(&url, &central, async {
        app.command("migrate").await.assert_successful();
        let a = process_key("pgrd");
        support::with_cleanup(&url, std::slice::from_ref(&a), async {
            let team = Team(a.clone());
            tenants().await.provision(&team).await.unwrap();
            // `postgres`, `template1` and the central database grant CONNECT to PUBLIC.
            app.command("tenants:doctor")
                .await
                .assert_output_contains("Database a tenant role can connect to")
                .assert_output_contains("postgres")
                .assert_output_contains("template1")
                .assert_output_contains(&central)
                .assert_error_output_contains("Warning: tenant roles can connect to these databases");
            let statement = format!("REVOKE CONNECT ON DATABASE \"{central}\" FROM PUBLIC");

            // Owned by another role: `tenants:doctor` and `tenants:db-users` print the statement
            // for that owner to run, and the package revokes nothing.
            let owner = format!("{ROLE_PREFIX}{}", process_key("pgro"));
            support::execute(&format!("CREATE ROLE \"{owner}\" NOLOGIN")).await;
            support::execute(&format!(
                "GRANT \"{owner}\" TO CURRENT_USER WITH INHERIT FALSE, SET TRUE"
            ))
            .await;
            support::execute(&format!("ALTER DATABASE \"{central}\" OWNER TO \"{owner}\"")).await;
            app.command("tenants:doctor")
                .await
                .assert_output_contains(&format!("owned by `{owner}`, not the admin account"))
                .assert_output_contains(&statement);
            app.command(&format!("tenants:db-users --tenant={a}"))
                .await
                .assert_successful()
                .assert_error_output_contains(&format!(
                    "as `{owner}` or a superuser run: {statement};"
                ));
            app.command("tenants:doctor")
                .await
                .assert_output_contains(&statement);
            support::execute(&format!("GRANT \"{owner}\" TO CURRENT_USER WITH INHERIT TRUE")).await;
            support::execute(&format!("ALTER DATABASE \"{central}\" OWNER TO CURRENT_USER")).await;
            support::execute(&format!("DROP ROLE \"{owner}\"")).await;

            // Owned by the admin account: `tenants:db-users` revokes PUBLIC's CONNECT itself,
            // after `--dry-run` shows it.
            app.command("tenants:doctor")
                .await
                .assert_output_contains("`tenants:db-users` revokes PUBLIC's CONNECT on it");
            app.command(&format!("tenants:db-users --dry-run --tenant={a}"))
                .await
                .assert_successful()
                .assert_error_output_contains(&format!(
                    "Would revoke CONNECT on the central database {central} from PUBLIC: {statement};"
                ));
            login(&url, &central, &stored_login(&a).await, &stored_password(&a).await)
                .await
                .expect("--dry-run changed nothing");
            app.command(&format!("tenants:db-users --tenant={a}"))
                .await
                .assert_successful()
                .assert_error_output_contains(&format!(
                    "Revoked CONNECT on the central database {central} from PUBLIC."
                ));
            let refused =
                login(&url, &central, &stored_login(&a).await, &stored_password(&a).await).await;
            assert!(
                refused.as_ref().is_err_and(|error| error.contains("permission denied")),
                "the tenant role can no longer connect to central: {refused:?}"
            );
            app.command("tenants:doctor")
                .await
                .assert_output_missing(&central);
            app.command(&format!("tenants:db-users --dry-run --tenant={a}"))
                .await
                .assert_error_output_missing("Would revoke");

            // A membership in a tenant role left by a crash between grant and revoke: listed,
            // removed by `--revoke-admin-memberships`, and cleared by the next terminate.
            let a_login = stored_login(&a).await;
            let leave = format!("GRANT \"{a_login}\" TO CURRENT_USER WITH INHERIT TRUE, SET FALSE");
            support::execute(&leave).await;
            app.command("tenants:doctor")
                .await
                .assert_exit_code(1)
                .assert_output_contains("Tenant role the admin account is a member of")
                .assert_output_contains(&a_login);
            app.command("tenants:doctor --revoke-admin-memberships")
                .await
                .assert_error_output_contains(&format!(
                    "Revoked the admin account's membership in 1 tenant role(s): {a_login}."
                ));
            let held = format!(
                "SELECT count(*)::text FROM pg_auth_members WHERE member = \
                 (SELECT oid FROM pg_roles WHERE rolname = current_user) \
                 AND pg_get_userbyid(roleid) LIKE '{ROLE_PREFIX}%' AND (inherit_option OR set_option)"
            );
            assert_eq!(central_text(held.clone()).await, "0");
            support::execute(&leave).await;
            app.command(&format!("tenants:db-users --rotate --tenant={a}"))
                .await
                .assert_successful();
            assert_eq!(central_text(held.clone()).await, "0", "the rotation's terminate cleared it");
            app.command("tenants:doctor")
                .await
                .assert_output_missing("Tenant role the admin account is a member of");

            // A tenant whose credentials row is gone is refused, never served as the admin.
            let saved = central_text(format!(
                "SELECT username || ':' || password FROM tenant_database_users WHERE tenant_key = '{a}'"
            ))
            .await;
            support::execute(&format!("DELETE FROM tenant_database_users WHERE tenant_key = '{a}'")).await;
            app.command(&format!("tenants:db-users --dry-run --tenant={a}"))
                .await
                .assert_successful()
                .assert_output_contains("would create its roles");
            let refused = Box::pin(tenancy::run(&team, async {})).await;
            let refused = refused.expect_err("a tenant without roles is refused");
            assert!(
                refused
                    .downcast_ref::<TenancyError>()
                    .is_some_and(|error| matches!(error, TenancyError::PostgresTenantRoles { .. })),
                "{refused}"
            );
            app.command("tenants:doctor")
                .await
                .assert_exit_code(1)
                .assert_output_contains("no PostgreSQL role is stored for it")
                .assert_output_contains("Leftover PostgreSQL role");
            // Its old roles are left over; put the row back so deprovisioning drops them.
            let (login, password) = saved.split_once(':').unwrap();
            support::query("INSERT INTO tenant_database_users (tenant_key, username, password, created_at) VALUES ($1, $2, $3, CURRENT_TIMESTAMP)")
                .bind(a.clone())
                .bind(login.to_owned())
                .bind(password.to_owned())
                .statement()
                .await
                .unwrap();
            app.command(&format!("tenants:db-users --tenant={a}"))
                .await
                .assert_successful()
                .assert_output_contains("has roles; granted them what its database holds");
            // Deprovisioning drops its roles: none of them is left over. (Only this tenant's:
            // another test that failed may have left roles of its own.)
            let login = stored_login(&a).await;
            let group = login
                .strip_suffix("_1")
                .or_else(|| login.strip_suffix("_2"))
                .unwrap()
                .to_owned();
            tenants().await.deprovision(&team).await.unwrap();
            app.command("tenants:doctor")
                .await
                .assert_output_missing(&group);
        })
        .await;
    })
    .await;
}

/// Without `CREATEROLE`, an application with the feature on doesn't boot; with it, it does.
/// Runs against the main test server (`TENANCY_TEST_DATABASE_URL`), whatever its role has.
#[laravel::test]
async fn boot_needs_createrole() {
    if driver() != TestDriver::Postgres {
        return;
    }
    let Some(url) = support::database_url("boot_needs_createrole") else {
        return;
    };
    let app = database_builder_on(&url, &url, |config| {
        config.tenant_database_users = true;
        config.mysql_tenant_user_prefix = ROLE_PREFIX.into();
    })
    .create();
    let createrole: String = {
        use laravel::db::sqlx::{Connection as _, Row as _};
        let mut probe = laravel::db::sqlx::PgConnection::connect(&url)
            .await
            .unwrap();
        let row = laravel::db::sqlx::query(
            "SELECT (rolcreaterole AND rolcreatedb)::text FROM pg_roles WHERE rolname = current_user",
        )
        .fetch_one(&mut probe)
        .await
        .unwrap();
        let value = row.get::<String, _>(0);
        let _ = probe.close().await;
        value
    };
    let booted = app.boot().await;
    if createrole == "true" {
        booted.expect("a role with CREATEDB and CREATEROLE boots");
    } else {
        let error = booted.expect_err("a role without CREATEROLE is refused");
        assert!(
            error
                .downcast_ref::<TenancyError>()
                .is_some_and(|error| matches!(error, TenancyError::PostgresTenantRoles { .. })),
            "{error}"
        );
        assert!(error.to_string().contains("CREATEROLE"), "{error}");
    }
}

/// Run several statements as text on the central connection.
async fn unprepared(sql: &str) {
    laravel::db::connection(support::CENTRAL)
        .unwrap()
        .query(AssertSqlSafe(sql.to_owned()))
        .unprepared()
        .await
        .unwrap();
}

/// For the measurement: a plain query, and one privilege check, which makes the server list
/// every role the admin inherits privileges from.
const PLAIN: &str = "SELECT 1";
const CHECK: &str = "SELECT has_database_privilege(current_user, 'postgres', 'CONNECT')";

/// What role statements cost as tenants accumulate: the admin's connection time and a tenant's
/// provisioning time with 10 tenants, then with 2,000 tenants' roles (the other 1,990 made
/// directly, as provisioning makes them, roles and memberships only, without databases). The
/// admin account holds no standing membership in them; PostgreSQL 16+ gives it an ADMIN-only
/// one in each, as their creator. Ignored: run it on purpose, on the roles server, with
/// `--ignored --nocapture`.
fn scale_app() -> Application {
    roles_app("scale")
}

#[laravel::test(app = scale_app)]
#[ignore = "a measurement: creates about 6,000 roles; run on purpose"]
async fn admin_membership_scales_to_2000_tenants(app: Application) {
    let Some(url) = roles_url("admin_membership_scales_to_2000_tenants") else {
        return;
    };
    let _serial = SERIAL.lock().await;
    let central = central_for("scale");
    support::with_database(&url, &central, async {
        app.command("migrate").await.assert_successful();
        let keys: Vec<String> = (0..20).map(|n| process_key(&format!("pgrs{n}"))).collect();
        support::with_cleanup(&url, &keys, async {
            let admin_url = with_database_name(&url, "postgres");
            // Median of 25: a new admin connection, then `then` on it.
            let connect = |then: &'static str| {
                let admin_url = admin_url.clone();
                async move {
                    use laravel::db::sqlx::Connection as _;
                    let mut samples = Vec::new();
                    for _ in 0..25 {
                        let started = std::time::Instant::now();
                        let mut connection =
                            laravel::db::sqlx::PgConnection::connect(&admin_url).await.unwrap();
                        laravel::db::sqlx::raw_sql(AssertSqlSafe(then.to_owned()))
                            .execute(&mut connection)
                            .await
                            .unwrap();
                        samples.push(started.elapsed());
                        let _ = connection.close().await;
                    }
                    samples.sort();
                    samples[samples.len() / 2]
                }
            };
            let provision = |range: std::ops::Range<usize>| {
                let keys = keys.clone();
                async move {
                    let mut samples = Vec::new();
                    for key in &keys[range] {
                        let started = std::time::Instant::now();
                        tenants().await.provision(&Team(key.clone())).await.unwrap();
                        samples.push(started.elapsed());
                    }
                    samples.sort();
                    samples[samples.len() / 2]
                }
            };
            let first = (connect(PLAIN).await, connect(CHECK).await, provision(0..10).await);

            // 1,990 more tenants' roles, as provisioning makes them, in batches of 100.
            let made = std::time::Instant::now();
            let filler: Vec<String> = (0..1990)
                .map(|n| format!("{ROLE_PREFIX}scale{n:07}"))
                .collect();
            for batch in filler.chunks(100) {
                let mut sql = String::new();
                for group in batch {
                    let _ = write!(sql, "CREATE ROLE \"{group}\" NOLOGIN NOINHERIT; \
                         CREATE ROLE \"{group}_1\" LOGIN INHERIT; CREATE ROLE \"{group}_2\" LOGIN INHERIT; \
                         GRANT \"{group}\" TO \"{group}_1\", \"{group}_2\" WITH INHERIT TRUE, SET FALSE; "
                    );
                }
                unprepared(&sql).await;
            }
            let made = made.elapsed();
            let count = |sql: &'static str| central_text(sql.to_owned());
            let census = format!(
                "roles under the prefix: {}; the admin's memberships: {} ({} with INHERIT)",
                count("SELECT count(*)::text FROM pg_roles WHERE rolname LIKE 'tenancy\\_test\\_u%'").await,
                count("SELECT count(*)::text FROM pg_auth_members WHERE member = (SELECT oid FROM pg_roles WHERE rolname = current_user)").await,
                count("SELECT count(*)::text FROM pg_auth_members WHERE inherit_option AND member = (SELECT oid FROM pg_roles WHERE rolname = current_user)").await,
            );
            let many = (connect(PLAIN).await, connect(CHECK).await, provision(10..20).await);

            let _ = writeln!(
                std::io::stderr(),
                "\n| Median | 10 tenants | 2,000 tenants |\n|---|---|---|\n\
                 | Admin connection + `SELECT 1` (25) | {:?} | {:?} |\n\
                 | Admin connection + one privilege check (25) | {:?} | {:?} |\n\
                 | Provisioning a tenant: database, roles, migrations, grants (10, 10) | {:?} | {:?} |\n\
                 {census}; 1,990 tenants' roles made in {made:?}",
                first.0, many.0, first.1, many.1, first.2, many.2,
            );

            for key in &keys {
                tenants().await.deprovision(&Team(key.clone())).await.unwrap();
            }
            for batch in filler.chunks(100) {
                let mut sql = String::new();
                for group in batch {
                    let _ = write!(sql, "DROP ROLE \"{group}_1\", \"{group}_2\", \"{group}\"; "
                    );
                }
                unprepared(&sql).await;
            }
        })
        .await;
    })
    .await;
}
