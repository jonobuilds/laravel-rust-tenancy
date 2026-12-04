//! Tenants on their own database server (`laravel_rust_tenancy::servers`), on real servers.
//!
//! The default server is `TENANCY_TEST_DATABASE_URL`'s. The registered one is
//! `TENANCY_TEST_SERVER_URL`'s: another PostgreSQL or MySQL server, of the same driver, whose
//! user can create `tenancy_test_*` databases and accounts. Its password is in
//! `TENANCY_TEST_SERVER_PASSWORD`, which `tenants:server-add --password-env` reads. Without them
//! the tests that need a second server are skipped. SQLite runs only the refusal.
//!
//! That user should be an ordinary admin account (CREATEDB and CREATEROLE on PostgreSQL;
//! CREATE USER and the `tenancy_test_` databases on MySQL). One test registers a superuser on
//! purpose, with `--insecure-superuser-admin-account`: `TENANCY_TEST_SERVER_SUPERUSER_URL`, on
//! the same server, whose password is in `TENANCY_TEST_SERVER_SUPERUSER_PASSWORD`.

#![allow(
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::large_futures,
    missing_docs
)]

mod support;

use std::io::Write as _;
use std::num::NonZeroUsize;
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use laravel::Application;
use laravel::testing::MakesConsoleRequests as _;
use laravel_rust_tenancy::database::TenantDatabaseManager as _;
use laravel_rust_tenancy::deletion::TenantDeletions;
use laravel_rust_tenancy::migrations::TenantMigrations;
use laravel_rust_tenancy::{
    StoredIdentity, TenancyConfig, TenancyError, Tenant, TenantKey, Tenants, tenancy,
    tenant_migration,
};
use support::{PREFIX, TestDriver, database_builder_on, driver, process_key, with_database_name};

const SERVER_VAR: &str = "TENANCY_TEST_SERVER_URL";
const PASSWORD_VAR: &str = "TENANCY_TEST_SERVER_PASSWORD";
const SUPERUSER_VAR: &str = "TENANCY_TEST_SERVER_SUPERUSER_URL";
const SUPERUSER_PASSWORD_VAR: &str = "TENANCY_TEST_SERVER_SUPERUSER_PASSWORD";
/// What `tenants:server-add`, `tenants:server-check` and `tenants:doctor` say about a superuser.
const SUPERUSER_WARNING: &str = "owns what tenant migrations create";
const TENANT_PREFIX: &str = "tenancy_test_s_";

/// One test at a time: they share the second server.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

// Tenants ---------------------------------------------------------------------------------------

/// A tenant on the server its row names, its identity tracked.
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

/// The tenants the scheduled-deletion handler deleted.
static DELETED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Each tenant's server and identity.
type Rows = std::collections::BTreeMap<String, (Option<String>, Option<String>)>;

static ROWS: LazyLock<Mutex<Rows>> = LazyLock::new(Mutex::default);

fn rows() -> MutexGuard<'static, Rows> {
    ROWS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The tenant `key`, on `server`.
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

struct Finder;

impl laravel_rust_tenancy::resolvers::TenantFinder for Finder {
    type Tenant = Placed;

    async fn find(&self, key: &TenantKey) -> laravel::Result<Option<Placed>> {
        let known = rows().contains_key(key.as_str());
        Ok(known.then(|| placed(key.as_str())))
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
    ) -> laravel::Result<laravel_rust_tenancy::resolvers::IdentityWrite> {
        use laravel_rust_tenancy::resolvers::IdentityWrite;
        // A compare-and-set under the map's lock, as the contract asks.
        let mut rows = rows();
        Ok(match rows.get_mut(key.as_str()) {
            Some(row) if row.1.as_deref() == expected => {
                row.1 = identity;
                IdentityWrite::Written
            }
            _ => IdentityWrite::Conflict,
        })
    }
}

async fn create_notes(tx: &mut laravel::db::AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query(support::q(
        "CREATE TABLE notes (id BIGINT PRIMARY KEY, body TEXT NOT NULL)",
    ))
    .statement()
    .await?;
    Ok(())
}

// The second server -----------------------------------------------------------------------------

/// The second server: its URL (without a password) and the password, or `None` (after saying
/// why) to skip.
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

/// `url`, logging in with `password`, for `database`.
fn logging_in(url: &url::Url, password: &str, database: &str) -> String {
    support::url_logging_in(url.as_str(), database, url.username(), password)
}

/// The admin database on `url`'s server.
fn admin_database() -> &'static str {
    if driver() == TestDriver::Postgres {
        "postgres"
    } else {
        "information_schema"
    }
}

/// `tenants:server-add NAME` for the second server.
fn add_command(name: &str, url: &url::Url) -> String {
    add_command_reading(name, url, PASSWORD_VAR)
}

/// `tenants:server-add NAME` for the server at `url`, the password in `password_var`.
fn add_command_reading(name: &str, url: &url::Url, password_var: &str) -> String {
    format!(
        "tenants:server-add {name} --host={} --port={} --username={} --password-env={password_var}",
        url.host_str().expect("a host"),
        url.port().expect("a port"),
        url.username(),
    )
}

/// The second server's superuser, and its password; `None` off a server driver, or (outside
/// CI) without them.
fn second_server_superuser(test: &str) -> Option<(url::Url, String)> {
    if driver() == TestDriver::Sqlite {
        return None;
    }
    let url = std::env::var(SUPERUSER_VAR)
        .ok()
        .filter(|url| !url.is_empty());
    let password = std::env::var(SUPERUSER_PASSWORD_VAR)
        .ok()
        .filter(|password| !password.is_empty());
    if let (Some(url), Some(password)) = (url, password) {
        return Some((url::Url::parse(&url).expect("a URL"), password));
    }
    assert!(
        std::env::var("CI").as_deref() != Ok("true"),
        "{SUPERUSER_VAR} and {SUPERUSER_PASSWORD_VAR} must be set when CI=true; `{test}` needs them"
    );
    let _ = writeln!(
        std::io::stderr(),
        "SKIPPED {test}: set {SUPERUSER_VAR} and {SUPERUSER_PASSWORD_VAR} to the second server's superuser"
    );
    None
}

/// The client tools `tenants:backup` runs, from `TENANCY_TEST_PG_BIN` or
/// `TENANCY_TEST_MYSQL_BIN`, or on the `PATH`; `None` without them.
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

// Applications ----------------------------------------------------------------------------------

fn central_for(label: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("ds{label}")))
}

/// An application whose central and template connections are on `url`.
/// Lifecycle events heard: the event, the tenant, and the server it names.
type Heard = (&'static str, String, Option<String>);

static EVENTS: LazyLock<Mutex<Vec<Heard>>> = LazyLock::new(Mutex::default);

fn heard(key: &str) -> Vec<(&'static str, Option<String>)> {
    EVENTS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .filter(|(_, tenant, _)| tenant == key)
        .map(|(event, _, server)| (*event, server.clone()))
        .collect()
}

fn hear(event: &'static str, tenant: &str, server: Option<&String>) {
    EVENTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push((event, tenant.to_owned(), server.cloned()));
}

fn app_on(
    url: &str,
    label: &str,
    configure: impl FnOnce(&mut TenancyConfig) + 'static,
) -> Application {
    database_builder_on(
        url,
        &with_database_name(url, &central_for(label)),
        move |config: &mut TenancyConfig| {
            config.database_prefix = TENANT_PREFIX.into();
            config.mysql_tenant_user_prefix = "tenancy_test_u".into();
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
    .with_config(|config, _env| {
        if let Some(tools) = backup_tools() {
            config.set(tools);
        }
    })
    .with_migrations(laravel_rust_tenancy::mysql_users::migrations())
    .with_migrations(laravel_rust_tenancy::servers::migrations())
    .with_migrations(laravel_rust_tenancy::settings::migrations())
    .with_migrations(laravel_rust_tenancy::deletion::migrations())
    .with_events(|events, _config| {
        use laravel::event::Event;
        use laravel_rust_tenancy::lifecycle::{
            DatabaseAccountRotated, TenantDeprovisioned, TenantProvisioned,
        };
        events.listen(async |event: Event<TenantProvisioned>| {
            hear("provisioned", &event.tenant, event.server.as_ref());
        });
        events.listen(async |event: Event<DatabaseAccountRotated>| {
            hear("rotated", &event.tenant, event.server.as_ref());
        });
        events.listen(async |event: Event<TenantDeprovisioned>| {
            hear("deprovisioned", &event.tenant, event.server.as_ref());
        });
    })
    .with_services(|app| {
        app.instance(Tenants::new(Finder));
        app.instance(TenantDeletions::new(|key: TenantKey| async move {
            // Called only once the tenant's account is gone from its server.
            let left: Vec<String> = account_rows()
                .await
                .into_iter()
                .filter(|row| row.starts_with(&format!("{key}|")))
                .collect();
            assert_eq!(
                left,
                Vec::<String>::new(),
                "the handler was called while an account was left"
            );
            DELETED
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(key.to_string());
            rows().remove(key.as_str());
            Ok(())
        }));
        app.instance(
            TenantMigrations::new().add("2026_12_07_000001_notes", tenant_migration!(create_notes)),
        );
    })
    .create()
}

/// An application on the default server.
fn default_app(label: &str) -> Application {
    app_on(&support::url_or_unreachable(), label, |_| {})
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

/// Whether `database` exists on the server `url` logs in to.
async fn exists_on(url: &str, database: &str) -> bool {
    let (manager, admin) = support::admin_manager(url);
    let exists = manager.exists(database).await.unwrap();
    if let Some(admin) = admin {
        admin.close().await;
    }
    exists
}

/// The central `tenant_database_users` rows, as `tenant_key|server`.
async fn account_rows() -> Vec<String> {
    laravel::db::connection(support::CENTRAL)
        .unwrap()
        .query(support::q(
            "SELECT tenant_key, server FROM tenant_database_users ORDER BY tenant_key",
        ))
        .select()
        .await
        .unwrap()
        .iter()
        .map(|row| {
            format!(
                "{}|{}",
                row.try_get::<String>("tenant_key").unwrap(),
                row.try_get::<Option<String>>("server")
                    .unwrap()
                    .unwrap_or_default()
            )
        })
        .collect()
}

/// Set up the central database `label` on `central_url`, run `body`, then deprovision `keys`
/// and drop whatever they left on `server_url`, whatever `body` did.
async fn with_servers<Fut: Future<Output = ()>>(
    central_url: &str,
    server_url: &str,
    label: &str,
    app: &Application,
    keys: &[String],
    body: impl FnOnce() -> Fut,
) {
    let _serial = SERIAL.lock().await;
    support::with_database(central_url, &central_for(label), async {
        app.command("migrate").await.assert_successful();
        let outcome = {
            use futures_util::FutureExt as _;
            std::panic::AssertUnwindSafe(Box::pin(body()))
                .catch_unwind()
                .await
        };
        for key in keys {
            if rows().contains_key(key) {
                let _ = tenants().await.deprovision(&placed(key)).await;
            }
            rows().remove(key);
        }
        let (manager, admin) = support::admin_manager(server_url);
        for key in keys {
            let name = tenant_database(key);
            if manager.exists(&name).await.unwrap_or(false) {
                let _ = manager.drop(&name).await;
            }
        }
        if let Some(admin) = admin {
            if driver() == TestDriver::MySql {
                let left = support::leftover_mysql_users(&admin).await;
                assert!(
                    left.is_empty(),
                    "MySQL accounts left on the second server: {left:?}"
                );
            }
            admin.close().await;
        }
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    })
    .await;
}

/// That `out` doesn't show `password`. A short password could turn up in ordinary output (an
/// account named after it, a path), so the check is only made with a distinctive one.
fn not_printed(out: &str, password: &str) {
    assert!(
        password.len() >= 16,
        "use a password of 16 characters or more for the second server, so that finding it in \
         the output means it was printed"
    );
    assert!(!out.contains(password), "the password was printed: {out}");
}

/// On PostgreSQL, that the tenant `key` can execute PostgreSQL's own routines: a grant run as a
/// bootstrap superuser, which owns them all, must leave them alone.
async fn builtins_stay_callable(key: &str) {
    if driver() != TestDriver::Postgres {
        return;
    }
    let denied = tenancy::run(&placed(key), async {
        support::scalar(
            "SELECT count(*)::text FROM unnest(ARRAY[ \
             'pg_catalog.text(name)', 'pg_catalog.lower(text)', 'pg_catalog.now()', \
             'pg_catalog.current_database()', 'pg_catalog.length(text)', \
             'information_schema._pg_truetypid(pg_attribute,pg_type)' \
             ]) AS f(name) WHERE NOT has_function_privilege(f.name, 'EXECUTE')",
        )
        .await
    })
    .await
    .unwrap();
    assert_eq!(denied, "0", "built-in routines the tenant can't execute");
}

fn tenancy_error(error: &laravel::Error) -> Option<&TenancyError> {
    error.downcast_ref::<TenancyError>()
}

// Tests -----------------------------------------------------------------------------------------

fn placed_app() -> Application {
    default_app("placed")
}

#[laravel::test(app = placed_app)]
async fn a_tenant_lives_on_its_server_with_its_own_account(app: Application) {
    let test = "a_tenant_lives_on_its_server_with_its_own_account";
    let Some(url) = support::database_url(test) else {
        return;
    };
    let Some((server, password)) = second_server(test) else {
        return;
    };
    let server_admin = logging_in(&server, &password, admin_database());
    let key = process_key("placed");
    let keys = [key.clone()];
    with_servers(&url, &server_admin, "placed", &app, &keys, || async {
        let (code, out) = run(&app, &add_command("second", &server)).await;
        assert_eq!(code, 0, "{out}");
        assert!(out.contains("Registered the server `second`"), "{out}");
        not_printed(&out, &password);
        // An ordinary admin account: no superuser warning, here or from the check.
        assert!(!out.contains(SUPERUSER_WARNING), "{out}");
        let (code, out) = run(&app, "tenants:server-check").await;
        assert_eq!(code, 0, "{out}");
        assert!(!out.contains(SUPERUSER_WARNING), "{out}");

        let tenant = place(&key, Some("second"));
        tenants().await.provision(&tenant).await.unwrap();
        let database = tenant_database(&key);
        assert!(
            exists_on(&server_admin, &database).await,
            "not on the second server"
        );
        assert!(
            !exists_on(&url, &database).await,
            "on the default server too"
        );

        // Its account is on the second server, though `tenant_database_users` is off.
        assert_eq!(account_rows().await, vec![format!("{key}|second")]);

        let (user, count) = tenancy::run(&placed(&key), async {
            support::query("INSERT INTO notes (id, body) VALUES (1, 'kept')")
                .statement()
                .await
                .unwrap();
            let user = if driver() == TestDriver::Postgres {
                support::scalar("SELECT current_user::text").await
            } else {
                support::scalar("SELECT CURRENT_USER()").await
            };
            (
                user,
                support::scalar("SELECT count(*)::text FROM notes").await,
            )
        })
        .await
        .unwrap();
        assert!(user.starts_with("tenancy_test_u"), "connected as {user}");
        assert_eq!(count, "1");

        // PostgreSQL's own routines stay callable by the tenant.
        builtins_stay_callable(&key).await;

        let (code, out) = run(&app, "tenants:list").await;
        assert_eq!(code, 0, "{out}");
        assert!(out.contains("second"), "{out}");

        let (code, out) = run(&app, "tenants:doctor").await;
        assert!(
            out.contains("answers with an accepted fingerprint"),
            "{out}"
        );
        assert!(
            !out.contains(&database) || !out.contains("Orphaned"),
            "{out}"
        );
        let _ = code;

        let (code, out) = run(&app, "tenants:server-remove second").await;
        assert_eq!(code, 1, "{out}");
        assert!(out.contains("1 tenant(s) name it"), "{out}");

        // Its account's password is rotated on the second server.
        let (code, out) = run(&app, &format!("tenants:db-users --rotate --tenant={key}")).await;
        assert_eq!(code, 0, "{out}");

        tenants().await.deprovision(&placed(&key)).await.unwrap();
        rows().remove(&key);
        // The lifecycle events name the server.
        let second = Some("second".to_owned());
        assert_eq!(
            heard(&key),
            vec![
                ("provisioned", second.clone()),
                ("rotated", second.clone()),
                ("deprovisioned", second),
            ]
        );
        assert!(!exists_on(&server_admin, &database).await);
        assert_eq!(account_rows().await, Vec::<String>::new());

        let (code, out) = run(&app, "tenants:server-remove second").await;
        assert_eq!(code, 0, "{out}");
    })
    .await;
}

/// An application whose central and template connections are on the second server itself.
fn itself_app() -> Application {
    let url = match (
        std::env::var(SERVER_VAR).ok().filter(|url| !url.is_empty()),
        std::env::var(PASSWORD_VAR)
            .ok()
            .filter(|password| !password.is_empty()),
    ) {
        (Some(url), Some(password)) if driver() != TestDriver::Sqlite => {
            let parsed = url::Url::parse(&url).unwrap();
            logging_in(&parsed, &password, admin_database())
        }
        _ => support::unreachable_url(),
    };
    app_on(&url, "itself", |_| {})
}

#[laravel::test(app = itself_app)]
async fn the_central_server_under_another_name_is_refused(app: Application) {
    let test = "the_central_server_under_another_name_is_refused";
    let Some((server, password)) = second_server(test) else {
        return;
    };
    let server_admin = logging_in(&server, &password, admin_database());
    with_servers(
        &server_admin,
        &server_admin,
        "itself",
        &app,
        &[],
        || async {
            let (code, out) = run(&app, &add_command("again", &server)).await;
            assert_ne!(code, 0, "{out}");
            assert!(out.contains("connection's server"), "{out}");
            let (code, out) = run(&app, "tenants:server-list").await;
            assert_eq!(code, 0, "{out}");
            assert!(out.contains("No database servers are registered"), "{out}");
        },
    )
    .await;
}

fn moved_app() -> Application {
    app_on(&support::url_or_unreachable(), "moved", |config| {
        // Every use rechecks the fingerprint.
        config.readiness_revalidate_interval = Duration::ZERO;
    })
}

#[laravel::test(app = moved_app)]
async fn a_changed_fingerprint_is_refused_until_trusted(app: Application) {
    let test = "a_changed_fingerprint_is_refused_until_trusted";
    let Some(url) = support::database_url(test) else {
        return;
    };
    let Some((server, password)) = second_server(test) else {
        return;
    };
    let server_admin = logging_in(&server, &password, admin_database());
    let key = process_key("moved");
    let keys = [key.clone()];
    with_servers(&url, &server_admin, "moved", &app, &keys, || async {
        let (code, out) = run(&app, &add_command("failover", &server)).await;
        assert_eq!(code, 0, "{out}");
        let tamper = || async {
            laravel::db::connection(support::CENTRAL)
                .unwrap()
                .query(support::q(
                    "UPDATE tenant_database_servers SET fingerprints = 'replaced' \
                     WHERE name = 'failover'",
                ))
                .statement()
                .await
                .unwrap();
        };
        tamper().await;

        let tenant = place(&key, Some("failover"));
        let error = tenants().await.provision(&tenant).await.unwrap_err();
        assert!(
            matches!(
                tenancy_error(&error),
                Some(TenancyError::ServerFingerprintMismatch { .. })
            ),
            "{error}"
        );
        assert!(
            error.to_string().contains("tenants:server-trust failover"),
            "{error}"
        );
        assert!(!exists_on(&server_admin, &tenant_database(&key)).await);

        let (code, out) = run(&app, "tenants:server-trust failover").await;
        assert_eq!(code, 0, "{out}");
        assert!(out.contains("is trusted with the fingerprint"), "{out}");
        tenants().await.provision(&placed(&key)).await.unwrap();
        tenancy::run(&placed(&key), async {}).await.unwrap();

        // Checked again on the revalidation interval: a tenant connection already registered
        // is refused once the fingerprint is no longer accepted.
        tamper().await;
        let error = tenancy::run(&placed(&key), async {}).await.unwrap_err();
        assert!(
            matches!(
                tenancy_error(&error),
                Some(TenancyError::ServerFingerprintMismatch { .. })
            ),
            "{error}"
        );
        let (code, out) = run(&app, "tenants:server-check").await;
        assert_eq!(code, 1, "{out}");
        let (code, out) = run(&app, "tenants:server-trust failover").await;
        assert_eq!(code, 0, "{out}");
    })
    .await;
}

fn nowhere_app() -> Application {
    default_app("nowhere")
}

#[laravel::test(app = nowhere_app)]
async fn a_server_the_registry_lacks_is_refused(app: Application) {
    let test = "a_server_the_registry_lacks_is_refused";
    let Some(url) = support::database_url(test) else {
        return;
    };
    if driver() == TestDriver::Sqlite {
        return;
    }
    let key = process_key("nowhere");
    let keys = [key.clone()];
    with_servers(&url, &url, "nowhere", &app, &keys, || async {
        let tenant = place(&key, Some("nowhere"));
        let error = tenants().await.provision(&tenant).await.unwrap_err();
        assert!(
            matches!(
                tenancy_error(&error),
                Some(TenancyError::ServerNotApproved { server }) if server == "nowhere"
            ),
            "{error}"
        );
        let error = tenancy::run(&tenant, async {}).await.unwrap_err();
        assert!(
            matches!(
                tenancy_error(&error),
                Some(TenancyError::ServerNotApproved { .. })
            ),
            "{error}"
        );
        assert!(!exists_on(&url, &tenant_database(&key)).await);
    })
    .await;
}

fn sqlite_app() -> Application {
    default_app("sqlite")
}

#[laravel::test(app = sqlite_app)]
async fn sqlite_tenants_have_no_servers(app: Application) {
    let test = "sqlite_tenants_have_no_servers";
    if driver() != TestDriver::Sqlite {
        return;
    }
    let Some(url) = support::database_url(test) else {
        return;
    };
    with_servers(&url, &url, "sqlite", &app, &[], || async {
        let (code, out) = run(
            &app,
            &format!(
                "tenants:server-add second --host=127.0.0.1 --port=5433 --username=admin \
                 --password-env={PASSWORD_VAR}"
            ),
        )
        .await;
        assert_ne!(code, 0, "{out}");
        assert!(out.contains("SQLite"), "{out}");
        let key = process_key("sqlite");
        let tenant = place(&key, Some("second"));
        let error = tenancy::run(&tenant, async {}).await.unwrap_err();
        assert!(error.to_string().contains("SQLite"), "{error}");
        rows().remove(&key);
    })
    .await;
}

fn backup_app() -> Application {
    default_app("backup")
}

#[laravel::test(app = backup_app)]
async fn a_backup_is_taken_from_and_restored_to_the_tenants_server(app: Application) {
    let test = "a_backup_is_taken_from_and_restored_to_the_tenants_server";
    let Some(url) = support::database_url(test) else {
        return;
    };
    let Some((server, password)) = second_server(test) else {
        return;
    };
    if backup_tools().is_none() {
        let _ = writeln!(std::io::stderr(), "SKIPPED {test}: no client tools");
        return;
    }
    let server_admin = logging_in(&server, &password, admin_database());
    let key = process_key("backup");
    let keys = [key.clone()];
    let directory = std::env::temp_dir().join(format!("tenancy_test_backup_{key}"));
    with_servers(&url, &server_admin, "backup", &app, &keys, || async {
        let (code, out) = run(&app, &add_command("dumped", &server)).await;
        assert_eq!(code, 0, "{out}");
        tenants()
            .await
            .provision(&place(&key, Some("dumped")))
            .await
            .unwrap();
        tenancy::run(&placed(&key), async {
            support::query("INSERT INTO notes (id, body) VALUES (7, 'on the second server')")
                .statement()
                .await
                .unwrap();
        })
        .await
        .unwrap();

        let (code, out) = run(
            &app,
            &format!("tenants:backup --to={} --tenant={key}", directory.display()),
        )
        .await;
        assert_eq!(code, 0, "{out}");
        not_printed(&out, &password);
        let extension = if driver() == TestDriver::Postgres {
            "pgdump"
        } else {
            "sql"
        };
        let file = directory.join(format!("{key}.{extension}"));
        // A custom-format PostgreSQL dump is compressed: `pg_restore` prints it as SQL, offline.
        let dumped = if driver() == TestDriver::Postgres {
            let tools = backup_tools().unwrap();
            std::process::Command::new(&tools.pg_restore)
                .arg("--file=-")
                .arg(&file)
                .output()
                .unwrap()
                .stdout
        } else {
            std::fs::read(&file).unwrap()
        };
        let as_sql = String::from_utf8_lossy(&dumped);
        assert!(
            as_sql.contains("on the second server"),
            "the backup lacks the tenant's row"
        );

        // Restored on the tenant's server, as its admin account, and granted to the tenant's
        // own account there; the default server never gets the database.
        tenancy::run(&placed(&key), async {
            support::query("DELETE FROM notes")
                .statement()
                .await
                .unwrap();
        })
        .await
        .unwrap();
        let (code, out) = run(
            &app,
            &format!(
                "tenants:restore --tenant={key} --from={} --force",
                file.display()
            ),
        )
        .await;
        assert_eq!(code, 0, "{out}");
        not_printed(&out, &password);
        assert!(exists_on(&server_admin, &tenant_database(&key)).await);
        assert!(!exists_on(&url, &tenant_database(&key)).await);
        let (user, body) = tenancy::run(&placed(&key), async {
            let user = if driver() == TestDriver::Postgres {
                support::scalar("SELECT current_user::text").await
            } else {
                support::scalar("SELECT CURRENT_USER()").await
            };
            (
                user,
                support::scalar("SELECT body FROM notes WHERE id = 7").await,
            )
        })
        .await
        .unwrap();
        assert!(user.starts_with("tenancy_test_u"), "connected as {user}");
        assert_eq!(body, "on the second server");
    })
    .await;
    let _ = std::fs::remove_dir_all(&directory);
}

fn superuser_app() -> Application {
    default_app("super")
}

/// A superuser as a server's admin account is refused without
/// `--insecure-superuser-admin-account`, and warned about with it, by `tenants:server-add`,
/// `tenants:server-check` and `tenants:doctor`. Tenants there still get accounts of their own,
/// and PostgreSQL's built-in routines, which a bootstrap superuser owns, stay callable by them.
#[laravel::test(app = superuser_app)]
async fn a_superuser_admin_account_needs_the_flag_and_is_warned_about(app: Application) {
    let test = "a_superuser_admin_account_needs_the_flag_and_is_warned_about";
    let Some(url) = support::database_url(test) else {
        return;
    };
    let Some((server, password)) = second_server_superuser(test) else {
        return;
    };
    let server_admin = logging_in(&server, &password, admin_database());
    let key = process_key("super");
    let keys = [key.clone()];
    with_servers(&url, &server_admin, "super", &app, &keys, || async {
        let add = add_command_reading("super", &server, SUPERUSER_PASSWORD_VAR);
        let (code, out) = run(&app, &add).await;
        assert_ne!(code, 0, "a superuser admin account was registered: {out}");
        assert!(out.contains("--insecure-superuser-admin-account"), "{out}");
        assert!(out.contains(SUPERUSER_WARNING), "{out}");
        not_printed(&out, &password);
        let (_, out) = run(&app, "tenants:server-list").await;
        assert!(out.contains("No database servers are registered"), "{out}");

        let (code, out) = run(&app, &format!("{add} --insecure-superuser-admin-account")).await;
        assert_eq!(code, 0, "{out}");
        assert!(out.contains("Registered the server `super`"), "{out}");
        assert!(
            out.contains("Warning:") && out.contains(SUPERUSER_WARNING),
            "{out}"
        );
        not_printed(&out, &password);

        // Looked at again on every check.
        let (code, out) = run(&app, "tenants:server-check super").await;
        assert_eq!(code, 0, "{out}");
        assert!(out.contains(SUPERUSER_WARNING), "{out}");
        let (_, out) = run(&app, "tenants:doctor").await;
        assert!(out.contains(SUPERUSER_WARNING), "{out}");

        // Its tenants still connect as accounts of their own.
        let tenant = place(&key, Some("super"));
        tenants().await.provision(&tenant).await.unwrap();
        let user = tenancy::run(&placed(&key), async {
            if driver() == TestDriver::Postgres {
                support::scalar("SELECT current_user::text").await
            } else {
                support::scalar("SELECT CURRENT_USER()").await
            }
        })
        .await
        .unwrap();
        assert!(user.starts_with("tenancy_test_u"), "connected as {user}");

        // The admin account owns every built-in routine on PostgreSQL: the grant run's sweep
        // must leave them callable.
        builtins_stay_callable(&key).await;
    })
    .await;
}

fn cas_app() -> Application {
    default_app("cas")
}

/// V5-1 on a registered server: provisioning stores the identity by compare-and-set before it
/// creates anything. When another run changed the row first, nothing is made on the server, no
/// database and no account, and a run loaded afresh provisions the tenant there.
#[laravel::test(app = cas_app)]
async fn a_server_tenant_whose_row_changed_gets_nothing_made(app: Application) {
    let test = "a_server_tenant_whose_row_changed_gets_nothing_made";
    let Some(url) = support::database_url(test) else {
        return;
    };
    let Some((server, password)) = second_server(test) else {
        return;
    };
    let server_admin = logging_in(&server, &password, admin_database());
    let key = process_key("cas");
    let keys = [key.clone()];
    with_servers(&url, &server_admin, "cas", &app, &keys, || async {
        let (code, out) = run(&app, &add_command("second", &server)).await;
        assert_eq!(code, 0, "{out}");

        let stale = place(&key, Some("second"));
        // Another run stored its identity meanwhile.
        if let Some(row) = rows().get_mut(&key) {
            row.1 = Some("stored-by-another-run".to_owned());
        }
        let error = tenants().await.provision(&stale).await.unwrap_err();
        assert!(
            matches!(
                tenancy_error(&error),
                Some(TenancyError::IdentityConflict { .. })
            ),
            "{error}"
        );
        assert!(
            !exists_on(&server_admin, &tenant_database(&key)).await,
            "a database was made on the server"
        );
        assert!(account_rows().await.is_empty(), "an account was recorded");

        if let Some(row) = rows().get_mut(&key) {
            row.1 = None;
        }
        tenants().await.provision(&placed(&key)).await.unwrap();
        assert!(exists_on(&server_admin, &tenant_database(&key)).await);
        assert_eq!(account_rows().await, vec![format!("{key}|second")]);
    })
    .await;
}

fn beta2_app() -> Application {
    default_app("beta2")
}

/// `command --json`: standard output is one JSON array; each object by its key.
async fn json_by_key(
    app: &Application,
    command: &str,
) -> (u8, std::collections::BTreeMap<String, serde_json::Value>) {
    let ran = app.command(&format!("{command} --json")).await;
    let listed: serde_json::Value = serde_json::from_str(ran.output())
        .unwrap_or_else(|error| panic!("not JSON ({error}): {:?}", ran.output()));
    let by_key = listed
        .as_array()
        .expect("a JSON array")
        .iter()
        .map(|tenant| (tenant["key"].as_str().unwrap().to_owned(), tenant.clone()))
        .collect();
    (ran.exit_code(), by_key)
}

/// What 0.2.0-beta.2 added, for a tenant on a registered server: `tenants:list` and
/// `tenants:usage` ask its server and say which; its settings stay central; and scheduled
/// deletion deprovisions it there, its account first, before the handler deletes its row. A
/// tenant whose server isn't registered is reported, and the rest are still listed.
#[laravel::test(app = beta2_app)]
#[expect(clippy::too_many_lines, reason = "one scenario, step by step")]
async fn list_usage_settings_and_scheduled_deletion_follow_the_tenants_server(app: Application) {
    let test = "list_usage_settings_and_scheduled_deletion_follow_the_tenants_server";
    let Some(url) = support::database_url(test) else {
        return;
    };
    let Some((server, password)) = second_server(test) else {
        return;
    };
    let server_admin = logging_in(&server, &password, admin_database());
    let (on_second, on_default, nowhere) = (
        process_key("b2second"),
        process_key("b2default"),
        process_key("b2nowhere"),
    );
    let keys = [on_second.clone(), on_default.clone(), nowhere.clone()];
    with_servers(&url, &server_admin, "beta2", &app, &keys, || async {
        let (code, out) = run(&app, &add_command("second", &server)).await;
        assert_eq!(code, 0, "{out}");
        tenants()
            .await
            .provision(&place(&on_second, Some("second")))
            .await
            .unwrap();
        tenants()
            .await
            .provision(&place(&on_default, None))
            .await
            .unwrap();
        let (second_db, default_db) = (tenant_database(&on_second), tenant_database(&on_default));
        assert!(exists_on(&server_admin, &second_db).await);
        assert!(!exists_on(&url, &second_db).await);

        // Settings: written inside the tenant's scope, whose default connection is on the second
        // server, into the central table on the default server.
        let (read, local_table) = tenancy::run(&placed(&on_second), async {
            laravel_rust_tenancy::settings::set("plan", "pro")
                .unwrap()
                .await
                .unwrap();
            (
                laravel_rust_tenancy::settings::get::<String>("plan")
                    .await
                    .unwrap(),
                support::table_exists("tenant_settings").await,
            )
        })
        .await
        .unwrap();
        assert_eq!(read.as_deref(), Some("pro"));
        assert!(!local_table, "a settings table in the tenant's database");
        let stored = laravel::db::connection(support::CENTRAL)
            .unwrap()
            .query(support::q(&format!(
                "SELECT count(*) AS n FROM tenant_settings WHERE tenant_key = '{on_second}'"
            )))
            .scalar::<i64>()
            .await
            .unwrap();
        assert_eq!(stored, Some(1));

        // A tenant naming a server the registry lacks, never provisioned.
        place(&nowhere, Some("nowhere"));

        let (code, listed) = json_by_key(&app, "tenants:list").await;
        assert_eq!(code, 1, "{listed:?}");
        let tenant = &listed[&on_second];
        assert_eq!(tenant["server"], "second", "{tenant}");
        assert_eq!(tenant["database"], second_db.as_str());
        assert_eq!(
            tenant["database_exists"], true,
            "asked of the second server: {tenant}"
        );
        assert!(tenant["error"].is_null(), "{tenant}");
        let tenant = &listed[&on_default];
        assert!(tenant["server"].is_null(), "{tenant}");
        assert_eq!(tenant["database_exists"], true, "{tenant}");
        let tenant = &listed[&nowhere];
        assert_eq!(tenant["server"], "nowhere", "{tenant}");
        assert!(tenant["database_exists"].is_null(), "{tenant}");
        assert!(tenant["error"].is_string(), "{tenant}");
        let (code, out) = run(&app, "tenants:list").await;
        assert_eq!(code, 1, "{out}");
        assert!(out.contains("unknown: "), "{out}");

        let (code, measured) = json_by_key(&app, "tenants:usage").await;
        assert_eq!(code, 1, "{measured:?}");
        let tenant = &measured[&on_second];
        assert_eq!(tenant["server"], "second", "{tenant}");
        assert!(
            tenant["database_bytes"]
                .as_u64()
                .is_some_and(|bytes| bytes > 0),
            "measured on the second server: {tenant}"
        );
        let tenant = &measured[&on_default];
        assert!(tenant["server"].is_null(), "{tenant}");
        assert!(
            tenant["database_bytes"]
                .as_u64()
                .is_some_and(|bytes| bytes > 0),
            "{tenant}"
        );
        assert!(measured[&nowhere]["error"].is_string());
        rows().remove(&nowhere);

        // Scheduled deletion, due at once: dropped on the second server with its account.
        DELETED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        let (code, out) = run(
            &app,
            &format!("tenants:schedule-deletion --tenant={on_second}"),
        )
        .await;
        assert_eq!(code, 0, "{out}");
        let (code, out) = run(&app, "tenants:delete-due").await;
        assert_eq!(code, 0, "{out}");
        assert_eq!(
            *DELETED.lock().unwrap_or_else(PoisonError::into_inner),
            vec![on_second.clone()]
        );
        assert!(
            !exists_on(&server_admin, &second_db).await,
            "left on the second server"
        );
        assert!(
            account_rows()
                .await
                .iter()
                .all(|row| !row.starts_with(&format!("{on_second}|"))),
            "its account is still recorded"
        );
        assert!(
            heard(&on_second).contains(&("deprovisioned", Some("second".to_owned()))),
            "{:?}",
            heard(&on_second)
        );
        // The tenant on the default server is untouched.
        assert!(exists_on(&url, &default_db).await);
    })
    .await;
}
