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
    roles_app_with(label, &[], |_| {})
}

/// [`roles_app`], with `configure` applied, and a directory that lists the tenants `listed`
/// (each through [`process_key`]) for commands run without `--tenant`.
fn roles_app_with(
    label: &'static str,
    listed: &[&str],
    configure: impl FnOnce(&mut laravel_rust_tenancy::TenancyConfig) + 'static,
) -> Application {
    let url = std::env::var(ROLES_VAR)
        .ok()
        .filter(|url| !url.is_empty() && driver() == TestDriver::Postgres);
    let on = url.is_some();
    let url = url.unwrap_or_else(support::unreachable_url);
    let listed: std::sync::Arc<Vec<String>> =
        std::sync::Arc::new(listed.iter().map(|label| process_key(label)).collect());
    database_builder_on(
        &url,
        &with_database_name(&url, &central_for(label)),
        move |config| {
            config.tenant_database_users = on;
            config.tenant_user_prefix = ROLE_PREFIX.into();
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
    .with_migrations(laravel_rust_tenancy::tenant_users::migrations())
    .with_services(move |app| {
        app.instance(Tenants::new(
            find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) }).chunk_with(
                move |after: Option<TenantKey>, limit: std::num::NonZeroUsize| {
                    let listed = std::sync::Arc::clone(&listed);
                    async move {
                        let mut keys: Vec<String> = listed
                            .iter()
                            .filter(|key| {
                                after
                                    .as_ref()
                                    .is_none_or(|after| key.as_str() > after.as_str())
                            })
                            .cloned()
                            .collect();
                        keys.sort();
                        Ok(keys.into_iter().take(limit.get()).map(Team).collect())
                    }
                },
            ),
        ));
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
                // Refused since 0.2.0-beta.8: provisioning closes the central database, so A holds
                // no privilege on it to revoke.
                (format!("REVOKE CONNECT ON DATABASE \"{central_db}\" FROM PUBLIC"), true),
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
/// changed its own password is reported by `tenants:doctor`, refused by `--rotate`, and repaired
/// by `--rotate --repair` without the old password.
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
            // process holds this tenant's roles lock meanwhile, a row of the central
            // `tenant_database_user_locks`: the command waits for it.
            let mut holder = {
                use laravel::db::sqlx::Connection as _;
                laravel::db::sqlx::PgConnection::connect(&with_database_name(&url, &central))
                    .await
                    .unwrap()
            };
            laravel::db::sqlx::raw_sql(AssertSqlSafe(format!(
                "BEGIN; INSERT INTO tenant_database_user_locks (name) VALUES ('roles:{a}') \
                 ON CONFLICT (name) DO NOTHING; \
                 SELECT name FROM tenant_database_user_locks WHERE name = 'roles:{a}' FOR UPDATE"
            )))
            .execute(&mut holder)
            .await
            .unwrap();
            let held_for = std::time::Duration::from_millis(700);
            let started = std::time::Instant::now();
            let ((discarded, took), ()) = tokio::join!(
                async {
                    let discarded =
                        app.command(&format!("tenants:db-users --discard-old --tenant={a}")).await;
                    (discarded, started.elapsed())
                },
                async {
                    tokio::time::sleep(held_for).await;
                    laravel::db::sqlx::raw_sql("COMMIT")
                        .execute(&mut holder)
                        .await
                        .unwrap();
                }
            );
            discarded.assert_successful();
            assert!(took >= held_for, "it waited for the lock: {took:?}");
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

            // Plain `--rotate` refuses, names `--rotate --repair`, and changes nothing.
            app.command(&format!("tenants:db-users --rotate --tenant={a}"))
                .await
                .assert_exit_code(1)
                .assert_error_output_contains("--rotate --repair")
                .assert_error_output_contains("nothing was changed");
            assert_eq!(stored_login(&a).await, second);
            assert_eq!(central_text(settings.clone()).await, format!("{second}=default_transaction_read_only=on"));

            // `--rotate --repair` repairs it, without the old password: the other login role gets
            // a new one, and the changed role's password is discarded and its sessions ended.
            let mut tenant_session = session(&url, &database, &second, "chosen-by-the-tenant").await;
            app.command(&format!("tenants:db-users --rotate --repair --tenant={a}"))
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
            // `postgres` and `template1` grant CONNECT to PUBLIC; provisioning closed the central
            // database (0.2.0-beta.8).
            app.command("tenants:doctor")
                .await
                .assert_output_contains("Database a tenant role can connect to")
                .assert_output_contains("postgres")
                .assert_output_contains("template1")
                .assert_output_missing(&central)
                .assert_error_output_contains("Warning: tenant roles can connect to these databases");
            let statement = format!("REVOKE CONNECT ON DATABASE \"{central}\" FROM PUBLIC");
            // Opened again, as a central database made before beta.8 is.
            support::execute(&format!("GRANT CONNECT ON DATABASE \"{central}\" TO PUBLIC")).await;
            app.command("tenants:doctor").await.assert_output_contains(&central);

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
        config.tenant_user_prefix = ROLE_PREFIX.into();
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

// 0.1.0-beta.7, after the seventh review --------------------------------------------------------

/// Every mode `LOCK TABLE` takes.
const LOCK_MODES: [&str; 8] = [
    "ACCESS SHARE",
    "ROW SHARE",
    "ROW EXCLUSIVE",
    "SHARE UPDATE EXCLUSIVE",
    "SHARE",
    "SHARE ROW EXCLUSIVE",
    "EXCLUSIVE",
    "ACCESS EXCLUSIVE",
];

/// Run `sql` as text on `connection`; `Err` holds the server's message.
async fn raw_on(connection: &mut laravel::db::sqlx::PgConnection, sql: &str) -> Result<(), String> {
    laravel::db::sqlx::raw_sql(AssertSqlSafe(sql.to_owned()))
        .execute(connection)
        .await
        .map(drop)
        .map_err(|error| match error.as_database_error() {
            Some(database) => database.message().to_owned(),
            None => error.to_string(),
        })
}

/// A native connection as the admin account (the roles server's role) to `database`, named
/// `application` in `pg_stat_activity`.
async fn admin_session(
    url: &str,
    database: &str,
    application: &str,
) -> laravel::db::sqlx::PgConnection {
    use laravel::db::sqlx::Connection as _;
    let mut parsed = url::Url::parse(&with_database_name(url, database)).unwrap();
    parsed
        .query_pairs_mut()
        .append_pair("application_name", application);
    laravel::db::sqlx::PgConnection::connect(parsed.as_str())
        .await
        .unwrap()
}

/// The stored login role's own session in `key`'s database.
async fn tenant_session(url: &str, key: &str) -> laravel::db::sqlx::PgConnection {
    session(
        url,
        &format!("{PREFIX}{key}"),
        &stored_login(key).await,
        &stored_password(key).await,
    )
    .await
}

/// The tenant's role can't lock `public.tenant_migration_lock` in any mode, or touch the
/// package's other tables beyond reading the marker.
async fn assert_package_objects_refused(url: &str, key: &str, stage: &str) {
    let mut tenant = tenant_session(url, key).await;
    for mode in LOCK_MODES {
        let locked = raw_on(
            &mut tenant,
            &format!("BEGIN; LOCK TABLE public.tenant_migration_lock IN {mode} MODE"),
        )
        .await;
        let _ = raw_on(&mut tenant, "ROLLBACK").await;
        assert!(
            locked
                .as_ref()
                .is_err_and(|error| error.contains("permission denied")),
            "{stage}: the tenant's role locked the migration lock table IN {mode} MODE: {locked:?}"
        );
    }
    for sql in [
        "SELECT * FROM public.tenant_migration_lock",
        "SELECT * FROM tenant_migrations",
        "SELECT nextval('public.tenant_migrations_id_seq')",
        "SELECT setval('public.tenant_migrations_id_seq', 1)",
        "UPDATE public.tenant_provisioning SET status = status",
        "LOCK TABLE tenant_migrations IN ACCESS SHARE MODE",
    ] {
        let _ = raw_on(&mut tenant, "ROLLBACK").await;
        let done = raw_on(&mut tenant, &format!("BEGIN; {sql}")).await;
        let _ = raw_on(&mut tenant, "ROLLBACK").await;
        assert!(done.is_err(), "{stage}: the tenant's role ran `{sql}`");
    }
    raw_on(&mut tenant, "SELECT status FROM public.tenant_provisioning")
        .await
        .unwrap_or_else(|error| panic!("{stage}: the marker isn't readable: {error}"));
    let _ = laravel::db::sqlx::Connection::close(tenant).await;
}

fn locks_app() -> Application {
    roles_app_with("locks", &["pglk"], |config| {
        config.migration_lock_timeout = std::time::Duration::from_secs(2);
    })
}

/// R7-2, R7-5, R7-12: the migration lock is a table the tenant's role can't lock in any mode,
/// after a migration run and after `tenants:db-users` for every tenant; no grant or default
/// privilege covers it; the package's other tables stay out of the tenant's reach. A lock held
/// by another session ends the wait at `migration_lock_timeout` with an error naming it, for
/// the migration lock and the tenant's roles lock; and deprovisioning removes the tenant's lock
/// row.
#[laravel::test(app = locks_app)]
async fn the_lock_tables_refuse_tenant_roles_and_waits_name_the_holder(app: Application) {
    let Some(url) = roles_url("the_lock_tables_refuse_tenant_roles_and_waits_name_the_holder")
    else {
        return;
    };
    let _serial = SERIAL.lock().await;
    let central = central_for("locks");
    support::with_database(&url, &central, async {
        app.command("migrate").await.assert_successful();
        let a = process_key("pglk");
        support::with_cleanup(&url, std::slice::from_ref(&a), async {
            let team = Team(a.clone());
            tenants().await.provision(&team).await.unwrap();
            let database = format!("{PREFIX}{a}");
            assert_package_objects_refused(&url, &a, "after provisioning's migration run").await;
            app.command(&format!("tenants:migrate --tenant={a}"))
                .await
                .assert_successful();
            assert_package_objects_refused(&url, &a, "after tenants:migrate").await;
            app.command("tenants:db-users").await.assert_successful();
            assert_package_objects_refused(&url, &a, "after tenants:db-users for every tenant")
                .await;

            // Nobody but its owner, the admin account, holds anything on the lock table.
            let mut admin = admin_session(&url, &database, "tenancy-test-check").await;
            let mut acl = String::new();
            {
                use laravel::db::sqlx::Row as _;
                let row = laravel::db::sqlx::query(
                    "SELECT count(*)::text FROM pg_class c, aclexplode(c.relacl) a \
                     WHERE c.oid = 'public.tenant_migration_lock'::regclass \
                     AND a.grantee <> c.relowner",
                )
                .fetch_one(&mut admin)
                .await
                .unwrap();
                let _ = write!(acl, "{}", row.get::<String, _>(0));
            }
            assert_eq!(
                acl, "0",
                "someone besides the owner holds a privilege on the lock table"
            );

            // The migration lock, held by another session: the wait ends, naming it.
            raw_on(
                &mut admin,
                "BEGIN; LOCK TABLE public.tenant_migration_lock IN EXCLUSIVE MODE",
            )
            .await
            .unwrap();
            let started = std::time::Instant::now();
            let migrated = app.command(&format!("tenants:migrate --tenant={a}")).await;
            let took = started.elapsed();
            let said = format!("{}{}", migrated.output(), migrated.error_output());
            let _ = raw_on(&mut admin, "ROLLBACK").await;
            let _ = laravel::db::sqlx::Connection::close(admin).await;
            assert_ne!(migrated.exit_code(), 0, "{said}");
            assert!(took < std::time::Duration::from_secs(8), "waited {took:?}");
            assert!(said.contains("held by session"), "{said}");
            assert!(said.contains("tenancy-test-check"), "{said}");

            // The tenant's roles lock, a central row, held by another session: the same.
            let mut holder = admin_session(&url, &central, "tenancy-test-holder").await;
            raw_on(
                &mut holder,
                &format!(
                    "BEGIN; INSERT INTO tenant_database_user_locks (name) VALUES ('roles:{a}') \
                     ON CONFLICT (name) DO NOTHING; \
                     SELECT name FROM tenant_database_user_locks WHERE name = 'roles:{a}' \
                     FOR UPDATE"
                ),
            )
            .await
            .unwrap();
            let before = stored_login(&a).await;
            let started = std::time::Instant::now();
            let rotated = app
                .command(&format!("tenants:db-users --rotate --tenant={a}"))
                .await;
            let took = started.elapsed();
            let said = format!("{}{}", rotated.output(), rotated.error_output());
            let _ = raw_on(&mut holder, "COMMIT").await;
            let _ = laravel::db::sqlx::Connection::close(holder).await;
            assert_ne!(rotated.exit_code(), 0, "{said}");
            assert!(took < std::time::Duration::from_secs(8), "waited {took:?}");
            assert!(said.contains("held by session"), "{said}");
            assert!(said.contains("tenancy-test-holder"), "{said}");
            assert!(said.contains("nothing was changed"), "{said}");
            assert_eq!(stored_login(&a).await, before);

            // Deprovisioning removes the tenant's lock row.
            let rows = format!(
                "SELECT count(*)::text FROM tenant_database_user_locks WHERE name = 'roles:{a}'"
            );
            assert_eq!(central_text(rows.clone()).await, "1");
            tenants().await.deprovision(&team).await.unwrap();
            assert_eq!(
                central_text(rows).await,
                "0",
                "the lock row outlived the tenant"
            );
        })
        .await;
    })
    .await;
}

fn repair_app() -> Application {
    roles_app("repair")
}

/// R7-3, R7-7: `--rotate` changes nothing unless the server rejects the stored password, and
/// `--repair` refuses a working one; a stored password that can't be decrypted changes
/// nothing either way; a missing stored login role is reported and made again with its stored
/// password.
#[laravel::test(app = repair_app)]
async fn rotate_changes_nothing_unless_the_password_is_rejected(app: Application) {
    let Some(url) = roles_url("rotate_changes_nothing_unless_the_password_is_rejected") else {
        return;
    };
    let _serial = SERIAL.lock().await;
    let central = central_for("repair");
    support::with_database(&url, &central, async {
        app.command("migrate").await.assert_successful();
        let a = process_key("pgrp");
        support::with_cleanup(&url, std::slice::from_ref(&a), async {
            let team = Team(a.clone());
            tenants().await.provision(&team).await.unwrap();
            let database = format!("{PREFIX}{a}");
            let (login_role, password) = (stored_login(&a).await, stored_password(&a).await);
            let mut open = session(&url, &database, &login_role, &password).await;

            // `--repair` on a password that works: refused, nothing changed.
            app.command(&format!("tenants:db-users --rotate --repair --dry-run --tenant={a}"))
                .await
                .assert_successful()
                .assert_output_contains("would refuse");
            app.command(&format!("tenants:db-users --rotate --repair --tenant={a}"))
                .await
                .assert_exit_code(1)
                .assert_error_output_contains("nothing to repair");
            assert_eq!(stored_login(&a).await, login_role);
            assert!(alive(&mut open).await);

            // A stored password that can't be decrypted: both refuse, nothing changed.
            let encrypted = central_text(format!(
                "SELECT password FROM tenant_database_users WHERE tenant_key = '{a}'"
            ))
            .await;
            support::execute(&format!(
                "UPDATE tenant_database_users SET password = 'not-encrypted' WHERE tenant_key = '{a}'"
            ))
            .await;
            for flags in ["--rotate", "--rotate --repair"] {
                app.command(&format!("tenants:db-users {flags} --tenant={a}"))
                    .await
                    .assert_exit_code(1)
                    .assert_error_output_contains("can't be decrypted")
                    .assert_error_output_contains("nothing was changed");
            }
            support::query("UPDATE tenant_database_users SET password = $1 WHERE tenant_key = $2")
                .bind(encrypted)
                .bind(a.clone())
                .statement()
                .await
                .unwrap();
            assert_eq!(stored_login(&a).await, login_role);
            login(&url, &database, &login_role, &password).await.unwrap();
            assert!(alive(&mut open).await, "the working role's session was ended");
            let _ = laravel::db::sqlx::Connection::close(open).await;

            // The stored login role dropped by hand: reported, and made again with the stored
            // password; requests work again.
            support::execute(&format!("DROP ROLE \"{login_role}\"")).await;
            app.command("tenants:doctor")
                .await
                .assert_exit_code(1)
                .assert_output_contains(&login_role)
                .assert_output_contains("are missing");
            app.command(&format!("tenants:db-users --dry-run --tenant={a}"))
                .await
                .assert_successful()
                .assert_output_contains(&format!("would make `{login_role}` again"));
            app.command(&format!("tenants:db-users --rotate --tenant={a}"))
                .await
                .assert_exit_code(1)
                .assert_error_output_contains("are missing");
            app.command(&format!("tenants:db-users --tenant={a}"))
                .await
                .assert_successful()
                .assert_output_contains(&format!("made `{login_role}` again"));
            login(&url, &database, &login_role, &password).await.unwrap();
            let user = Box::pin(tenancy::run(&team, async {
                support::scalar("SELECT current_user::text").await
            }))
            .await
            .unwrap();
            assert_eq!(user, login_role);
            tenants().await.deprovision(&team).await.unwrap();
        })
        .await;
    })
    .await;
}

fn objects_app() -> Application {
    roles_app_with("objects", &[], |_| {})
}

/// R7-6: large objects a tenant session makes survive a rotation and `--discard-old`, whichever
/// login role made them, and the tenant can still remove them. A login role can't make a
/// temporary object (V7-1: no tenant role is given `TEMPORARY`), and afterwards neither login
/// role owns anything in the tenant's database.
#[laravel::test(app = objects_app)]
async fn large_objects_survive_rotation_and_nothing_else_is_owned(app: Application) {
    let Some(url) = roles_url("large_objects_survive_rotation_and_nothing_else_is_owned") else {
        return;
    };
    let _serial = SERIAL.lock().await;
    let central = central_for("objects");
    support::with_database(&url, &central, async {
        app.command("migrate").await.assert_successful();
        let a = process_key("pgob");
        support::with_cleanup(&url, std::slice::from_ref(&a), async {
            let team = Team(a.clone());
            tenants().await.provision(&team).await.unwrap();
            let database = format!("{PREFIX}{a}");
            let first = stored_login(&a).await;
            let mut old = tenant_session(&url, &a).await;
            for sql in [
                "CREATE TEMPORARY TABLE scratch (x integer)",
                "CREATE TEMPORARY SEQUENCE scratch_numbers",
                "CREATE FUNCTION pg_temp.scratch_fn() RETURNS integer LANGUAGE sql AS 'SELECT 1'",
            ] {
                let refused = raw_on(&mut old, sql).await;
                assert!(
                    refused.as_ref().is_err_and(|error| error
                        .contains("permission denied to create temporary tables")),
                    "`{sql}`: {refused:?}"
                );
            }
            raw_on(&mut old, "SELECT lo_from_bytea(424242, 'before the rotation')")
                .await
                .unwrap();
            app.command(&format!("tenants:db-users --rotate --tenant={a}"))
                .await
                .assert_successful();
            let second = stored_login(&a).await;
            assert_ne!(first, second);
            // The previous role's session lives on and makes another.
            raw_on(&mut old, "SELECT lo_from_bytea(424243, 'after the rotation')")
                .await
                .unwrap();
            let read = |oid: u32| {
                let team = team.clone();
                async move {
                    Box::pin(tenancy::run(&team, async move {
                        support::scalar(&format!("SELECT convert_from(lo_get({oid}), 'UTF8')"))
                            .await
                    }))
                    .await
                    .unwrap()
                }
            };
            assert_eq!(read(424_242).await, "before the rotation");
            app.command(&format!("tenants:db-users --discard-old --tenant={a}"))
                .await
                .assert_successful();
            assert!(!alive(&mut old).await);
            let _ = laravel::db::sqlx::Connection::close(old).await;
            assert_eq!(read(424_243).await, "after the rotation");
            // The tenant may still remove them: the group owns them.
            Box::pin(tenancy::run(&team, async {
                support::scalar("SELECT lo_unlink(424242)::text").await;
            }))
            .await
            .unwrap();
            let owned = central_text(format!(
                "SELECT coalesce(string_agg(r.rolname || ':' || d.classid::regclass::text, ', '), '') \
                 FROM pg_shdepend d JOIN pg_roles r ON r.oid = d.refobjid \
                 JOIN pg_database db ON db.oid = d.dbid \
                 WHERE db.datname = '{database}' AND d.deptype = 'o' \
                 AND r.rolname IN ('{first}', '{second}')"
            ))
            .await;
            assert_eq!(owned, "", "a login role still owns something in the tenant's database");
            tenants().await.deprovision(&team).await.unwrap();
        })
        .await;
    })
    .await;
}

fn definers_app() -> Application {
    roles_app("definers")
}

/// R7-1: a `SECURITY DEFINER` routine of the admin account's whose `search_path` doesn't end with
/// `pg_temp` fails `tenants:migrate`, `tenants:db-users` and `tenants:doctor`, naming it and the
/// fix; the tenant's role can't run it until it's pinned. A pinned one is granted by the next
/// sweep that succeeds.
#[laravel::test(app = definers_app)]
async fn unpinned_security_definer_routines_fail_every_check(app: Application) {
    let Some(url) = roles_url("unpinned_security_definer_routines_fail_every_check") else {
        return;
    };
    let _serial = SERIAL.lock().await;
    let central = central_for("definers");
    support::with_database(&url, &central, async {
        app.command("migrate").await.assert_successful();
        let a = process_key("pgdf");
        support::with_cleanup(&url, std::slice::from_ref(&a), async {
            let team = Team(a.clone());
            tenants().await.provision(&team).await.unwrap();
            let database = format!("{PREFIX}{a}");
            let mut admin = admin_session(&url, &database, "tenancy-test-definers").await;
            raw_on(
                &mut admin,
                "CREATE FUNCTION public.bare_definer() RETURNS integer LANGUAGE sql \
                 SECURITY DEFINER AS 'SELECT 1'; \
                 CREATE FUNCTION public.pinned_definer() RETURNS integer LANGUAGE sql \
                 SECURITY DEFINER SET search_path = public, pg_temp AS 'SELECT 2'; \
                 GRANT EXECUTE ON FUNCTION public.bare_definer(), public.pinned_definer() TO PUBLIC",
            )
            .await
            .unwrap();
            app.command(&format!("tenants:db-users --dry-run --tenant={a}"))
                .await
                .assert_successful()
                .assert_output_contains("would fail")
                .assert_output_contains("bare_definer()");
            let doctor = app.command("tenants:doctor").await;
            let said = format!("{}{}", doctor.output(), doctor.error_output());
            assert_eq!(doctor.exit_code(), 1, "{said}");
            assert!(said.contains("bare_definer()"), "{said}");
            assert!(!said.contains("pinned_definer()"), "{said}");
            for command in [
                format!("tenants:db-users --tenant={a}"),
                format!("tenants:migrate --tenant={a}"),
            ] {
                let ran = app.command(&command).await;
                let said = format!("{}{}", ran.output(), ran.error_output());
                assert_ne!(ran.exit_code(), 0, "`{command}`: {said}");
                assert!(said.contains("bare_definer()"), "`{command}`: {said}");
                assert!(
                    said.contains("ALTER ROUTINE bare_definer() SET search_path = public, pg_temp"),
                    "`{command}`: {said}"
                );
                assert!(!said.contains("pinned_definer()"), "`{command}`: {said}");
            }
            let mut tenant = tenant_session(&url, &a).await;
            let bare = raw_on(&mut tenant, "SELECT public.bare_definer()").await;
            assert!(
                bare.as_ref().is_err_and(|error| error.contains("permission denied")),
                "the tenant's role ran the unpinned routine: {bare:?}"
            );
            // EXECUTE is default-deny: the refused sweep took `PUBLIC`'s away and granted
            // nothing, so the pinned one waits for a sweep that succeeds too.
            let pinned = raw_on(&mut tenant, "SELECT public.pinned_definer()").await;
            assert!(
                pinned.as_ref().is_err_and(|error| error.contains("permission denied")),
                "{pinned:?}"
            );
            // Pinned, it's granted by the next run, with the other.
            raw_on(
                &mut admin,
                "ALTER FUNCTION public.bare_definer() SET search_path = public, pg_temp",
            )
            .await
            .unwrap();
            app.command(&format!("tenants:db-users --tenant={a}"))
                .await
                .assert_successful();
            raw_on(&mut tenant, "SELECT public.bare_definer()").await.unwrap();
            raw_on(&mut tenant, "SELECT public.pinned_definer()").await.unwrap();
            app.command("tenants:doctor")
                .await
                .assert_output_missing("bare_definer()");
            let _ = laravel::db::sqlx::Connection::close(tenant).await;
            let _ = laravel::db::sqlx::Connection::close(admin).await;
            tenants().await.deprovision(&team).await.unwrap();
        })
        .await;
    })
    .await;
}

fn unmigrated_app() -> Application {
    roles_app("unmig")
}

/// An install upgraded to 0.1.0-beta.7 that hasn't run `migrate`: the central
/// `tenant_database_user_locks` table is missing. A tenant no request has reached yet is refused
/// with an error that says to run `migrate`, and nothing that changes roles or databases starts:
/// not migrations, rotation, provisioning or deprovisioning. After `migrate`, all of it works.
#[laravel::test(app = unmigrated_app)]
async fn without_the_lock_table_tenants_are_refused_until_migrate(app: Application) {
    let Some(url) = roles_url("without_the_lock_table_tenants_are_refused_until_migrate") else {
        return;
    };
    let _serial = SERIAL.lock().await;
    let central = central_for("unmig");
    let (a, c, d) = (
        process_key("pgua"),
        process_key("pguc"),
        process_key("pgud"),
    );
    support::with_database(&url, &central, async {
        app.command("migrate").await.assert_successful();
        support::with_cleanup(&url, &[a.clone(), c.clone(), d.clone()], async {
            let (team_a, team_c) = (Team(a.clone()), Team(c.clone()));
            // Provisioning registers only the admin's connection: no request has reached C.
            tenants().await.provision(&team_a).await.unwrap();
            tenants().await.provision(&team_c).await.unwrap();

            // Before the upgrade's `migrate`: no lock table, and no record of it.
            central_execute("DROP TABLE tenant_database_user_locks").await;
            central_execute(
                "DELETE FROM migrations WHERE migration LIKE '%create_tenant_database_user_locks_table'",
            )
            .await;

            let says_migrate = |what: &str, text: &str| {
                assert!(
                    text.contains("tenant_database_user_locks") && text.contains("`migrate`"),
                    "{what}: {text}"
                );
            };
            let served = Box::pin(tenancy::run(&team_c, async {
                support::scalar("SELECT current_user::text").await
            }))
            .await;
            match &served {
                Ok(role) => panic!("tenant C was served (as {role}) without the lock table"),
                Err(error) => says_migrate("a request", &error.to_string()),
            }
            for command in [
                format!("tenants:migrate --tenant={a}"),
                format!("tenants:db-users --rotate --tenant={a}"),
            ] {
                let ran = app.command(&command).await;
                assert_ne!(ran.exit_code(), 0, "`{command}` succeeded");
                says_migrate(&command, &format!("{}{}", ran.output(), ran.error_output()));
            }
            let provisioned = tenants().await.provision(&Team(d.clone())).await;
            says_migrate("provisioning", &provisioned.unwrap_err().to_string());
            assert_eq!(stored_login(&d).await, "", "provisioning made roles");
            let deprovisioned = tenants().await.deprovision(&team_a).await;
            says_migrate("deprovisioning", &deprovisioned.unwrap_err().to_string());
            assert_eq!(
                central_text(format!(
                    "SELECT count(*)::text FROM pg_database \
                     WHERE datname IN ('{PREFIX}{a}', '{PREFIX}{d}')"
                ))
                .await,
                "1",
                "deprovisioning dropped A's database, or provisioning made D's"
            );
            assert_ne!(stored_login(&a).await, "", "deprovisioning forgot A's roles");

            // After `migrate`, everything works again.
            app.command("migrate").await.assert_successful();
            let login = stored_login(&c).await;
            assert_eq!(
                Box::pin(tenancy::run(&team_c, async {
                    support::scalar("SELECT current_user::text").await
                }))
                .await
                .unwrap(),
                login
            );
            app.command(&format!("tenants:db-users --rotate --tenant={a}"))
                .await
                .assert_successful();
            tenants().await.deprovision(&team_c).await.unwrap();
            tenants().await.deprovision(&team_a).await.unwrap();
        })
        .await;
    })
    .await;
}

/// Run `sql` on the central connection, as the admin account.
async fn central_execute(sql: &str) {
    laravel::db::connection(support::CENTRAL)
        .unwrap()
        .query(AssertSqlSafe(sql.to_owned()))
        .statement()
        .await
        .unwrap_or_else(|error| panic!("{sql}: {error}"));
}

/// V7-1: `tenant_temporary_tables` is withdrawn. Setting it stops the application booting, on
/// every driver, with an error that says when temporary tables arrive.
#[laravel::test]
async fn the_temporary_tables_option_refuses_to_boot() {
    let error = roles_app_with("tempopt", &[], |config| {
        config.tenant_temporary_tables = true;
    })
    .boot()
    .await
    .unwrap_err();
    let said = format!("{error:#}");
    assert!(said.contains("tenant_temporary_tables"), "{said}");
    assert!(said.contains("per-tenant owner role"), "{said}");
}

fn deny_app() -> Application {
    roles_app("deny")
}

/// V7-1 and V7-2: `EXECUTE` is default-deny in a tenant database. `PUBLIC` may run none of the
/// admin account's routines, now or by default, and a routine a later migration makes isn't
/// the tenant's until a sweep grants it: one that isn't `SECURITY DEFINER`, or that pins
/// `pg_temp` last as its own element, is granted; one that doesn't isn't. A trusted
/// extension's routines (owned by the bootstrap superuser) are left alone. A tenant role given
/// `TEMPORARY` by hand is reported by `tenants:doctor`, and `tenants:db-users` revokes it.
#[laravel::test(app = deny_app)]
async fn execute_is_default_deny_and_temporary_is_reported(app: Application) {
    let Some(url) = roles_url("execute_is_default_deny_and_temporary_is_reported") else {
        return;
    };
    let _serial = SERIAL.lock().await;
    let central = central_for("deny");
    support::with_database(&url, &central, async {
        app.command("migrate").await.assert_successful();
        let a = process_key("pgdn");
        support::with_cleanup(&url, std::slice::from_ref(&a), async {
            let team = Team(a.clone());
            tenants().await.provision(&team).await.unwrap();
            let database = format!("{PREFIX}{a}");
            let login = stored_login(&a).await;
            let group = login
                .trim_end_matches("_1")
                .trim_end_matches("_2")
                .to_owned();
            let mut admin = admin_session(&url, &database, "tenancy-test-deny").await;
            // As a later migration would: a plain function, a definer pinned with each schema
            // quoted on its own, one pinned in one quoted string, and a trusted extension.
            raw_on(
                &mut admin,
                "CREATE FUNCTION public.plain() RETURNS integer LANGUAGE sql AS 'SELECT 1'; \
                 CREATE FUNCTION public.pinned() RETURNS integer LANGUAGE sql SECURITY DEFINER \
                 SET search_path = \"public\", \"pg_temp\" AS 'SELECT 2'; \
                 CREATE FUNCTION public.quoted() RETURNS integer LANGUAGE sql SECURITY DEFINER \
                 SET search_path = 'public, pg_temp' AS 'SELECT 3'; \
                 CREATE EXTENSION IF NOT EXISTS pgcrypto",
            )
            .await
            .unwrap();
            let mut tenant = tenant_session(&url, &a).await;
            for routine in ["plain", "pinned", "quoted"] {
                let ran = raw_on(&mut tenant, &format!("SELECT public.{routine}()")).await;
                assert!(
                    ran.as_ref()
                        .is_err_and(|error| error.contains("permission denied")),
                    "`{routine}` ran before a sweep: {ran:?}"
                );
            }
            raw_on(&mut tenant, "SELECT gen_random_bytes(4)")
                .await
                .unwrap();
            // The sweep refuses the quoted one, and grants nothing; pinned properly, it grants.
            let refused = app.command(&format!("tenants:db-users --tenant={a}")).await;
            let said = format!("{}{}", refused.output(), refused.error_output());
            assert_ne!(refused.exit_code(), 0, "{said}");
            assert!(said.contains("quoted()"), "{said}");
            assert!(!said.contains("pinned()"), "{said}");
            raw_on(
                &mut admin,
                "ALTER FUNCTION public.quoted() SET search_path = public, pg_temp",
            )
            .await
            .unwrap();
            app.command(&format!("tenants:db-users --tenant={a}"))
                .await
                .assert_successful();
            for routine in ["plain", "pinned", "quoted"] {
                raw_on(&mut tenant, &format!("SELECT public.{routine}()"))
                    .await
                    .unwrap_or_else(|error| panic!("`{routine}`: {error}"));
            }
            let direct = support::direct_connection(&url, &database);
            let public = direct
                .query(support::q(
                    "SELECT bool_or(has_function_privilege('public', p.oid, 'EXECUTE'))::text \
                     FROM pg_proc p WHERE p.pronamespace = 'public'::regnamespace \
                     AND p.proowner = (SELECT oid FROM pg_roles WHERE rolname = current_user)",
                ))
                .scalar::<String>()
                .await
                .unwrap()
                .unwrap_or_default();
            direct.close().await;
            assert_eq!(public, "false", "PUBLIC may execute an admin routine");
            // TEMPORARY by hand: reported, then revoked.
            raw_on(
                &mut admin,
                &format!("GRANT TEMPORARY ON DATABASE \"{database}\" TO \"{group}\""),
            )
            .await
            .unwrap();
            let doctor = app.command("tenants:doctor").await;
            let said = format!("{}{}", doctor.output(), doctor.error_output());
            assert_eq!(doctor.exit_code(), 1, "{said}");
            assert!(said.contains("may make temporary objects"), "{said}");
            app.command(&format!("tenants:db-users --tenant={a}"))
                .await
                .assert_successful();
            app.command("tenants:doctor")
                .await
                .assert_output_missing("temporary objects");
            let _ = laravel::db::sqlx::Connection::close(tenant).await;
            let _ = laravel::db::sqlx::Connection::close(admin).await;
            tenants().await.deprovision(&team).await.unwrap();
        })
        .await;
    })
    .await;
}
