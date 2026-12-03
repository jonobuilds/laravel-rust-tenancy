//! Impersonation, tenant storage and queued jobs with per-tenant database users on
//! (`tenant_database_users`): the tenant's code runs as the tenant's own account, while the
//! package's central work (impersonation tokens, the queue, deprovisioning) stays on the central
//! connection.
//!
//! On PostgreSQL these need the server at `TENANCY_TEST_ROLES_URL` (16+, a test role with
//! `CREATEDB` and `CREATEROLE` that isn't a superuser), as `tests/postgres_runtime_roles.rs` does:
//! skipped without it, except on CI, where they fail. On MySQL they use
//! `TENANCY_TEST_DATABASE_URL`, whose user needs `CREATE USER` (see `tests/mysql_users.rs`).
//! SQLite has no accounts, so they return early there. Accounts the tests make are named
//! `tenancy_test_u…`; deprovisioning drops them, and the next run's sweep drops what a failed run
//! left.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::large_futures,
    clippy::too_many_lines,
    missing_docs
)]

mod support;

use std::io::Write as _;

use laravel::Application;
use laravel::auth::{Auth, Authenticatable, RememberToken};
use laravel::config::Env;
use laravel::config::filesystems::LocalDisk;
use laravel::config::queue;
use laravel::db::sqlx::AssertSqlSafe;
use laravel::hash::PasswordHash;
use laravel::http::{Redirect, Request};
use laravel::model::{self, model};
use laravel::queue::{Attempt, job};
use laravel::routing::{Params, Router};
use laravel::session::Session;
use laravel::testing::{MakesConsoleRequests as _, MakesHttpRequests as _};
use laravel_rust_tenancy::auth::{EnsureUserBelongsToTenant, TenantUser, TenantUsers};
use laravel_rust_tenancy::impersonation::{self, Impersonation};
use laravel_rust_tenancy::jobs::{JobTenant, TenantAware};
use laravel_rust_tenancy::middleware::{BindSessionToTenant, InitializeTenancy};
use laravel_rust_tenancy::migrations::TenantMigrations;
use laravel_rust_tenancy::models::TenantModel as _;
use laravel_rust_tenancy::resolvers::{FindWith, SubdomainResolver, find_with};
use laravel_rust_tenancy::storage;
use laravel_rust_tenancy::{TenantKey, Tenants, belongs_to_tenant, tenancy, tenant_migration};
use support::{
    PREFIX, Team, TestDriver, database_builder_on, driver, process_key, with_database,
    with_database_name,
};

const APP_KEY: &str = "base64:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";

/// The PostgreSQL server for these tests.
const ROLES_VAR: &str = "TENANCY_TEST_ROLES_URL";

/// The account name prefix: the sweep drops leftover `tenancy_test_u…` accounts.
const USER_PREFIX: &str = "tenancy_test_u";

/// The tests here make and drop accounts on a shared server: one at a time.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The server URL for these tests on this driver, if any: PostgreSQL's roles server, MySQL's
/// test server, never SQLite.
fn server_url() -> Option<String> {
    match driver() {
        TestDriver::Postgres => std::env::var(ROLES_VAR).ok().filter(|url| !url.is_empty()),
        TestDriver::MySql => std::env::var(support::URL_VAR)
            .ok()
            .filter(|url| !url.is_empty()),
        TestDriver::Sqlite => None,
    }
}

/// [`server_url`], or `None` (after saying why) when `test` is skipped.
fn url_for(test: &str) -> Option<String> {
    if driver() == TestDriver::Sqlite {
        return None;
    }
    if let Some(url) = server_url() {
        return Some(url);
    }
    let var = if driver() == TestDriver::Postgres {
        ROLES_VAR
    } else {
        support::URL_VAR
    };
    assert!(
        std::env::var("CI").as_deref() != Ok("true"),
        "{var} must be set when CI=true; `{test}` needs it"
    );
    let _ = writeln!(std::io::stderr(), "SKIPPED {test}: set {var}");
    None
}

fn central_for(label: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("tdu_{label}")))
}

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

/// The tenant's own tables: users to impersonate, and a note a job writes.
async fn create_tables(tx: &mut laravel::db::AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query(support::q(
        "CREATE TABLE users (id BIGINT PRIMARY KEY, tenant_id VARCHAR(191) NOT NULL, \
         email VARCHAR(191) NOT NULL, password VARCHAR(191) NOT NULL, remember_token VARCHAR(191))",
    ))
    .statement()
    .await?;
    tx.query(support::q(
        "CREATE TABLE job_notes (label VARCHAR(191) NOT NULL)",
    ))
    .statement()
    .await?;
    Ok(())
}

async fn find_user(id: String) -> laravel::Result<Option<User>> {
    let Ok(id) = id.parse::<i64>() else {
        return Ok(None);
    };
    User::for_tenant()?.filter(User::id.eq(id)).first().await
}

async fn consume(Params(token): Params<String>, request: Request) -> laravel::Result<Redirect> {
    impersonation::consume::<User, _, _>(request, &token, find_user).await
}

/// Who's signed in, who's impersonating, and the account the tenant connection uses.
async fn me(auth: Auth<User>, session: Session) -> laravel::Result<String> {
    let user = auth.user().await?;
    let who = user.map_or_else(|| "guest".to_owned(), |user| user.email);
    let by = impersonation::current(&session).map_or_else(String::new, |by| by.started_by);
    Ok(format!("{who}|{by}|{}", account().await?))
}

fn routes(route: &mut Router) {
    let teams = find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) });
    route
        .middleware(InitializeTenancy::new(SubdomainResolver::new(), teams))
        .middleware(BindSessionToTenant)
        .middleware(EnsureUserBelongsToTenant::<User>::new())
        .group(|route| {
            route.get("/impersonate/{token}", consume);
            route.get("/me", me);
        });
}

/// The account the default connection logs in as: the tenant's own inside a tenant.
async fn account() -> laravel::Result<String> {
    let sql = if driver() == TestDriver::MySql {
        "SELECT SUBSTRING_INDEX(CURRENT_USER(), '@', 1)"
    } else {
        "SELECT current_user::text"
    };
    Ok(laravel::db::default_connection()?
        .query(support::q(sql))
        .scalar::<String>()
        .await?
        .unwrap_or_default())
}

type Finder = FindWith<Team, fn(TenantKey) -> std::future::Ready<laravel::Result<Option<Team>>>>;

fn teams() -> Finder {
    fn find(key: TenantKey) -> std::future::Ready<laravel::Result<Option<Team>>> {
        std::future::ready(Ok(Some(Team(key.into()))))
    }
    find_with(find as fn(_) -> _)
}

/// Writes a note in the tenant's database and records, centrally, the account it ran as.
#[derive(laravel::queue::Queueable)]
struct Record {
    tenant: JobTenant,
    label: String,
}

#[job(name = "tenancy_tests.tdu_record", tries = 1, backoff = 0.seconds())]
impl Record {
    fn middleware(&self) -> TenantAware<Finder> {
        TenantAware::new(&self.tenant, teams())
    }

    async fn handle(self, _attempt: &Attempt) -> laravel::Result<()> {
        laravel::db::default_connection()?
            .query(support::q("INSERT INTO job_notes (label) VALUES ($1)"))
            .bind(self.label.as_str())
            .statement()
            .await?;
        let account = account().await?;
        laravel::db::connection(support::CENTRAL)?
            .query(support::q(
                "INSERT INTO seen (label, tenant, account) VALUES ($1, $2, $3)",
            ))
            .bind(self.label.as_str())
            .bind(tenancy::current_key())
            .bind(account)
            .statement()
            .await?;
        Ok(())
    }
}

mod queue_tables {
    laravel::queue::tables!();
}

/// The tenants' storage root, in this process's temporary directory.
fn storage_root() -> std::path::PathBuf {
    let root = support::sqlite_dir().join("tdu_storage");
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// An application with per-tenant database users on, its central database `label`'s own, the
/// database queue and a `files` disk deprovisioning deletes.
fn users_app(label: &'static str) -> Application {
    let url = server_url();
    let on = url.is_some();
    let url = url.unwrap_or_else(support::unreachable_url);
    let root = storage_root();
    database_builder_on(
        &url,
        &with_database_name(&url, &central_for(label)),
        move |config| {
            config.tenant_database_users = on;
            config.mysql_tenant_user_prefix = USER_PREFIX.into();
            config.mysql_tenant_user_host = "%".into();
            config.central_domains = vec!["saas.test".into()];
            config.delete_storage_on_deprovision = vec!["files".into()];
        },
    )
    .replace_env(Env::from_iter([
        ("APP_ENV", "testing"),
        ("APP_KEY", APP_KEY),
        ("APP_URL", "http://saas.test"),
    ]))
    .with_config(move |config, _env| {
        config
            .filesystems
            .add_disk("files", LocalDisk::new(root.to_str().unwrap()));
        config.queue.default = "database".into();
        for connection in config.queue.connections.values_mut() {
            if let queue::ConnectionConfig::Database(connection) = connection {
                connection.connection = Some(support::CENTRAL.into());
            }
        }
        if let queue::FailedJobs::Database(failed) = &mut config.queue.failed {
            failed.connection = Some(support::CENTRAL.into());
        }
        config.queue.batches.connection = Some(support::CENTRAL.into());
    })
    .with_migrations(laravel_rust_tenancy::mysql_users::migrations())
    .with_migrations(impersonation::migrations())
    .with_auth(|auth, _config| {
        auth.session::<TenantUsers<model::Users<User>>>();
    })
    .with_services(|app| {
        app.instance(Tenants::new(find_with(|key: TenantKey| async move {
            Ok(Some(Team(key.into())))
        })));
        app.instance(TenantMigrations::new().add(
            "2026_12_06_000001_create_users",
            tenant_migration!(create_tables),
        ));
    })
    .with_routing(|routing, _config| {
        routing.web(routes);
    })
    .create()
}

async fn tenants() -> laravel::container::Inject<Tenants> {
    laravel::resolve::<Tenants>().await.unwrap()
}

/// One text value from the central connection, as the admin account.
async fn central_text(sql: &str) -> String {
    laravel::db::connection(support::CENTRAL)
        .unwrap()
        .query(AssertSqlSafe(sql.to_owned()))
        .scalar::<String>()
        .await
        .unwrap()
        .unwrap_or_default()
}

/// The tenant's stored account name, or empty once it's gone.
async fn stored_account(key: &str) -> String {
    central_text(&format!(
        "SELECT username FROM tenant_database_users WHERE tenant_key = '{key}'"
    ))
    .await
}

/// Whether the server still has an account named `name`.
async fn account_exists(name: &str) -> bool {
    let sql = if driver() == TestDriver::MySql {
        format!(
            "SELECT CAST(COUNT(*) AS CHAR) FROM information_schema.USER_ATTRIBUTES \
             WHERE USER = '{name}'"
        )
    } else {
        format!("SELECT count(*)::text FROM pg_roles WHERE rolname = '{name}'")
    };
    central_text(&sql).await != "0"
}

/// Provision `teams` (making each one's account), run `body`, and drop whatever's left.
async fn with_provisioned<F, Fut>(
    app: &Application,
    url: &str,
    central: &str,
    labels: &[&str],
    body: F,
) where
    F: FnOnce(Vec<Team>) -> Fut,
    Fut: Future<Output = ()>,
{
    let keys: Vec<String> = labels.iter().map(|label| process_key(label)).collect();
    let teams: Vec<Team> = keys.iter().cloned().map(Team).collect();
    with_database(url, central, async {
        app.command("migrate").await.assert_successful();
        support::with_cleanup(url, &keys, async {
            for team in &teams {
                tenants().await.provision(team).await.unwrap();
            }
            body(teams.clone()).await;
            for team in &teams {
                if !stored_account(&team.0).await.is_empty() {
                    tenants().await.deprovision(team).await.unwrap();
                }
            }
        })
        .await;
    })
    .await;
}

fn impersonation_app() -> Application {
    users_app("imp")
}

/// Impersonation with per-tenant users: the token is made and consumed on the central
/// connection, the user is found as the tenant's own account, and a token works once, on its
/// own tenant's host only.
#[laravel::test(app = impersonation_app)]
async fn impersonation_works_with_per_tenant_users(app: Application) {
    let Some(url) = url_for("impersonation_works_with_per_tenant_users") else {
        return;
    };
    let _serial = SERIAL.lock().await;
    let app = &app;
    with_provisioned(
        app,
        &url,
        &central_for("imp"),
        &["tdia", "tdib"],
        |teams| async move {
            let (a, b) = (teams[0].clone(), teams[1].clone());
            for (team, email) in [(&a, "a@acme.test"), (&b, "b@globex.test")] {
                let key = team.0.clone();
                Box::pin(tenancy::run(team, async move {
                    support::query(
                    "INSERT INTO users (id, tenant_id, email, password) VALUES (1, $1, $2, 'x')",
                )
                .bind(key)
                .bind(email)
                .statement()
                .await
                }))
                .await
                .unwrap()
                .unwrap();
            }
            let token = |team: Team| async move {
                Impersonation::new::<User>(&team, 1)
                    .started_by("support:7")
                    .redirect_to("/me")
                    .unwrap()
                    .create()
                    .await
                    .unwrap()
                    .secret()
                    .to_owned()
            };
            let host = |team: &Team| format!("http://{}.saas.test", team.0);

            let secret = token(a.clone()).await;
            // Another tenant's host refuses it, and that doesn't use it up.
            app.get(format!("{}/impersonate/{secret}", host(&b)))
                .await
                .assert_status(403);
            let consumed = app.get(format!("{}/impersonate/{secret}", host(&a))).await;
            consumed.assert_redirect_to("/me");
            let me = app
                .get(format!("{}/me", host(&a)))
                .with_cookies_from(&consumed)
                .await;
            me.assert_status(200);
            let login = stored_account(&a.0).await;
            assert!(login.starts_with(USER_PREFIX), "{login}");
            assert_eq!(me.text(), format!("a@acme.test|support:7|{login}"));
            // Once only.
            app.get(format!("{}/impersonate/{secret}", host(&a)))
                .await
                .assert_status(403);
        },
    )
    .await;
}

fn storage_app() -> Application {
    users_app("storage")
}

/// Tenant storage with per-tenant users: files go under the tenant's prefix whatever account
/// the database connection uses, and deprovisioning deletes them along with the account.
#[laravel::test(app = storage_app)]
async fn tenant_storage_and_deprovision_work_with_per_tenant_users(app: Application) {
    let Some(url) = url_for("tenant_storage_and_deprovision_work_with_per_tenant_users") else {
        return;
    };
    let _serial = SERIAL.lock().await;
    with_provisioned(
        &app,
        &url,
        &central_for("storage"),
        &["tdsg", "tdsk"],
        |teams| async move {
            let (gone, kept) = (teams[0].clone(), teams[1].clone());
            for team in [&gone, &kept] {
                Box::pin(tenancy::run(team, async {
                    storage::disk("files")?.put("a/b.txt", "x").await?;
                    account().await
                }))
                .await
                .unwrap()
                .unwrap();
            }
            let account = stored_account(&gone.0).await;
            assert!(account_exists(&account).await, "{account}");
            let report = tenants().await.deprovision(&gone).await.unwrap();
            assert_eq!(report.deleted_storage, ["files"]);
            assert!(!storage_root().join(format!("tenants/{}", gone.0)).exists());
            assert!(
                storage_root()
                    .join(format!("tenants/{}/a/b.txt", kept.0))
                    .exists()
            );
            assert_eq!(stored_account(&gone.0).await, "");
            assert!(
                !account_exists(&account).await,
                "{account} outlived deprovisioning"
            );
        },
    )
    .await;
}

fn jobs_app() -> Application {
    users_app("jobs")
}

/// Queued jobs with per-tenant users: dispatched inside a tenant onto the central queue, each
/// runs as its tenant, on the tenant's own account, and the worker's central work is untouched.
#[laravel::test(app = jobs_app)]
async fn queued_jobs_run_as_the_tenants_account(app: Application) {
    let Some(url) = url_for("queued_jobs_run_as_the_tenants_account") else {
        return;
    };
    let _serial = SERIAL.lock().await;
    let app = &app;
    with_provisioned(
        app,
        &url,
        &central_for("jobs"),
        &["tdja", "tdjb"],
        |teams| async move {
            let central = laravel::db::connection(support::CENTRAL).unwrap();
            central
                .transaction(async |tx| queue_tables::migrate(tx).await)
                .await
                .unwrap();
            central
                .query(support::q(
                    "CREATE TABLE seen (label VARCHAR(191) NOT NULL, tenant VARCHAR(191), \
                 account VARCHAR(191) NOT NULL)",
                ))
                .statement()
                .await
                .unwrap();
            for team in &teams {
                let label = team.0.clone();
                Box::pin(tenancy::run(team, async move {
                    Record {
                        tenant: JobTenant::require()?,
                        label,
                    }
                    .dispatch()
                    .on_queue("tdu")
                    .await
                }))
                .await
                .unwrap()
                .unwrap();
            }
            app.command("queue:work database --queue=tdu --stop-when-empty --sleep=0")
                .await
                .assert_successful();

            let seen = central
                .query(support::q(
                    "SELECT label, tenant, account FROM seen ORDER BY label",
                ))
                .select()
                .await
                .unwrap();
            assert_eq!(seen.len(), 2);
            for (row, team) in seen.iter().zip(&teams) {
                let label: String = row.try_get("label").unwrap();
                let tenant: Option<String> = row.try_get("tenant").unwrap();
                let account: String = row.try_get("account").unwrap();
                assert_eq!(label, team.0);
                assert_eq!(tenant.as_deref(), Some(team.0.as_str()));
                assert_eq!(
                    account,
                    stored_account(&team.0).await,
                    "{label} ran as {account}"
                );
                let notes = Box::pin(tenancy::run(team, async {
                    support::scalar("SELECT label FROM job_notes").await
                }))
                .await
                .unwrap();
                assert_eq!(notes, team.0);
            }
            let failed = central_text("SELECT CAST(COUNT(*) AS CHAR(20)) FROM failed_jobs").await;
            assert_eq!(failed.trim(), "0");
        },
    )
    .await;
}
