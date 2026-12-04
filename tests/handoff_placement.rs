//! Login handoff (0.2.0-beta.2) for tenants whose database isn't an ordinary one on the default
//! server: a tenant on a [registered server](laravel_rust_tenancy::servers) (PostgreSQL and
//! MySQL, with `TENANCY_TEST_SERVER_URL` and `TENANCY_TEST_SERVER_PASSWORD` as
//! `tests/database_servers.rs` uses them), and a tenant made from a
//! [pending database](laravel_rust_tenancy::pending) (PostgreSQL and SQLite). Handoff needs no
//! change for either: the token is central, and the sign-in runs in the tenant's scope, which
//! finds the user in the tenant's own database wherever it is, bound to the identity the tenant
//! now stores.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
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
use laravel::auth::{Auth, Authenticatable, RememberToken};
use laravel::config::Env;
use laravel::hash::PasswordHash;
use laravel::http::{Redirect, Request};
use laravel::model::{self, model};
use laravel::routing::{Params, Router};
use laravel::testing::{MakesConsoleRequests as _, MakesHttpRequests as _};
use laravel_rust_tenancy::auth::{EnsureUserBelongsToTenant, TenantUser, TenantUsers};
use laravel_rust_tenancy::database::TenantDatabaseManager as _;
use laravel_rust_tenancy::handoff::{self, Handoff};
use laravel_rust_tenancy::middleware::{BindSessionToTenant, InitializeTenancy};
use laravel_rust_tenancy::migrations::TenantMigrations;
use laravel_rust_tenancy::models::TenantModel as _;
use laravel_rust_tenancy::resolvers::{IdentityWrite, SubdomainResolver, TenantFinder};
use laravel_rust_tenancy::{
    StoredIdentity, TenancyConfig, Tenant, TenantKey, Tenants, belongs_to_tenant, tenancy,
    tenant_migration,
};
use support::{PREFIX, TestDriver, database_builder_on, driver, process_key, with_database_name};

const APP_KEY: &str = "base64:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
const SERVER_VAR: &str = "TENANCY_TEST_SERVER_URL";
const PASSWORD_VAR: &str = "TENANCY_TEST_SERVER_PASSWORD";
const TENANT_PREFIX: &str = "tenancy_test_h_";
const PENDING_PREFIX: &str = "tenancy_test_hp_";

/// One test at a time: the pool's prefix and the second server are shared.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

// Users -----------------------------------------------------------------------------------------

#[model(hooks)]
#[derive(Authenticatable)]
pub struct User {
    pub id: i64,
    pub tenant_id: String,
    pub email: String,
    #[serde(skip)]
    pub password: PasswordHash,
    #[serde(skip)]
    pub remember_token: Option<RememberToken>,
}

belongs_to_tenant!(User, tenant_id);

impl TenantUser for User {
    fn user_tenant_key(&self) -> Option<&str> {
        Some(&self.tenant_id)
    }
}

async fn find_user(id: String) -> laravel::Result<Option<User>> {
    let Ok(id) = id.parse::<i64>() else {
        return Ok(None);
    };
    User::for_tenant()?.filter(User::id.eq(id)).first().await
}

async fn arrive(Params(token): Params<String>, request: Request) -> laravel::Result<Redirect> {
    handoff::consume::<User, _, _>(request, &token, find_user).await
}

async fn me(auth: Auth<User>) -> laravel::Result<String> {
    Ok(auth
        .user()
        .await?
        .map_or_else(|| "guest".to_owned(), |user| user.email))
}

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

type Rows = std::collections::BTreeMap<String, (Option<String>, Option<String>)>;

static ROWS: LazyLock<Mutex<Rows>> = LazyLock::new(Mutex::default);

fn rows() -> MutexGuard<'static, Rows> {
    ROWS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn place(key: &str, server: Option<&str>) -> Placed {
    rows().insert(key.to_owned(), (server.map(str::to_owned), None));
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

impl TenantFinder for Finder {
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
    ) -> laravel::Result<IdentityWrite> {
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

async fn create_users(tx: &mut laravel::db::AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query(support::q(
        "CREATE TABLE users (id BIGINT PRIMARY KEY, tenant_id TEXT NOT NULL, \
         email TEXT NOT NULL, password TEXT NOT NULL, remember_token TEXT)",
    ))
    .statement()
    .await?;
    Ok(())
}

// Applications ----------------------------------------------------------------------------------

fn central(label: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("hp{label}")))
}

fn app(label: &str, pool: bool) -> Application {
    let url = support::url_or_unreachable();
    // MySQL boots only with the pool off: it refuses pending databases.
    let size = usize::from(pool && driver() != TestDriver::MySql);
    database_builder_on(
        &url,
        &with_database_name(&url, &central(label)),
        move |config: &mut TenancyConfig| {
            config.central_domains = vec!["saas.test".into()];
            config.database_prefix = TENANT_PREFIX.into();
            config.pending_database_prefix = PENDING_PREFIX.into();
            config.pending_pool_size = size;
            config.mysql_tenant_user_prefix = "tenancy_test_u".into();
            config.migration_lock_timeout = Duration::from_secs(10);
        },
    )
    .replace_env(Env::from_iter([
        ("APP_ENV", "testing"),
        ("APP_KEY", APP_KEY),
        ("APP_URL", "http://saas.test"),
    ]))
    .with_migrations(laravel_rust_tenancy::impersonation::migrations())
    .with_migrations(laravel_rust_tenancy::mysql_users::migrations())
    .with_migrations(laravel_rust_tenancy::servers::migrations())
    .with_migrations(laravel_rust_tenancy::pending::migrations())
    .with_auth(|auth, _config| {
        auth.session::<TenantUsers<model::Users<User>>>();
    })
    .with_services(|app| {
        app.instance(Tenants::new(Finder));
        app.instance(
            TenantMigrations::new().add("2026_12_11_000001_users", tenant_migration!(create_users)),
        );
    })
    .with_routing(|routing, _config| {
        routing.web(|route: &mut Router| {
            route
                .middleware(InitializeTenancy::new(SubdomainResolver::new(), Finder))
                .middleware(BindSessionToTenant)
                .middleware(EnsureUserBelongsToTenant::<User>::new())
                .group(|route| {
                    route.get("/handoff/{token}", arrive);
                    route.get("/me", me);
                });
        });
    })
    .create()
}

fn server_app() -> Application {
    app("server", false)
}

fn pool_app() -> Application {
    app("pool", true)
}

// Helpers ---------------------------------------------------------------------------------------

/// The second server's URL (without a password) and the password, or `None` (after saying why).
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

fn admin_database() -> &'static str {
    if driver() == TestDriver::Postgres {
        "postgres"
    } else {
        "information_schema"
    }
}

async fn tenants() -> laravel::container::Inject<Tenants> {
    laravel::resolve::<Tenants>().await.unwrap()
}

/// Give the tenant `key` its user 1, in its own database.
async fn add_user(key: &str, email: &str) {
    let owner = key.to_owned();
    let email = email.to_owned();
    Box::pin(tenancy::run(&placed(key), async move {
        support::query(
            "INSERT INTO users (id, tenant_id, email, password) VALUES ($1, $2, $3, $4)",
        )
        .bind(1_i64)
        .bind(owner)
        .bind(email)
        .bind("not a hash")
        .statement()
        .await
        .unwrap();
    }))
    .await
    .unwrap();
}

/// A handoff for user 1 of `key`, redeemed on its host, signs them in there.
async fn hand_off(app: &Application, key: &str, email: &str) {
    let token = Handoff::new::<User>(&placed(key), 1)
        .redirect_to("/me")
        .unwrap()
        .create()
        .await
        .unwrap()
        .secret()
        .to_owned();
    let host = format!("{key}.saas.test");
    let signed_in = app.get(format!("http://{host}/handoff/{token}")).await;
    signed_in.assert_redirect_to("/me");
    app.get(format!("http://{host}/me"))
        .with_cookies_from(&signed_in)
        .await
        .assert_status(200)
        .assert_see(email);
    // Once.
    app.get(format!("http://{host}/handoff/{token}"))
        .await
        .assert_status(403);
}

/// Every database under `prefix` on `url`'s server (or in the SQLite directory).
async fn databases_under(url: &str, prefix: &str) -> Vec<String> {
    if driver() == TestDriver::Sqlite {
        return std::fs::read_dir(support::sqlite_dir())
            .unwrap()
            .filter_map(|entry| {
                let name = entry.ok()?.file_name().into_string().ok()?;
                name.strip_suffix(".sqlite").map(str::to_owned)
            })
            .filter(|name| name.starts_with(prefix))
            .collect();
    }
    let admin = laravel::db::manager()
        .connect(laravel::config::database::ConnectionConfig::new(
            with_database_name(url, "postgres"),
        ))
        .unwrap();
    let found = admin
        .query(support::q(&format!(
            "SELECT datname AS name FROM pg_database WHERE datname LIKE '{}%'",
            prefix.replace('_', "\\_")
        )))
        .select()
        .await
        .unwrap()
        .iter()
        .map(|row| row.try_get::<String>("name").unwrap())
        .collect();
    admin.close().await;
    found
}

// Tests -----------------------------------------------------------------------------------------

#[laravel::test(app = server_app)]
async fn handoff_signs_in_a_user_of_a_tenant_on_a_registered_server(app: Application) {
    let test = "handoff_signs_in_a_user_of_a_tenant_on_a_registered_server";
    let Some(url) = support::database_url(test) else {
        return;
    };
    let Some((server, password)) = second_server(test) else {
        return;
    };
    let _serial = SERIAL.lock().await;
    let server_admin = support::url_logging_in(
        server.as_str(),
        admin_database(),
        server.username(),
        &password,
    );
    let key = process_key("hoserver");
    support::with_database(&url, &central("server"), async {
        app.command("migrate").await.assert_successful();
        let outcome = {
            use futures_util::FutureExt as _;
            std::panic::AssertUnwindSafe(async {
                let add = format!(
                    "tenants:server-add second --host={} --port={} --username={} \
                     --password-env={PASSWORD_VAR}",
                    server.host_str().unwrap(),
                    server.port().unwrap(),
                    server.username(),
                );
                app.command(&add).await.assert_successful();
                tenants()
                    .await
                    .provision(&place(&key, Some("second")))
                    .await
                    .unwrap();
                let database = format!("{TENANT_PREFIX}{key}");
                let (manager, admin) = support::admin_manager(&server_admin);
                assert!(
                    manager.exists(&database).await.unwrap(),
                    "not on the second server"
                );
                if let Some(admin) = admin {
                    admin.close().await;
                }
                add_user(&key, "a@second.test").await;
                hand_off(&app, &key, "a@second.test").await;
            })
            .catch_unwind()
            .await
        };
        let _ = tenants().await.deprovision(&placed(&key)).await;
        rows().remove(&key);
        let (manager, admin) = support::admin_manager(&server_admin);
        let database = format!("{TENANT_PREFIX}{key}");
        if manager.exists(&database).await.unwrap_or(false) {
            let _ = manager.drop(&database).await;
        }
        if let Some(admin) = admin {
            if driver() == TestDriver::MySql {
                let left = support::leftover_mysql_users(&admin).await;
                assert!(left.is_empty(), "MySQL accounts left: {left:?}");
            }
            admin.close().await;
        }
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    })
    .await;
}

#[laravel::test(app = pool_app)]
async fn handoff_signs_in_a_user_of_a_tenant_made_from_a_pending_database(app: Application) {
    let test = "handoff_signs_in_a_user_of_a_tenant_made_from_a_pending_database";
    if driver() == TestDriver::MySql {
        return;
    }
    let Some(url) = support::database_url(test) else {
        return;
    };
    let _serial = SERIAL.lock().await;
    let key = process_key("hopool");
    support::with_database(&url, &central("pool"), async {
        app.command("migrate").await.assert_successful();
        let outcome = {
            use futures_util::FutureExt as _;
            std::panic::AssertUnwindSafe(async {
                app.command("tenants:pending-create --fill")
                    .await
                    .assert_successful();
                let report = tenants()
                    .await
                    .provision_from_pending(&place(&key, None))
                    .await
                    .unwrap();
                assert!(report.from_pool, "{report}");
                // The token is bound to the identity the claim stored.
                assert!(placed(&key).identity.is_some());
                add_user(&key, "a@pool.test").await;
                hand_off(&app, &key, "a@pool.test").await;
            })
            .catch_unwind()
            .await
        };
        let _ = tenants().await.deprovision(&placed(&key)).await;
        rows().remove(&key);
        let (manager, admin) = support::admin_manager(&url);
        for name in databases_under(&url, TENANT_PREFIX)
            .await
            .into_iter()
            .chain(databases_under(&url, PENDING_PREFIX).await)
        {
            let _ = manager.drop(&name).await;
        }
        if let Some(admin) = admin {
            admin.close().await;
        }
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    })
    .await;
}
