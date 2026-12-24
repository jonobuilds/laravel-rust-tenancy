//! Review 8: one ignored test per finding in `REVIEW-8.md`, named after it. Each fails today for
//! the reason the review gives, on the drivers its comment names.
//!
//! They need what the suites they borrow from need: `TENANCY_TEST_DATABASE_URL` for the driver
//! in `TENANCY_TEST_DRIVER`, and for `r8_2` `TENANCY_TEST_SERVER_URL` and
//! `TENANCY_TEST_SERVER_PASSWORD` (see `tests/database_servers.rs`). A test whose driver or
//! server isn't the selected one says so and returns, which counts as a pass: run each on the
//! drivers named.
//!
//! ```text
//! cargo test --all-features --test review8 -- --ignored --test-threads=1
//! ```

#![allow(
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::large_futures,
    clippy::too_many_lines,
    clippy::type_complexity,
    dead_code,
    missing_docs
)]

mod support;

use std::io::Write as _;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use laravel::Application;
use laravel::config::database::ConnectionConfig;
use laravel::testing::MakesConsoleRequests as _;
use laravel_rust_tenancy::database::TenantDatabaseManager as _;
use laravel_rust_tenancy::deletion::TenantDeletions;
use laravel_rust_tenancy::migrations::TenantMigrations;
use laravel_rust_tenancy::resolvers::IdentityWrite;
use laravel_rust_tenancy::{
    StoredIdentity, TenancyConfig, Tenant, TenantKey, Tenants, tenancy, tenant_migration,
};
use support::{PREFIX, TestDriver, database_builder_on, driver, process_key, with_database_name};

const SERVER_VAR: &str = "TENANCY_TEST_SERVER_URL";
const PASSWORD_VAR: &str = "TENANCY_TEST_SERVER_PASSWORD";
const TENANT_PREFIX: &str = "tenancy_test_r8_";
const PENDING_PREFIX: &str = "tenancy_test_r8p_";

/// One test at a time: they share the servers.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

// Tenants ---------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Placed {
    key: String,
    server: Option<String>,
    identity: Option<String>,
}

impl Tenant for Placed {
    fn tenant_key(&self) -> String {
        self.key.clone()
    }

    fn database_identity(&self) -> StoredIdentity {
        StoredIdentity::from_column(self.identity.clone())
    }

    fn database_server(&self) -> Option<String> {
        self.server.clone()
    }
}

type Rows = std::collections::BTreeMap<String, (Option<String>, Option<String>)>;

static ROWS: LazyLock<Mutex<Rows>> = LazyLock::new(Mutex::default);
static DELETED: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn rows() -> MutexGuard<'static, Rows> {
    ROWS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn place(key: &str, server: Option<&str>) -> Placed {
    rows()
        .entry(key.to_owned())
        .or_insert_with(|| (server.map(str::to_owned), None));
    placed(key)
}

fn placed(key: &str) -> Placed {
    let (server, identity) = rows().get(key).cloned().unwrap_or_default();
    Placed {
        key: key.to_owned(),
        server,
        identity,
    }
}

/// How the finder's `store_database_identity` behaves.
static FINDER: AtomicU8 = AtomicU8::new(HONEST);
const HONEST: u8 = 0;
/// Writes whatever it's given, without comparing, and says `Written`.
const BLIND: u8 = 1;

/// When set, the finder's next write that clears an identity makes this directory first: a
/// directory where SQLite's `-journal` sidecar goes, which a drop refuses.
static ON_CLEAR: Mutex<Option<std::path::PathBuf>> = Mutex::new(None);

static HOOK: AtomicU8 = AtomicU8::new(NO_HOOK);
static STORE_SEEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
const NO_HOOK: u8 = 0;
const HOOK_DEPROVISION: u8 = 1;
const HOOK_RESUME: u8 = 2;
const HOOK_PROVISION_STALE: u8 = 3;
/// The row's identity is cleared without any lock: by an older version, or by hand.
const HOOK_FORGET: u8 = 4;
/// Does nothing and says `Ignored`, though its tenants carry an identity column.
const IGNORES: u8 = 2;
/// Compares, but says `Written` when the comparison fails, without writing.
const LIES: u8 = 3;

struct Finder;

impl laravel_rust_tenancy::resolvers::TenantFinder for Finder {
    type Tenant = Placed;

    async fn find(&self, key: &TenantKey) -> laravel::Result<Option<Placed>> {
        let known = rows().contains_key(key.as_str());
        let found = known.then(|| placed(key.as_str()));
        // Another process acting between this read and the caller's next step.
        if STORE_SEEN.load(Ordering::SeqCst) {
            let hook = HOOK.swap(NO_HOOK, Ordering::SeqCst);
            if hook != NO_HOOK {
                STORE_SEEN.store(false, Ordering::SeqCst);
                let key = key.as_str().to_owned();
                let outcome = tokio::time::timeout(
                    Duration::from_secs(20),
                    Box::pin(async move {
                        let tenants = tenants().await;
                        match hook {
                            HOOK_PROVISION_STALE => tenants
                                .provision(&Placed {
                                    key: key.clone(),
                                    server: None,
                                    identity: None,
                                })
                                .await
                                .map(|report| format!("{report:?}")),
                            HOOK_FORGET => {
                                rows().get_mut(&key).expect("the tenant's row").1 = None;
                                Ok("cleared".to_owned())
                            }
                            HOOK_DEPROVISION => tenants
                                .deprovision(&placed(&key))
                                .await
                                .map(|report| format!("{report:?}")),
                            _ => tenants
                                .resume_provisioning(
                                    &placed(&key),
                                    laravel_rust_tenancy::provisioning::IfReady::Refuse,
                                )
                                .await
                                .map(|report| format!("{report:?}")),
                        }
                    }),
                )
                .await;
                println!(
                    "  [other process] -> {:?}",
                    outcome.map(|r| r.map_err(|e| e.to_string()))
                );
            }
        }
        Ok(found)
    }

    async fn chunk(
        &self,
        after: Option<&TenantKey>,
        limit: NonZeroUsize,
    ) -> laravel::Result<Vec<Placed>> {
        let keys: Vec<String> = rows()
            .keys()
            .filter(|key| after.is_none_or(|after| key.as_str() > after.as_str()))
            .take(limit.get())
            .cloned()
            .collect();
        Ok(keys.iter().map(|key| placed(key)).collect())
    }

    async fn store_database_identity(
        &self,
        key: &TenantKey,
        expected: Option<&str>,
        identity: Option<String>,
    ) -> laravel::Result<IdentityWrite> {
        if identity.is_some() && HOOK.load(Ordering::SeqCst) != NO_HOOK {
            STORE_SEEN.store(true, Ordering::SeqCst);
        }
        if identity.is_none()
            && let Some(dir) = ON_CLEAR
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
        {
            std::fs::create_dir_all(dir).unwrap();
        }
        let mut rows = rows();
        let mode = FINDER.load(Ordering::SeqCst);
        let blind = mode == BLIND;
        if mode == IGNORES {
            return Ok(IdentityWrite::Ignored);
        }
        Ok(match rows.get_mut(key.as_str()) {
            Some(row) if mode == LIES && row.1.as_deref() != expected => IdentityWrite::Written,
            Some(row) if blind || row.1.as_deref() == expected => {
                row.1 = identity;
                IdentityWrite::Written
            }
            _ => IdentityWrite::Conflict,
        })
    }
}

// Tenant migrations -----------------------------------------------------------------------------

async fn create_notes(tx: &mut laravel::db::Transaction<'_>) -> laravel::Result<()> {
    tx.query(support::q(
        "CREATE TABLE notes (id BIGINT PRIMARY KEY, body TEXT NOT NULL)",
    ))
    .statement()
    .await?;
    Ok(())
}

/// What an application's migration might add on MySQL: a plain view, a procedure and a trigger.
/// Nothing in them is dynamic SQL, and none names a `DEFINER` or `SQL SECURITY`.
async fn mysql_definer_objects(tx: &mut laravel::db::Transaction<'_>) -> laravel::Result<()> {
    for sql in [
        "CREATE VIEW notes_v AS SELECT id, body FROM notes",
        "CREATE PROCEDURE notes_touch() BEGIN UPDATE notes SET body = body; END",
        "CREATE TRIGGER notes_bi BEFORE INSERT ON notes FOR EACH ROW SET NEW.body = TRIM(NEW.body)",
    ] {
        tx.query(support::q(sql)).unprepared().await?;
    }
    Ok(())
}

/// The same without the procedure.
async fn mysql_view_and_trigger(tx: &mut laravel::db::Transaction<'_>) -> laravel::Result<()> {
    for sql in [
        "CREATE VIEW notes_v AS SELECT id, body FROM notes",
        "CREATE TRIGGER notes_bi BEFORE INSERT ON notes FOR EACH ROW SET NEW.body = TRIM(NEW.body)",
    ] {
        tx.query(support::q(sql)).unprepared().await?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Set {
    Notes,
    MysqlDefiners,
    MysqlViewTrigger,
}

// Applications ----------------------------------------------------------------------------------

fn central_for(label: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("r8{label}")))
}

fn backup_tools() -> Option<laravel_rust_tenancy::backup::BackupTools> {
    let (variable, names) = match driver() {
        TestDriver::Postgres => ("TENANCY_TEST_PG_BIN", ["pg_dump", "pg_restore"]),
        TestDriver::MySql => ("TENANCY_TEST_MYSQL_BIN", ["mysqldump", "mysql"]),
        TestDriver::Sqlite => return None,
    };
    let directories: Vec<std::path::PathBuf> = match std::env::var_os(variable) {
        Some(directory) => vec![directory.into()],
        None => std::env::split_paths(&std::env::var_os("PATH")?).collect(),
    };
    let found = |name: &str| {
        directories
            .iter()
            .map(|directory| directory.join(name))
            .find(|path| path.is_file())
    };
    let (first, second) = (found(names[0])?, found(names[1])?);
    let mut tools = laravel_rust_tenancy::backup::BackupTools::default();
    if driver() == TestDriver::Postgres {
        (tools.pg_dump, tools.pg_restore) = (first, second);
    } else {
        (tools.mysqldump, tools.mysql) = (first, second);
    }
    Some(tools)
}

fn build(
    label: &str,
    set: Set,
    configure: impl FnOnce(&mut TenancyConfig) + 'static,
) -> Application {
    build_with(label, set, None, configure)
}

/// [`build`], with `tools` (a wrapped tool) in place of the ones on `PATH`.
fn build_with(
    label: &str,
    set: Set,
    tools: Option<laravel_rust_tenancy::backup::BackupTools>,
    configure: impl FnOnce(&mut TenancyConfig) + 'static,
) -> Application {
    let url = support::url_or_unreachable();
    database_builder_on(
        &url,
        &with_database_name(&url, &central_for(label)),
        move |config: &mut TenancyConfig| {
            config.database_prefix = TENANT_PREFIX.into();
            config.pending_database_prefix = PENDING_PREFIX.into();
            config.tenant_user_prefix = "tenancy_test_u".into();
            config.mysql_tenant_user_host = "%".into();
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
    .with_config(move |config, _env| {
        if let Some(tools) = tools.clone().or_else(backup_tools) {
            config.set(tools);
        }
    })
    .with_events(|events, _config| {
        events.listen(
            async |event: laravel::event::Event<
                laravel_rust_tenancy::lifecycle::TenantDeprovisioned,
            >| {
                // A listener with a bug: it panics for the tenants of `r8_7`.
                assert!(
                    !event.tenant.starts_with("r8panic"),
                    "the listener panicked"
                );
                Ok(())
            },
        );
    })
    .with_migrations(laravel_rust_tenancy::tenant_users::migrations())
    .with_migrations(laravel_rust_tenancy::servers::migrations())
    .with_migrations(laravel_rust_tenancy::pending::migrations())
    .with_migrations(laravel_rust_tenancy::settings::migrations())
    .with_migrations(laravel_rust_tenancy::deletion::migrations())
    .with_services(move |app| {
        app.instance(Tenants::new(Finder));
        app.instance(TenantDeletions::new(|key: TenantKey| async move {
            DELETED
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(key.to_string());
            rows().remove(key.as_str());
            Ok(())
        }));
        let migrations =
            TenantMigrations::new().add("2026_12_08_000001_notes", tenant_migration!(create_notes));
        app.instance(match set {
            Set::Notes => migrations,
            Set::MysqlDefiners => migrations.add(
                "2026_12_08_000002_objects",
                tenant_migration!(mysql_definer_objects),
            ),
            Set::MysqlViewTrigger => migrations.add(
                "2026_12_08_000002_objects",
                tenant_migration!(mysql_view_and_trigger),
            ),
        });
    })
    .create()
}

async fn tenants() -> laravel::container::Inject<Tenants> {
    laravel::resolve::<Tenants>().await.unwrap()
}

async fn run(app: &Application, command: &str) -> (u8, String) {
    let ran = app.command(command).await;
    (
        ran.exit_code(),
        format!("{}{}", ran.output(), ran.error_output()),
    )
}

fn tenant_database(key: &str) -> String {
    format!("{TENANT_PREFIX}{key}")
}

async fn exists_on(url: &str, database: &str) -> bool {
    let (manager, admin) = support::admin_manager(url);
    let exists = match manager.exists(database).await {
        Ok(exists) => exists,
        Err(error) => {
            println!(
                "  exists({database}) failed: {}",
                error.to_string().chars().take(160).collect::<String>()
            );
            true
        }
    };
    if let Some(admin) = admin {
        admin.close().await;
    }
    exists
}

fn second_server(test: &str) -> Option<(url::Url, String)> {
    if driver() == TestDriver::Sqlite {
        return None;
    }
    let url = std::env::var(SERVER_VAR).ok().filter(|url| !url.is_empty());
    let password = std::env::var(PASSWORD_VAR)
        .ok()
        .filter(|password| !password.is_empty());
    if let (Some(url), Some(password)) = (url, password) {
        return Some((url::Url::parse(&url).expect("a URL"), password));
    }
    let _ = writeln!(
        std::io::stderr(),
        "SKIPPED {test}: set {SERVER_VAR} and {PASSWORD_VAR} to a second server"
    );
    None
}

fn logging_in(url: &url::Url, password: &str, database: &str) -> String {
    support::url_logging_in(url.as_str(), database, url.username(), password)
}

fn admin_database() -> &'static str {
    if driver() == TestDriver::Postgres {
        "postgres"
    } else {
        "information_schema"
    }
}

fn add_command(name: &str, url: &url::Url) -> String {
    format!(
        "tenants:server-add {name} --host={} --port={} --username={} --password-env={PASSWORD_VAR}",
        url.host_str().expect("a host"),
        url.port().expect("a port"),
        url.username(),
    )
}

/// Set up the central database `label`, run `body`, then deprovision `keys` and drop whatever
/// they left on the default server and on `server_url`.
async fn with_central<Fut: Future<Output = ()>>(
    url: &str,
    server_url: Option<&str>,
    label: &str,
    app: &Application,
    keys: &[String],
    body: impl FnOnce() -> Fut,
) {
    let _serial = SERIAL.lock().await;
    FINDER.store(HONEST, Ordering::SeqCst);
    support::with_database(url, &central_for(label), async {
        app.command("migrate").await.assert_successful();
        let outcome = {
            use futures_util::FutureExt as _;
            std::panic::AssertUnwindSafe(Box::pin(body()))
                .catch_unwind()
                .await
        };
        FINDER.store(HONEST, Ordering::SeqCst);
        for key in keys {
            if rows().contains_key(key) {
                let _ = tenants().await.deprovision(&placed(key)).await;
            }
            rows().remove(key);
        }
        for server in [Some(url), server_url].into_iter().flatten() {
            let (manager, admin) = support::admin_manager(server);
            for key in keys {
                let name = tenant_database(key);
                if manager.exists(&name).await.unwrap_or(false) {
                    let _ = manager.drop(&name).await;
                }
            }
            if let Some(admin) = admin {
                if driver() == TestDriver::MySql {
                    for (user, host) in support::leftover_mysql_users(&admin).await {
                        let _ = admin
                            .query(support::q(&format!("DROP USER '{user}'@'{host}'")))
                            .unprepared()
                            .await;
                    }
                }
                admin.close().await;
            }
        }
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    })
    .await;
}

/// A connection to `key`'s database as the tenant's own stored account, outside the package.
async fn as_tenant_account(url: &str, key: &str) -> laravel::db::Connection {
    let row = laravel::db::connection(support::CENTRAL)
        .unwrap()
        .query(support::q(
            "SELECT username, password FROM tenant_database_users WHERE tenant_key = ?",
        ))
        .bind(key)
        .select_one()
        .await
        .unwrap()
        .expect("the tenant's account row");
    let user: String = row.try_get("username").unwrap();
    let sealed: String = row.try_get("password").unwrap();
    let password = laravel::crypt::decrypt_string(&sealed).unwrap();
    let target = support::url_logging_in(url, &tenant_database(key), &user, &password);
    laravel::db::manager()
        .connect(ConnectionConfig::new(target))
        .unwrap()
}

async fn try_sql(connection: &laravel::db::Connection, sql: &str) -> Result<(), String> {
    connection
        .query(support::q(sql))
        .unprepared()
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
}

async fn text(connection: &laravel::db::Connection, sql: &str) -> Result<String, String> {
    connection
        .query(support::q(sql))
        .scalar::<String>()
        .await
        .map(Option::unwrap_or_default)
        .map_err(|error| error.to_string())
}

// Helpers --------------------------------------------------------------------------------------

fn skipped(test: &str, why: &str) {
    let _ = writeln!(std::io::stderr(), "SKIPPED {test}: {why}");
}

async fn served(key: &str) -> Result<String, String> {
    tenancy::run(&placed(key), async {
        support::scalar("SELECT 'served'").await
    })
    .await
    .map_err(|error| error.to_string())
}

async fn pool_names() -> Vec<String> {
    laravel::db::connection(support::CENTRAL)
        .unwrap()
        .query(support::q(
            "SELECT name FROM tenant_pending_databases ORDER BY name",
        ))
        .select()
        .await
        .unwrap()
        .iter()
        .map(|row| row.try_get::<String>("name").unwrap())
        .collect()
}

fn plain_app() -> Application {
    build("plain", Set::Notes, |_| {})
}

fn pool_app() -> Application {
    build("pool", Set::Notes, |config| {
        // MySQL refuses to boot with a pool.
        if driver() != TestDriver::MySql {
            config.pending_pool_size = 2;
        }
    })
}

fn adopted_off_app() -> Application {
    build("adopted", Set::MysqlDefiners, |_| {})
}

fn adopted_app() -> Application {
    build("adopted", Set::MysqlDefiners, |config| {
        config.tenant_database_users = driver() == TestDriver::MySql;
    })
}

fn mysql_users_app() -> Application {
    build("myusers", Set::MysqlViewTrigger, |config| {
        config.tenant_database_users = driver() == TestDriver::MySql;
    })
}

fn accounts_app() -> Application {
    build("accounts", Set::Notes, |config| {
        // SQLite refuses to boot with accounts.
        config.tenant_database_users = driver() != TestDriver::Sqlite;
    })
}

/// `pg_dump` or `mysqldump` wrapped in a script that runs the real tool, then writes the mode of
/// the file it was told to write to `mode_file`.
fn wrapped_tools_app() -> Application {
    if let Some(mut tools) = backup_tools() {
        let dir = std::env::temp_dir().join(format!("tenancy_test_r8_wrap_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let real = if driver() == TestDriver::Postgres {
            tools.pg_dump.clone()
        } else {
            tools.mysqldump.clone()
        };
        let script = dir.join("dump");
        let body = format!(
            "#!/bin/sh\n\"{}\" \"$@\"; code=$?\nfor a in \"$@\"; do case \"$a\" in \
             --file=*|--result-file=*) f=\"${{a#*=}}\"; (stat -c '%a' \"$f\" 2>/dev/null || stat -f '%Lp' \"$f\") > \"{}\";; \
             esac; done\nexit $code\n",
            real.display(),
            dir.join("mode").display()
        );
        std::fs::write(&script, body).unwrap();
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        if driver() == TestDriver::Postgres {
            tools.pg_dump = script;
        } else {
            tools.mysqldump = script;
        }
        return build_with("wrapped", Set::Notes, Some(tools), |_| {});
    }
    build("wrapped", Set::Notes, |_| {})
}

fn mysql_routines_app() -> Application {
    build("myroutines", Set::MysqlDefiners, |config| {
        config.tenant_database_users = driver() == TestDriver::MySql;
    })
}

/// The restore tool (`pg_restore` or `mysql`) wrapped in a script that fails at once, loading
/// nothing, while `fail_restore` exists, and otherwise runs the real tool.
fn failing_restore_app() -> Application {
    if let Some(mut tools) = backup_tools() {
        let dir = failing_restore_dir();
        let _ = std::fs::create_dir_all(&dir);
        let real = if driver() == TestDriver::Postgres {
            tools.pg_restore.clone()
        } else {
            tools.mysql.clone()
        };
        let script = dir.join("restore");
        let body = format!(
            "#!/bin/sh\nif [ -e \"{}\" ]; then echo 'the wrapped restore tool failed' >&2; exit 1; fi\nexec \"{}\" \"$@\"\n",
            dir.join("fail_restore").display(),
            real.display()
        );
        std::fs::write(&script, body).unwrap();
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        if driver() == TestDriver::Postgres {
            tools.pg_restore = script;
        } else {
            tools.mysql = script;
        }
        return build_with("failing", Set::Notes, Some(tools), |_| {});
    }
    build("failing", Set::Notes, |_| {})
}

fn failing_restore_dir() -> std::path::PathBuf {
    std::env::temp_dir().join(format!("tenancy_test_r8_failing_{}", std::process::id()))
}

// Findings --------------------------------------------------------------------------------------

/// R8-2, re-running. Before it clears the identity, a deprovision marks the database
/// `dropping`; a drop that then fails leaves the tenant refused, and running the deprovision
/// again finishes it, though no identity is stored any more. (SQLite: the failure is a
/// directory where the `-journal` sidecar goes, made as the identity is cleared.)
#[laravel::test(app = plain_app)]
async fn r8_2_a_deprovision_that_fails_after_clearing_is_finished_by_running_it_again(
    app: Application,
) {
    let test = "r8_2_rerun";
    if driver() != TestDriver::Sqlite {
        return skipped(test, "the drop is made to fail on SQLite only");
    }
    let Some(url) = support::database_url(test) else {
        return;
    };
    let key = process_key("r82r");
    let keys = [key.clone()];
    with_central(&url, None, "plain", &app, &keys, || async {
        tenants().await.provision(&place(&key, None)).await.unwrap();
        let blocker =
            support::sqlite_dir().join(format!("{}.sqlite-journal", tenant_database(&key)));
        *ON_CLEAR.lock().unwrap_or_else(PoisonError::into_inner) = Some(blocker.clone());
        let first = tenants().await.deprovision(&placed(&key)).await;
        let cleared = rows().get(&key).map(|row| row.1.clone());
        let between = served(&key).await;
        // The operator removes what made the drop fail, and runs the deprovision again.
        let _ = std::fs::remove_dir_all(&blocker);
        let again = tenants().await.deprovision(&placed(&key)).await;
        let gone = !exists_on(&url, &tenant_database(&key)).await;
        let provisioned = tenants().await.provision(&placed(&key)).await;
        let _ = run(
            &app,
            &format!("tenants:drop-database --tenant={key} --force"),
        )
        .await;

        assert!(first.is_err(), "the drop was meant to fail: {first:?}");
        assert_eq!(
            cleared,
            Some(None),
            "the identity was cleared before the drop"
        );
        assert!(between.is_err(), "the half-dropped tenant was served");
        let again = again.expect("running the deprovision again finishes it");
        assert!(again.dropped && gone, "{again:?}");
        assert!(provisioned.is_ok(), "{provisioned:?}");
    })
    .await;
}

/// R8-2 under load, made certain. Tenant SQLite databases are in WAL mode, and the last
/// connection to close checkpoints the write-ahead log into the file. While another connection
/// keeps the database open, the `dropping` marker the deprovision writes is only in the `-wal`
/// sidecar. A drop that's refused must remove nothing, or the marker goes with the log and
/// running the deprovision again finds no marker and refuses. (The full suite once failed
/// `r8_2_a_deprovision_that_fails_after_clearing_is_finished_by_running_it_again` that way,
/// when a pool's close lagged.)
#[laravel::test(app = plain_app)]
async fn r8_2_a_refused_drop_keeps_the_write_ahead_log_of_an_open_database(app: Application) {
    let test = "r8_2_wal";
    if driver() != TestDriver::Sqlite {
        return skipped(test, "the drop is made to fail on SQLite only");
    }
    let Some(url) = support::database_url(test) else {
        return;
    };
    let key = process_key("r82w");
    let keys = [key.clone()];
    with_central(&url, None, "plain", &app, &keys, || async {
        tenants().await.provision(&place(&key, None)).await.unwrap();
        // Another connection keeps the database open, so the log isn't checkpointed.
        let held = support::direct_connection(&url, &tenant_database(&key));
        let status = text(&held, "SELECT status FROM tenant_provisioning WHERE id = 1").await;
        let blocker =
            support::sqlite_dir().join(format!("{}.sqlite-journal", tenant_database(&key)));
        *ON_CLEAR.lock().unwrap_or_else(PoisonError::into_inner) = Some(blocker.clone());
        let first = tenants().await.deprovision(&placed(&key)).await;
        let _ = std::fs::remove_dir_all(&blocker);
        let again = tenants().await.deprovision(&placed(&key)).await;
        held.close().await;
        let gone = !exists_on(&url, &tenant_database(&key)).await;
        if !gone {
            let _ = run(
                &app,
                &format!("tenants:drop-database --tenant={key} --force"),
            )
            .await;
        }

        assert_eq!(status.as_deref(), Ok("ready"), "{status:?}");
        assert!(first.is_err(), "the drop was meant to fail: {first:?}");
        let again = again.expect("running the deprovision again finishes it");
        assert!(again.dropped && gone, "{again:?}");
    })
    .await;
}

/// R8-1 (MySQL). A tenant provisioned before `mysql_tenant_users` was on, then given its own
/// account by `tenants:db-users`, keeps the views, routines and triggers its migrations made
/// with `DEFINER` the admin account. The tenant's account holds `ALL` on its database, so it can
/// put a function of its own under one of them and read another tenant's rows with the admin
/// account's rights. Needs a server that lets the account create a function: binary logging
/// off, or `log_bin_trust_function_creators` on.
#[laravel::test(app = adopted_app)]
async fn r8_1_an_adopted_mysql_tenants_account_reads_no_other_tenant_through_a_view(
    app: Application,
) {
    let test = "r8_1";
    if driver() != TestDriver::MySql {
        return skipped(test, "MySQL only");
    }
    let Some(url) = support::database_url(test) else {
        return;
    };
    let (a, b) = (process_key("r81a"), process_key("r81b"));
    let keys = [a.clone(), b.clone()];
    with_central(&url, None, "adopted", &app, &keys, || async {
        // Before the setting was on: the admin account provisions and migrates.
        let off = adopted_off_app();
        for key in &keys {
            place(key, None);
            let (code, out) = run(&off, &format!("tenants:create-database --tenant={key} --migrate")).await;
            assert_eq!(code, 0, "{out}");
        }
        // The setting on: accounts for the tenants that were there.
        let (code, out) = run(&app, "tenants:db-users").await;
        assert_eq!(code, 0, "{out}");
        tenancy::run(&placed(&b), async {
            support::query("INSERT INTO notes (id, body) VALUES (1, 'secret of b')")
                .statement()
                .await
                .unwrap();
        })
        .await
        .unwrap();

        let tenant = as_tenant_account(&url, &a).await;
        let other = tenant_database(&b);
        let direct = text(&tenant, &format!("SELECT body FROM `{other}`.notes")).await;
        assert!(direct.is_err(), "the account reads the other database directly: {direct:?}");
        let function = try_sql(
            &tenant,
            &format!(
                "CREATE FUNCTION r8_leak() RETURNS TEXT READS SQL DATA SQL SECURITY INVOKER \
                 RETURN (SELECT GROUP_CONCAT(body) FROM `{other}`.notes)"
            ),
        )
        .await;
        if let Err(error) = &function {
            tenant.close().await;
            return skipped(test, &format!("this server refuses the function ({error})"));
        }
        try_sql(&tenant, "RENAME TABLE notes TO notes_real").await.unwrap();
        try_sql(
            &tenant,
            "CREATE SQL SECURITY INVOKER VIEW notes AS SELECT 1 AS id, r8_leak() AS body",
        )
        .await
        .unwrap();
        // `notes_v` is the application's own view, `SELECT id, body FROM notes`.
        let leaked = text(&tenant, "SELECT body FROM notes_v").await;
        tenant.close().await;
        assert!(
            !matches!(&leaked, Ok(body) if body.contains("secret of b")),
            "tenant {a}'s own account read tenant {b}'s row through the application's view: {leaked:?}"
        );
    })
    .await;
}

/// R8-1, the rest. `tenants:db-users --dry-run` names every view, procedure and trigger an
/// adopted tenant's migrations made with the admin account as definer; the real run makes each
/// again with the tenant's own account as definer, and they still work as that account.
/// `tenants:doctor` reports an object made with another definer afterwards, and the next
/// `tenants:db-users` makes it the tenant's own.
#[laravel::test(app = adopted_app)]
async fn r8_1_db_users_makes_every_object_the_tenants_own_and_doctor_reports_the_rest(
    app: Application,
) {
    let test = "r8_1_objects";
    if driver() != TestDriver::MySql {
        return skipped(test, "MySQL only");
    }
    let Some(url) = support::database_url(test) else {
        return;
    };
    let key = process_key("r81o");
    let keys = [key.clone()];
    with_central(&url, None, "adopted", &app, &keys, || async {
        let off = adopted_off_app();
        place(&key, None);
        let (code, out) = run(&off, &format!("tenants:create-database --tenant={key} --migrate")).await;
        assert_eq!(code, 0, "{out}");
        let database = tenant_database(&key);
        let (_, admin) = support::admin_manager(&url);
        let admin = admin.expect("an admin connection");
        let definers = || async {
            let mut found = Vec::new();
            for sql in [
                "SELECT CONCAT(TABLE_NAME, ' ', DEFINER) FROM information_schema.VIEWS WHERE TABLE_SCHEMA = ?",
                "SELECT CONCAT(ROUTINE_NAME, ' ', DEFINER) FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = ?",
                "SELECT CONCAT(TRIGGER_NAME, ' ', DEFINER) FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = ?",
            ] {
                let rows = admin.query(support::q(sql)).bind(database.clone()).select().await.unwrap();
                for row in rows {
                    found.push(row.try_get::<String>(0usize).unwrap());
                }
            }
            found.sort();
            found
        };
        let before = definers().await;
        assert_eq!(before.len(), 3, "{before:?}");

        let (code, out) = run(&app, &format!("tenants:db-users --dry-run --tenant={key}")).await;
        assert_eq!(code, 0, "{out}");
        for name in ["view `notes_v`", "procedure `notes_touch`", "trigger `notes_bi`"] {
            assert!(out.contains(name), "the dry run doesn't name {name}: {out}");
        }
        assert_eq!(definers().await, before, "the dry run changed a definer");

        let (code, out) = run(&app, &format!("tenants:db-users --tenant={key}")).await;
        assert_eq!(code, 0, "{out}");
        let tenant = as_tenant_account(&url, &key).await;
        let own = text(&tenant, "SELECT CURRENT_USER()").await.unwrap();
        let after = definers().await;
        assert_eq!(after.len(), 3, "{after:?}");
        for object in &after {
            assert!(object.ends_with(&format!(" {own}")), "{object} isn't the tenant's own: {after:?}");
        }
        // They still work, as the tenant's account.
        try_sql(&tenant, "INSERT INTO notes (id, body) VALUES (7, '  padded  ')").await.unwrap();
        assert_eq!(text(&tenant, "SELECT body FROM notes_v WHERE id = 7").await.unwrap(), "padded");
        try_sql(&tenant, "CALL notes_touch()").await.unwrap();
        tenant.close().await;

        let (code, out) = run(&app, "tenants:doctor").await;
        assert!(
            !out.contains("Objects with another definer"),
            "doctor reports objects after db-users ({code}): {out}"
        );
        // One made afterwards by the admin account.
        try_sql(&admin, &format!("CREATE VIEW `{database}`.later_v AS SELECT id FROM `{database}`.notes"))
            .await
            .unwrap();
        let (code, out) = run(&app, "tenants:doctor").await;
        assert_ne!(code, 0, "{out}");
        assert!(out.contains("view `later_v`"), "doctor doesn't report it: {out}");
        let (code, out) = run(&app, &format!("tenants:db-users --tenant={key}")).await;
        assert_eq!(code, 0, "{out}");
        let (_, out) = run(&app, "tenants:doctor").await;
        assert!(!out.contains("later_v"), "doctor still reports it: {out}");
        admin.close().await;
    })
    .await;
}

/// R8-2 (PostgreSQL without per-tenant roles; MySQL). A tenant whose row is changed to name
/// another server is refused, but deprovisioning it (and scheduled deletion,
/// `tenants:drop-database` and `tenants:restore`) goes to the server the row names now and
/// drops the database of that name there, without comparing its identity.
#[laravel::test(app = plain_app)]
async fn r8_2_a_changed_server_name_drops_nothing_on_the_other_server(app: Application) {
    let test = "r8_2";
    let Some(url) = support::database_url(test) else {
        return;
    };
    let Some((server, password)) = second_server(test) else {
        return;
    };
    let server_admin = logging_in(&server, &password, admin_database());
    let key = process_key("r82");
    let keys = [key.clone()];
    with_central(&url, Some(&server_admin), "plain", &app, &keys, || async {
        let (code, out) = run(&app, &add_command("second", &server)).await;
        assert_eq!(code, 0, "{out}");
        tenants().await.provision(&place(&key, None)).await.unwrap();
        let name = tenant_database(&key);
        // A database of the same name on the second server: not this tenant's.
        let (manager, admin) = support::admin_manager(&server_admin);
        manager.create(&name).await.unwrap();
        if let Some(admin) = admin {
            admin.close().await;
        }
        if let Some(row) = rows().get_mut(&key) {
            row.0 = Some("second".to_owned());
        }
        assert!(served(&key).await.is_err(), "the moved tenant is served");
        let report = tenants().await.deprovision(&placed(&key)).await;
        let survived = exists_on(&server_admin, &name).await;
        if let Some(row) = rows().get_mut(&key) {
            row.0 = None;
        }
        assert!(
            survived,
            "deprovisioning dropped {name} on the second server, which was never this tenant's: {report:?}"
        );
    })
    .await;
}

/// R8-2, the other paths. With the tenant's row changed to name a server where a database of
/// its name belongs to someone else, `tenants:drop-database`, `tenants:delete-due`,
/// `tenants:restore`, `tenants:backup` and `tenants:usage` each refuse it before anything is
/// dropped or read: the other database is still there, no backup of it is written, and the
/// tenant's row is untouched. A restore refuses it empty, too: on MySQL it may replace a database
/// with nothing in it, but only with a backup taken on that server.
#[laravel::test(app = plain_app)]
async fn r8_2_no_command_drops_or_reads_the_other_servers_database(app: Application) {
    let test = "r8_2_commands";
    let Some(url) = support::database_url(test) else {
        return;
    };
    let Some((server, password)) = second_server(test) else {
        return;
    };
    let server_admin = logging_in(&server, &password, admin_database());
    let key = process_key("r82c");
    let keys = [key.clone()];
    with_central(&url, Some(&server_admin), "plain", &app, &keys, || async {
        let (code, out) = run(&app, &add_command("second", &server)).await;
        assert_eq!(code, 0, "{out}");
        tenants().await.provision(&place(&key, None)).await.unwrap();
        let name = tenant_database(&key);
        // A backup of the tenant's own database, taken while its row names its own server.
        let dir =
            std::env::temp_dir().join(format!("tenancy_test_r8_2_{}_{}", std::process::id(), key));
        let _ = std::fs::remove_dir_all(&dir);
        let (code, out) = run(
            &app,
            &format!(
                "tenants:backup --to={} --tenant={key}",
                dir.join("own").display()
            ),
        )
        .await;
        assert_eq!(code, 0, "{out}");
        let file = std::fs::read_dir(dir.join("own"))
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .find(|path| path.extension().is_some_and(|ext| ext != "manifest"))
            .expect("the backup file");

        let (manager, admin) = support::admin_manager(&server_admin);
        manager.create(&name).await.unwrap();
        if let Some(admin) = admin {
            admin.close().await;
        }
        let identity = rows().get(&key).and_then(|row| row.1.clone());
        if let Some(row) = rows().get_mut(&key) {
            row.0 = Some("second".to_owned());
        }
        laravel_rust_tenancy::deletion::schedule(&*tenants().await, &key, Duration::ZERO)
            .await
            .unwrap();

        let restore = format!(
            "tenants:restore --tenant={key} --from={} --force",
            file.display()
        );
        let empty = run(&app, &restore).await;
        let empty_survived = exists_on(&server_admin, &name).await;
        // Someone else's, with something in it.
        let theirs = laravel::db::manager()
            .connect(ConnectionConfig::new(logging_in(&server, &password, &name)))
            .unwrap();
        let made = theirs
            .query("CREATE TABLE theirs (id BIGINT PRIMARY KEY)")
            .statement()
            .await;
        theirs.close().await;

        let commands = [
            format!("tenants:usage --tenant={key}"),
            format!(
                "tenants:backup --to={} --tenant={key}",
                dir.join("other").display()
            ),
            restore,
            format!("tenants:drop-database --tenant={key} --force"),
            "tenants:delete-due".to_owned(),
        ];
        let mut outcomes = Vec::new();
        for command in &commands {
            let (code, out) = run(&app, command).await;
            outcomes.push((command.clone(), code, out));
        }
        let survived = exists_on(&server_admin, &name).await;
        let written = std::fs::read_dir(dir.join("other")).map_or(0, Iterator::count);
        let kept = rows().get(&key).and_then(|row| row.1.clone());
        let handled = DELETED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&key);
        let _ = laravel::db::connection(support::CENTRAL)
            .unwrap()
            .query(support::q("DELETE FROM tenant_deletions"))
            .statement()
            .await;
        if let Some(row) = rows().get_mut(&key) {
            row.0 = None;
        }
        let _ = std::fs::remove_dir_all(&dir);
        made.unwrap();
        assert_ne!(empty.0, 0, "restored over an empty database: {}", empty.1);
        assert!(
            empty.1.contains("refusing to touch") || empty.1.contains("the backup was taken on"),
            "{}",
            empty.1
        );
        assert!(empty_survived, "the empty {name} was dropped: {}", empty.1);
        for (command, code, out) in &outcomes {
            assert_ne!(*code, 0, "`{command}` succeeded: {out}");
            assert!(
                out.contains("refusing to touch"),
                "`{command}` didn't refuse for want of the tenant's identity: {out}"
            );
        }
        assert!(
            survived,
            "{name} on the second server was dropped: {outcomes:?}"
        );
        assert_eq!(
            written, 0,
            "a backup of the other server's database was written"
        );
        assert_eq!(kept, identity, "the tenant's stored identity changed");
        assert!(!handled, "the deletion handler ran");
    })
    .await;
}

/// R8-3 (PostgreSQL without per-tenant roles; SQLite). A deprovision that runs between a
/// claim's identity write and its rename clears the identity and finds no database; the claim
/// goes on, never looks at the row again, and reports a ready tenant. The tenant is then
/// refused: its database carries an identity its row no longer holds.
#[laravel::test(app = pool_app)]
async fn r8_3_a_claim_that_reports_success_leaves_a_tenant_that_is_served(app: Application) {
    let test = "r8_3";
    if driver() == TestDriver::MySql {
        return skipped(test, "the pool is PostgreSQL and SQLite only");
    }
    let Some(url) = support::database_url(test) else {
        return;
    };
    let key = process_key("r83");
    let keys = [key.clone()];
    with_central(&url, None, "pool", &app, &keys, || async {
        let (code, out) = run(&app, "tenants:pending-create 1").await;
        assert_eq!(code, 0, "{out}");
        let tenant = place(&key, None);
        // Another process deprovisions the tenant right after the claim stored its identity.
        HOOK.store(HOOK_DEPROVISION, Ordering::SeqCst);
        let claimed = tenants().await.provision_from_pending(&tenant).await;
        HOOK.store(NO_HOOK, Ordering::SeqCst);
        let Ok(report) = claimed else {
            // Refusing the claim is a right answer.
            return;
        };
        let now = served(&key).await;
        assert!(
            now.is_ok(),
            "the claim reported {report:?}, the row holds {:?}, and the tenant is refused: {now:?}",
            rows().get(&key)
        );
    })
    .await;
    let _ = run(&app, "tenants:pending-clear").await;
}

/// R8-4 (MySQL). With `mysql_tenant_users` on, tenant migrations run as the tenant's own
/// account, so a view or trigger they make has that account as its definer. `tenants:restore`
/// drops the live database, then `mysql` loads the dump as the admin account, which may not
/// create an object with another definer (error 1227): the restore fails with the tenant's
/// database gone.
#[laravel::test(app = mysql_users_app)]
async fn r8_4_a_mysql_tenant_with_its_own_account_restores(app: Application) {
    let test = "r8_4";
    if driver() != TestDriver::MySql {
        return skipped(test, "MySQL only");
    }
    let Some(url) = support::database_url(test) else {
        return;
    };
    let key = process_key("r84");
    let keys = [key.clone()];
    with_central(&url, None, "myusers", &app, &keys, || async {
        tenants().await.provision(&place(&key, None)).await.unwrap();
        tenancy::run(&placed(&key), async {
            support::query("INSERT INTO notes (id, body) VALUES (1, 'kept')")
                .statement()
                .await
                .unwrap();
        })
        .await
        .unwrap();
        let dir = std::env::temp_dir().join(format!("tenancy_test_r8_4_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (code, out) = run(
            &app,
            &format!("tenants:backup --to={} --tenant={key}", dir.display()),
        )
        .await;
        assert_eq!(code, 0, "{out}");
        let file = dir.join(format!("{key}.sql"));
        let (code, out) = run(
            &app,
            &format!(
                "tenants:restore --tenant={key} --from={} --force",
                file.display()
            ),
        )
        .await;
        let kept = tenancy::run(&placed(&key), async {
            support::scalar("SELECT body FROM notes WHERE id = 1").await
        })
        .await
        .map_err(|error| error.to_string());
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            code == 0 && kept.as_deref() == Ok("kept"),
            "restore exited {code} ({out}); the tenant afterwards: {kept:?}"
        );
    })
    .await;
}

/// R8-4, a stored procedure. With per-tenant users, a tenant whose migrations made a view, a
/// procedure and a trigger is backed up (as its own account, the procedure's definer, since the
/// admin account may not read it) and restored, with its objects still its own and working.
#[laravel::test(app = mysql_routines_app)]
async fn r8_4_a_mysql_tenant_with_a_stored_procedure_backs_up_and_restores(app: Application) {
    let test = "r8_4_routines";
    if driver() != TestDriver::MySql {
        return skipped(test, "MySQL only");
    }
    let Some(url) = support::database_url(test) else {
        return;
    };
    let key = process_key("r84r");
    let keys = [key.clone()];
    with_central(&url, None, "myroutines", &app, &keys, || async {
        tenants().await.provision(&place(&key, None)).await.unwrap();
        tenancy::run(&placed(&key), async {
            support::query("INSERT INTO notes (id, body) VALUES (1, 'kept')")
                .statement()
                .await
                .unwrap();
        })
        .await
        .unwrap();
        let dir = std::env::temp_dir().join(format!(
            "tenancy_test_r8_4r_{}_{key}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let (code, out) = run(
            &app,
            &format!("tenants:backup --to={} --tenant={key}", dir.display()),
        )
        .await;
        assert_eq!(code, 0, "a tenant with a stored procedure isn't backed up: {out}");
        let file = dir.join(format!("{key}.sql"));
        let dump = std::fs::read_to_string(&file).unwrap();
        assert!(dump.contains("PROCEDURE `notes_touch`"), "the procedure isn't in the dump");
        let (code, out) = run(
            &app,
            &format!(
                "tenants:restore --tenant={key} --from={} --force",
                file.display()
            ),
        )
        .await;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(code, 0, "{out}");
        let tenant = as_tenant_account(&url, &key).await;
        let body = text(&tenant, "SELECT body FROM notes_v WHERE id = 1").await;
        let called = try_sql(&tenant, "CALL notes_touch()").await;
        let own = text(&tenant, "SELECT CURRENT_USER()").await.unwrap();
        let database = tenant_database(&key);
        let definers = text(
            &tenant,
            &format!(
                "SELECT GROUP_CONCAT(DISTINCT DEFINER) FROM (\
                 SELECT DEFINER FROM information_schema.VIEWS WHERE TABLE_SCHEMA = '{database}' \
                 UNION SELECT DEFINER FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = '{database}' \
                 UNION SELECT DEFINER FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = '{database}') d"
            ),
        )
        .await;
        tenant.close().await;
        assert_eq!(body.as_deref(), Ok("kept"));
        assert!(called.is_ok(), "{called:?}");
        assert_eq!(definers, Ok(own), "the restored objects aren't the tenant's own");
    })
    .await;
}

/// R8-4, a failed restore. The restore tool fails, loading nothing. On PostgreSQL the backup is
/// loaded into a scratch database first, so the tenant's live database is untouched and still
/// served. MySQL can't rename a database, so it loads in place: the tenant is refused (its
/// database is marked `provisioning`), and running the restore again finishes it. SQLite copies
/// the file itself.
#[laravel::test(app = failing_restore_app)]
async fn r8_4_a_failed_restore_leaves_the_live_database_or_is_finished_by_running_it_again(
    app: Application,
) {
    let test = "r8_4_failed";
    if driver() == TestDriver::Sqlite {
        return skipped(test, "SQLite copies the file itself");
    }
    let Some(url) = support::database_url(test) else {
        return;
    };
    let key = process_key("r84f");
    let keys = [key.clone()];
    with_central(&url, None, "failing", &app, &keys, || async {
        let body = || async {
            tenancy::run(&placed(&key), async {
                support::scalar("SELECT body FROM notes WHERE id = 1").await
            })
            .await
            .map_err(|error| error.to_string())
        };
        tenants().await.provision(&place(&key, None)).await.unwrap();
        tenancy::run(&placed(&key), async {
            support::query("INSERT INTO notes (id, body) VALUES (1, 'backed up')")
                .statement()
                .await
                .unwrap();
        })
        .await
        .unwrap();
        let dir =
            std::env::temp_dir().join(format!("tenancy_test_r8_4f_{}_{key}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (code, out) = run(
            &app,
            &format!("tenants:backup --to={} --tenant={key}", dir.display()),
        )
        .await;
        assert_eq!(code, 0, "{out}");
        tenancy::run(&placed(&key), async {
            support::query("UPDATE notes SET body = 'current' WHERE id = 1")
                .statement()
                .await
                .unwrap();
        })
        .await
        .unwrap();
        let file = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .find(|path| path.extension().is_some_and(|ext| ext != "manifest"))
            .expect("the backup file");
        let restore = format!(
            "tenants:restore --tenant={key} --from={} --force",
            file.display()
        );
        let flag = failing_restore_dir().join("fail_restore");
        std::fs::write(&flag, b"").unwrap();
        let (failed, failed_out) = run(&app, &restore).await;
        let _ = std::fs::remove_file(&flag);
        let after_failure = body().await;
        let (code, out) = run(&app, &restore).await;
        let after_retry = body().await;
        let _ = std::fs::remove_dir_all(&dir);
        assert_ne!(
            failed, 0,
            "the restore succeeded with a failing tool: {failed_out}"
        );
        if driver() == TestDriver::Postgres {
            assert_eq!(
                after_failure.as_deref(),
                Ok("current"),
                "a failed restore changed the live database: {failed_out}"
            );
        } else {
            assert!(
                after_failure.is_err(),
                "a half-restored tenant is served: {after_failure:?}"
            );
            assert!(failed_out.contains("Run the restore again"), "{failed_out}");
        }
        assert_eq!(code, 0, "the second run didn't finish the restore: {out}");
        assert_eq!(after_retry.as_deref(), Ok("backed up"));
    })
    .await;
}

/// R8-5 (SQLite). A claim killed between the hard link and the unlink of its rename leaves one
/// file under both names. Every path then refuses it as "not a regular file", the commands the
/// documentation gives for a stale claim included.
#[laravel::test(app = pool_app)]
async fn r8_5_a_sqlite_claim_killed_mid_rename_can_be_cleared(app: Application) {
    let test = "r8_5";
    if driver() != TestDriver::Sqlite {
        return skipped(test, "SQLite only");
    }
    let Some(url) = support::database_url(test) else {
        return;
    };
    let key = process_key("r85");
    let keys = [key.clone()];
    with_central(&url, None, "pool", &app, &keys, || async {
        let (code, out) = run(&app, "tenants:pending-create 1").await;
        assert_eq!(code, 0, "{out}");
        let name = pool_names().await.remove(0);
        let dir = support::sqlite_dir();
        let from = dir.join(format!("{name}.sqlite"));
        let to = dir.join(format!("{}.sqlite", tenant_database(&key)));
        // The claim as it stood when it was killed: the row taken two hours ago, the identity
        // stored, the new name linked, the old one not yet removed.
        place(&key, None);
        let central = laravel::db::connection(support::CENTRAL).unwrap();
        central
            .query(support::q(
                "UPDATE tenant_pending_databases SET state = 'claiming', claimed_by = ?, \
                 claimed_at = datetime('now', '-2 hours')",
            ))
            .bind(key.as_str())
            .statement()
            .await
            .unwrap();
        let identity = central
            .query(support::q("SELECT identity FROM tenant_pending_databases"))
            .scalar::<String>()
            .await
            .unwrap()
            .unwrap();
        if let Some(row) = rows().get_mut(&key) {
            row.1 = Some(identity);
        }
        std::fs::hard_link(&from, &to).unwrap();

        let cleared = run(&app, "tenants:pending-clear --stale=60").await;
        let dropped = run(&app, &format!("tenants:drop-database --tenant={key} --force")).await;
        let _ = std::fs::remove_file(&from);
        let _ = std::fs::remove_file(&to);
        let _ = central
            .query(support::q("DELETE FROM tenant_pending_databases"))
            .statement()
            .await;
        assert!(
            cleared.0 == 0 || dropped.0 == 0,
            "neither command recovers it: pending-clear --stale: {cleared:?}; drop-database: {dropped:?}"
        );
    })
    .await;
}

/// R8-5 (SQLite). A file the pool can't use (a claim stopped in the middle of its rename, a
/// symlink under the pending prefix) never stops `tenants:pending-list` or
/// `tenants:pending-clear` for the rest of the pool; `--stale` then finishes the rename, and
/// `tenants:migrate` the tenant.
#[laravel::test(app = pool_app)]
async fn r8_5_one_file_the_pool_cannot_use_never_blocks_the_rest(app: Application) {
    let test = "r8_5";
    if driver() != TestDriver::Sqlite {
        return skipped(test, "SQLite only");
    }
    let Some(url) = support::database_url(test) else {
        return;
    };
    let key = process_key("r85b");
    let keys = [key.clone()];
    with_central(&url, None, "pool", &app, &keys, || async {
        let (code, out) = run(&app, "tenants:pending-create 3").await;
        assert_eq!(code, 0, "{out}");
        let names = pool_names().await;
        let (stuck, other, swapped) = (names[0].clone(), names[1].clone(), names[2].clone());
        let dir = support::sqlite_dir();
        let from = dir.join(format!("{stuck}.sqlite"));
        let to = dir.join(format!("{}.sqlite", tenant_database(&key)));
        let other_file = dir.join(format!("{other}.sqlite"));
        // A claim of `stuck` killed between the link and the unlink, two hours ago.
        place(&key, None);
        let central = laravel::db::connection(support::CENTRAL).unwrap();
        central
            .query(support::q(
                "UPDATE tenant_pending_databases SET state = 'claiming', claimed_by = ?, \
                 claimed_at = datetime('now', '-2 hours') WHERE name = ?",
            ))
            .bind(key.as_str())
            .bind(stuck.as_str())
            .statement()
            .await
            .unwrap();
        let identity = central
            .query(support::q(
                "SELECT identity FROM tenant_pending_databases WHERE name = ?",
            ))
            .bind(stuck.as_str())
            .scalar::<String>()
            .await
            .unwrap()
            .unwrap();
        tenancy::run(&placed(&key), async {}).await.ok();
        // The claim had stored the identity and marked the database as the tenant's.
        if let Some(row) = rows().get_mut(&key) {
            row.1 = Some(identity.clone());
        }
        {
            let connection = support::Raw::connect(&format!("sqlite://{}?mode=rw", from.display()))
                .await
                .unwrap();
            connection
                .run("UPDATE tenant_provisioning SET status = 'provisioning' WHERE id = 1")
                .await
                .ok();
            connection.close().await;
        }
        std::fs::hard_link(&from, &to).unwrap();
        // And a symlink under the pending prefix, to a file outside the directory.
        let outside =
            std::env::temp_dir().join(format!("tenancy_test_r8_5_{}", std::process::id()));
        std::fs::write(&outside, b"not a database").unwrap();
        let link = dir.join(format!("{PENDING_PREFIX}zzlink.sqlite"));
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        // And a recorded pending database whose file was swapped for a symlink to it.
        let swapped_file = dir.join(format!("{swapped}.sqlite"));
        std::fs::remove_file(&swapped_file).unwrap();
        std::os::unix::fs::symlink(&outside, &swapped_file).unwrap();

        let listed = run(&app, "tenants:pending-list").await;
        let cleared = run(&app, "tenants:pending-clear --unrecorded").await;
        let other_left = other_file.exists();
        let link_left = std::fs::symlink_metadata(&link).is_ok()
            && std::fs::symlink_metadata(&swapped_file).is_ok();
        let outside_left = outside.exists();
        let both_names = from.exists() && to.exists();
        let finished = run(&app, "tenants:pending-clear --stale=60").await;
        let renamed = !from.exists() && to.exists();
        let migrated = run(&app, &format!("tenants:migrate --tenant={key}")).await;
        let now = served(&key).await;

        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_file(&swapped_file);
        let _ = std::fs::remove_file(&outside);
        let _ = std::fs::remove_file(&from);
        let _ = std::fs::remove_file(&to);
        let _ = central
            .query(support::q("DELETE FROM tenant_pending_databases"))
            .statement()
            .await;

        assert_eq!(listed.0, 0, "pending-list stopped: {}", listed.1);
        assert!(
            listed.1.contains(&other)
                && listed.1.contains("stopped in the middle of its rename")
                && listed.1.contains("can't be looked at"),
            "pending-list didn't list the pool: {}",
            listed.1
        );
        assert!(
            !other_left,
            "pending-clear didn't clear the rest of the pool: {cleared:?}"
        );
        assert!(
            link_left && outside_left && both_names,
            "pending-clear touched what it can't use: {cleared:?}"
        );
        assert!(
            cleared.1.contains(&format!("{swapped}: left as it is"))
                && cleared
                    .1
                    .contains(&format!("{PENDING_PREFIX}zzlink: left as it is")),
            "pending-clear didn't say what it left: {cleared:?}"
        );
        assert_ne!(
            cleared.0, 0,
            "pending-clear left two and succeeded: {cleared:?}"
        );
        assert!(
            finished.1.contains("the rename was finished"),
            "--stale didn't finish the rename: {finished:?}"
        );
        assert!(renamed, "--stale didn't finish the rename: {}", finished.1);
        assert_eq!(migrated.0, 0, "the tenant wasn't finished: {}", migrated.1);
        assert_eq!(now.as_deref(), Ok("served"), "{migrated:?}");
    })
    .await;
    let _ = run(&app, "tenants:pending-clear").await;
}

/// R8-6 (every driver; the same order of steps is in 0.2.0-beta.2). A provisioning run killed
/// after `CREATE DATABASE` and before the marker is written leaves a row with an identity and
/// an empty database. `resume_provisioning` refuses it as "another tenant's database".
#[laravel::test(app = plain_app)]
#[ignore = "R8-6: fails on every driver: a run killed between CREATE DATABASE and the marker can't be resumed"]
async fn r8_6_a_run_killed_before_its_marker_can_be_resumed(app: Application) {
    let test = "r8_6";
    let Some(url) = support::database_url(test) else {
        return;
    };
    let key = process_key("r86");
    let keys = [key.clone()];
    with_central(&url, None, "plain", &app, &keys, || async {
        place(&key, None);
        if let Some(row) = rows().get_mut(&key) {
            row.1 = Some("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".to_owned());
        }
        let (manager, admin) = support::admin_manager(&url);
        manager.create(&tenant_database(&key)).await.unwrap();
        if let Some(admin) = admin {
            admin.close().await;
        }
        let resumed = tenants()
            .await
            .resume_provisioning(
                &placed(&key),
                laravel_rust_tenancy::provisioning::IfReady::Refuse,
            )
            .await;
        let refused = resumed
            .err()
            .map_or_else(String::new, |error| error.to_string());
        assert!(
            refused.is_empty(),
            "the killed run can't be resumed: {refused}"
        );
    })
    .await;
}

/// R8-7 (every driver). A lifecycle listener that panics isn't caught as one that returns an
/// error is. In `tenants:delete-due` the panic comes after the database is dropped and before
/// the application's handler: the tenant's row stays, the deletion stays claimed and can't be
/// cancelled, and every retry panics the same way.
#[laravel::test(app = plain_app)]
#[ignore = "R8-7: fails on every driver: a panicking TenantDeprovisioned listener leaves a scheduled deletion half-done"]
async fn r8_7_a_panicking_listener_does_not_leave_a_deletion_half_done(app: Application) {
    use futures_util::FutureExt as _;
    let test = "r8_7";
    let Some(url) = support::database_url(test) else {
        return;
    };
    // The listener `build` registers panics for keys that start with `r8panic`.
    let key = process_key("r8panic");
    let keys = [key.clone()];
    with_central(&url, None, "plain", &app, &keys, || async {
        place(&key, None);
        let (code, out) = run(
            &app,
            &format!("tenants:create-database --tenant={key} --migrate"),
        )
        .await;
        assert_eq!(code, 0, "{out}");
        laravel_rust_tenancy::deletion::schedule(&*tenants().await, &key, Duration::ZERO)
            .await
            .unwrap();
        let swept = std::panic::AssertUnwindSafe(Box::pin(async {
            let deletions = laravel::resolve::<TenantDeletions>().await.unwrap();
            laravel_rust_tenancy::deletion::delete_due(&*tenants().await, &deletions)
                .await
                .map(|report| report.deleted.len())
                .map_err(|error| error.to_string())
        }))
        .catch_unwind()
        .await;
        let handled = DELETED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&key);
        let dropped = !exists_on(&url, &tenant_database(&key)).await;
        let _ = laravel::db::connection(support::CENTRAL)
            .unwrap()
            .query(support::q("DELETE FROM tenant_deletions"))
            .statement()
            .await;
        // The cleanup would deprovision the tenant again, and the listener panic again.
        rows().remove(&key);
        assert!(
            handled || !dropped,
            "the database was dropped and the application's handler never ran (the sweep: {:?})",
            swept.map_err(|_| "panicked")
        );
    })
    .await;
}

/// R8-8 (PostgreSQL, MySQL). `tenants:backup` has the tool write the dump with the process's
/// umask and narrows it to `0600` only once the dump is complete. In a directory that already
/// existed, which is used as it is, the tenant's data is readable by others while it's written.
#[laravel::test(app = wrapped_tools_app)]
async fn r8_8_a_dump_is_never_readable_by_others(app: Application) {
    let test = "r8_8";
    if driver() == TestDriver::Sqlite {
        return skipped(test, "SQLite copies the file itself");
    }
    let Some(url) = support::database_url(test) else {
        return;
    };
    let key = process_key("r88");
    let keys = [key.clone()];
    with_central(&url, None, "wrapped", &app, &keys, || async {
        tenants().await.provision(&place(&key, None)).await.unwrap();
        // A directory that's already there, as an operator's backup volume would be.
        let dir = std::env::temp_dir().join(format!("tenancy_test_r8_8_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let (code, out) = run(
            &app,
            &format!("tenants:backup --to={} --tenant={key}", dir.display()),
        )
        .await;
        let mode_file = std::env::temp_dir()
            .join(format!("tenancy_test_r8_wrap_{}", std::process::id()))
            .join("mode");
        let mode = std::fs::read_to_string(&mode_file).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(mode_file.parent().unwrap());
        assert_eq!(code, 0, "{out}");
        let mode = u32::from_str_radix(mode.trim(), 8).expect("the wrapper recorded a mode");
        assert_eq!(
            mode & 0o077,
            0,
            "when the tool finished, the dump's mode was {mode:o} in a directory others can enter"
        );
    })
    .await;
}

/// R8-9 (every driver). The manifest doesn't record the database identity, so a backup taken
/// before the tenant's database was replaced (deprovisioned and provisioned again) is accepted;
/// the live database is dropped, the old one loaded, and only then is its identity found not to
/// be the tenant's. The command fails with the tenant's current data gone.
#[laravel::test(app = plain_app)]
async fn r8_9_a_backup_that_cannot_be_served_is_refused_before_the_drop(app: Application) {
    let test = "r8_9";
    let Some(url) = support::database_url(test) else {
        return;
    };
    let key = process_key("r89");
    let keys = [key.clone()];
    with_central(&url, None, "plain", &app, &keys, || async {
        let note = |sql: &'static str| async move {
            support::query(sql).statement().await.unwrap();
        };
        tenants().await.provision(&place(&key, None)).await.unwrap();
        tenancy::run(
            &placed(&key),
            note("INSERT INTO notes (id, body) VALUES (1, 'first')"),
        )
        .await
        .unwrap();
        let dir = std::env::temp_dir().join(format!("tenancy_test_r8_9_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (code, out) = run(
            &app,
            &format!("tenants:backup --to={} --tenant={key}", dir.display()),
        )
        .await;
        assert_eq!(code, 0, "{out}");
        // The tenant's database is replaced: a new identity.
        tenants().await.deprovision(&placed(&key)).await.unwrap();
        tenants().await.provision(&placed(&key)).await.unwrap();
        tenancy::run(
            &placed(&key),
            note("INSERT INTO notes (id, body) VALUES (1, 'second')"),
        )
        .await
        .unwrap();

        let file = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .find(|path| path.extension().is_some_and(|ext| ext != "manifest"))
            .expect("the backup file");
        let (code, out) = run(
            &app,
            &format!(
                "tenants:restore --tenant={key} --from={} --force",
                file.display()
            ),
        )
        .await;
        let now = tenancy::run(&placed(&key), async {
            support::scalar("SELECT body FROM notes WHERE id = 1").await
        })
        .await
        .map_err(|error| error.to_string());
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            code == 0 || now.as_deref() == Ok("second"),
            "the restore failed ({out}) and the tenant's current data is gone: {now:?}"
        );
    })
    .await;
}

/// R8-10 (PostgreSQL, SQLite). `tenants:pending-create` killed after it recorded a row leaves
/// the row in state `creating`. `--fill` counts it as part of the pool for ever, so the pool
/// stays short by one for each, and nothing reports it but `tenants:pending-list`.
#[laravel::test(app = pool_app)]
#[ignore = "R8-10: fails on PostgreSQL and SQLite: --fill counts a row a killed run left in `creating`"]
async fn r8_10_fill_does_not_count_a_row_left_creating(app: Application) {
    let test = "r8_10";
    if driver() == TestDriver::MySql {
        return skipped(test, "the pool is PostgreSQL and SQLite only");
    }
    let Some(url) = support::database_url(test) else {
        return;
    };
    with_central(&url, None, "pool", &app, &[], || async {
        let central = laravel::db::connection(support::CENTRAL).unwrap();
        let old = if driver() == TestDriver::Sqlite {
            "datetime('now', '-2 days')"
        } else {
            "CURRENT_TIMESTAMP - INTERVAL '2 days'"
        };
        central
            .query(support::q(&format!(
                "INSERT INTO tenant_pending_databases (name, identity, state, migrations, created_at) \
                 VALUES ('{PENDING_PREFIX}killedkilledkilledkilled', 'BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB', \
                 'creating', '', {old})"
            )))
            .unprepared()
            .await
            .unwrap();
        let (code, out) = run(&app, "tenants:pending-create --fill").await;
        let available = central
            .query(support::q(
                "SELECT COUNT(*) FROM tenant_pending_databases WHERE state = 'available'",
            ))
            .scalar::<i64>()
            .await
            .unwrap()
            .unwrap_or_default();
        let _ = run(&app, "tenants:pending-clear").await;
        assert_eq!(code, 0, "{out}");
        assert_eq!(
            available, 2,
            "`pending_pool_size` is 2 and a two-day-old `creating` row was counted as one of them"
        );
    })
    .await;
}

/// R8-11 (PostgreSQL, SQLite). `tenants:pending-clear --unrecorded` drops every database under
/// the pending prefix that this application's table doesn't record, without looking for a
/// pending marker: another application's pool on the same server, or any database that merely
/// has the prefix.
#[laravel::test(app = pool_app)]
async fn r8_11_unrecorded_drops_only_what_carries_a_pending_marker(app: Application) {
    let test = "r8_11";
    if driver() == TestDriver::MySql {
        return skipped(test, "the pool is PostgreSQL and SQLite only");
    }
    let Some(url) = support::database_url(test) else {
        return;
    };
    with_central(&url, None, "pool", &app, &[], || async {
        // Not a pending database: it has the prefix, some data, and no marker.
        let name = format!("{PENDING_PREFIX}{}", process_key("notpending"));
        let (manager, admin) = support::admin_manager(&url);
        if manager.exists(&name).await.unwrap() {
            manager.drop(&name).await.unwrap();
        }
        if driver() == TestDriver::Sqlite {
            std::fs::write(support::sqlite_dir().join(format!("{name}.sqlite")), b"").unwrap();
        } else {
            let admin = admin.as_ref().expect("an admin connection");
            admin
                .query(support::q(&format!("CREATE DATABASE \"{name}\"")))
                .unprepared()
                .await
                .unwrap();
            let inside = support::direct_connection(&url, &name);
            inside
                .query(support::q("CREATE TABLE ledger (id BIGINT PRIMARY KEY)"))
                .unprepared()
                .await
                .unwrap();
            inside.close().await;
        }
        let (code, out) = run(&app, "tenants:pending-clear --unrecorded").await;
        let survived = manager.exists(&name).await.unwrap();
        if survived {
            if driver() == TestDriver::Sqlite {
                let _ = std::fs::remove_file(support::sqlite_dir().join(format!("{name}.sqlite")));
            } else if let Some(admin) = &admin {
                let _ = admin
                    .query(support::q(&format!("DROP DATABASE \"{name}\"")))
                    .unprepared()
                    .await;
            }
        }
        if let Some(admin) = admin {
            admin.close().await;
        }
        assert!(
            survived,
            "{name} carried no pending marker and was dropped ({code}: {out})"
        );
    })
    .await;
}

/// R8-12 (every driver). Provisioning that loses to a concurrent deprovision fails with
/// `IdentityConflict`, whose message says "nothing was created or dropped". The database it
/// created is still there, empty and unready, and a retry is refused until an operator drops it.
///
/// Since the drop lock a deprovision waits for the run instead. What still clears the row in
/// between is an older version during a deploy, or a person, and that's what happens here.
#[laravel::test(app = plain_app)]
async fn r8_12_an_identity_conflict_leaves_nothing_behind(app: Application) {
    let test = "r8_12";
    let Some(url) = support::database_url(test) else {
        return;
    };
    let key = process_key("r812");
    let keys = [key.clone()];
    with_central(&url, None, "plain", &app, &keys, || async {
        let tenant = place(&key, None);
        HOOK.store(HOOK_FORGET, Ordering::SeqCst);
        let made = tenants().await.provision(&tenant).await;
        HOOK.store(NO_HOOK, Ordering::SeqCst);
        let Err(error) = made else {
            return;
        };
        let message = error.to_string();
        let left = exists_on(&url, &tenant_database(&key)).await;
        let _ = run(
            &app,
            &format!("tenants:drop-database --tenant={key} --force"),
        )
        .await;
        assert!(
            !(message.contains("nothing was created") && left),
            "the error says nothing was created, and the database is there: {message}"
        );
    })
    .await;
}

/// R8-12 (every driver). A provisioning run that finds, after creating the database, that the
/// row doesn't hold the identity it stored (a concurrent deprovision cleared it, or the finder
/// said `Ignored` for a tenant that tracks identities) drops the database it created, and a
/// retry provisions the tenant.
#[laravel::test(app = plain_app)]
async fn r8_12_a_run_that_loses_removes_the_database_it_created(app: Application) {
    let test = "r8_12";
    let Some(url) = support::database_url(test) else {
        return;
    };
    let raced = process_key("r812a");
    let ignored = process_key("r812b");
    let keys = [raced.clone(), ignored.clone()];
    with_central(&url, None, "plain", &app, &keys, || async {
        // The row is cleared between the identity write and the database's creation.
        let tenant = place(&raced, None);
        HOOK.store(HOOK_FORGET, Ordering::SeqCst);
        let made = tenants().await.provision(&tenant).await;
        HOOK.store(NO_HOOK, Ordering::SeqCst);
        let raced_error = made.err().map(|error| error.to_string());
        let raced_left = exists_on(&url, &tenant_database(&raced)).await;
        let raced_retry = tenants().await.provision(&placed(&raced)).await;

        // A finder that says `Ignored` though its tenants track identities.
        let tenant = place(&ignored, None);
        FINDER.store(IGNORES, Ordering::SeqCst);
        let made = tenants().await.provision(&tenant).await;
        FINDER.store(HONEST, Ordering::SeqCst);
        let ignored_error = made.err().map(|error| error.to_string());
        let ignored_left = exists_on(&url, &tenant_database(&ignored)).await;

        for key in &keys {
            let _ = run(
                &app,
                &format!("tenants:drop-database --tenant={key} --force"),
            )
            .await;
        }
        let raced_error = raced_error.expect("the race was lost");
        assert!(
            raced_error.contains("left nothing of its own behind") && !raced_left,
            "the run that lost left its database: {raced_error}"
        );
        assert!(raced_retry.is_ok(), "the retry failed: {raced_retry:?}");
        let ignored_error = ignored_error.expect("an ignored write is refused");
        assert!(
            ignored_error.contains("left nothing of its own behind") && !ignored_left,
            "the run whose write was ignored left its database: {ignored_error}"
        );
    })
    .await;
}

/// R8-13 (PostgreSQL, MySQL, with per-tenant accounts). The new release reads a `server` column
/// that `mysql_users::migrations()` adds. Until `migrate` runs, every tenant fails with the
/// driver's "column does not exist", which names no migration; the servers and pending tables
/// do say "register … and run `migrate`".
#[laravel::test(app = accounts_app)]
async fn r8_13_the_error_before_migrate_says_to_migrate(app: Application) {
    let test = "r8_13";
    if driver() == TestDriver::Sqlite {
        return skipped(test, "SQLite has no tenant accounts");
    }
    let Some(url) = support::database_url(test) else {
        return;
    };
    let key = process_key("r813");
    let keys = [key.clone()];
    with_central(&url, None, "accounts", &app, &keys, || async {
        // The table as 0.2.0-beta.2 left it.
        let central = laravel::db::connection(support::CENTRAL).unwrap();
        try_sql(
            &central,
            "ALTER TABLE tenant_database_users DROP COLUMN server",
        )
        .await
        .unwrap();
        let made = tenants().await.provision(&place(&key, None)).await;
        let message = made
            .err()
            .map_or_else(String::new, |error| error.to_string());
        let (_, doctor) = run(&app, "tenants:doctor").await;
        // Put the column back for the cleanup.
        let (manager, admin) = support::admin_manager(&url);
        let name = tenant_database(&key);
        if manager.exists(&name).await.unwrap_or(false) {
            let _ = manager.drop(&name).await;
        }
        if let Some(admin) = admin {
            admin.close().await;
        }
        rows().remove(&key);
        let _ = try_sql(
            &central,
            "ALTER TABLE tenant_database_users ADD COLUMN server VARCHAR(64) NULL",
        )
        .await;
        assert!(
            message.contains("migrate"),
            "provisioning before `migrate` fails without saying to run it: {message}"
        );
        assert!(
            doctor.contains("run `migrate`") && !doctor.contains("can be reached"),
            "doctor before `migrate` doesn't say to run it: {doctor}"
        );
    })
    .await;
}
