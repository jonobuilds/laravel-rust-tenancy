//! Tenant-aware workflows: the `tenancy` workflow store, `workflows::as_tenant`, tenant resume
//! routes, and runs forgotten with their tenant.
//!
//! Each test drives real runs through the `tenancy` store wrapping the framework's `database`
//! store, and the `database` queue, against a real server (`TENANCY_TEST_DATABASE_URL`, any
//! driver), worked by `queue:work`. The store, the queue tables and a `seen` table live in a
//! per-test database, `tenancy_test_q_wf_<test>_<pid>`, which is also the central connection.
//!
//! The first seven tests are the reproductions from the workflows investigation
//! (WORKFLOWS-INVESTIGATION.md), turned round: each asserted the cross-tenant behaviour every
//! release before 0.2.0-beta.6 had, and now asserts that it's gone.

#![allow(clippy::unused_async, clippy::large_futures)]

mod support;

use std::future::IntoFuture as _;

use laravel::Application;
use laravel::config::database::ConnectionConfig;
use laravel::config::queue;
use laravel::config::workflow::StoreConfig;
use laravel::model::model;
use laravel::queue::Queueable;
use laravel::routing::Router;
use laravel::testing::{MakesConsoleRequests, MakesHttpRequests};
use laravel::time::ToSpan as _;
use laravel::workflow::{self, Resumed, Run, RunId, Started};
use laravel_rust_tenancy::deletion::{self, TenantDeletions};
use laravel_rust_tenancy::jobs::JobTenant;
use laravel_rust_tenancy::middleware::InitializeTenancy;
use laravel_rust_tenancy::models::TenantModel;
use laravel_rust_tenancy::resolvers::{FindWith, HeaderResolver, find_with};
use laravel_rust_tenancy::workflows::{self as tenant_workflows, WorkflowStoreSettings, as_tenant};
use laravel_rust_tenancy::{Mode, TenancyError, TenantKey, Tenants, tenancy, tenant_model};
use support::{
    PREFIX, Team, database_builder_on, database_url, process_key, url_or_unreachable, with_keys,
};

/// The connection that holds the queue, workflow and `seen` tables: the central database.
const QUEUE_DB: &str = "queue_db";

mod queue_tables {
    laravel::queue::tables!();
}

mod workflow_tables {
    laravel::workflow::tables!();
}

/// A tenant model, to see whether `for_tenant()` works inside a step. Its table is never
/// queried: `for_tenant()` decides before any query.
#[model]
pub struct Note {
    /// The key.
    pub id: i64,
}

tenant_model!(Note);

type Finder = FindWith<Team, fn(TenantKey) -> std::future::Ready<laravel::Result<Option<Team>>>>;

/// Knows every tenant except keys starting with `gone`.
fn teams() -> Finder {
    fn find(key: TenantKey) -> std::future::Ready<laravel::Result<Option<Team>>> {
        let known = !key.as_str().starts_with("gone");
        std::future::ready(Ok(known.then(|| Team(key.into()))))
    }
    find_with(find as fn(_) -> _)
}

// ---------------------------------------------------------------------------------------------
// The application.

fn queue_key(test: &str) -> String {
    process_key(&format!("q_wf_{test}"))
}

fn queue_database(test: &str) -> String {
    format!("{PREFIX}{}", queue_key(test))
}

fn wf_app(test: &'static str) -> Application {
    wf_app_in(test, Mode::Database)
}

fn wf_app_in(test: &'static str, mode: Mode) -> Application {
    let url = url_or_unreachable();
    let queue_url = support::with_database_name(&url, &queue_database(test));

    database_builder_on(&url, &queue_url.clone(), move |config| {
        config.mode = mode;
        if test == CENTRAL_LINKS {
            // The host links built outside a request carry: the application's URL.
            config.central_domains = vec!["localhost".into()];
        }
    })
    .replace_env(laravel::config::Env::from_iter([
        ("APP_ENV", "testing"),
        (
            "APP_KEY",
            "base64:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=",
        ),
    ]))
    .with_config(move |config, _env| {
        let mut connection = ConnectionConfig::new(queue_url).acquire_timeout(5.seconds());
        connection.max_connections = 4;
        config.database.add_connection(QUEUE_DB, connection);

        config.queue.default = "database".into();
        for connection in config.queue.connections.values_mut() {
            if let queue::ConnectionConfig::Database(connection) = connection {
                connection.connection = Some(QUEUE_DB.into());
            }
        }
        if let queue::FailedJobs::Database(failed) = &mut config.queue.failed {
            failed.connection = Some(QUEUE_DB.into());
        }
        config.queue.batches.connection = Some(QUEUE_DB.into());

        // The framework's `database` store, on the queue database. The provider has already made
        // the default a `tenancy` store wrapping it: the application adds no workflow line.
        if let Some(StoreConfig::Database(store)) = config.workflow.stores.get_mut("database") {
            store.connection = Some(QUEUE_DB.into());
        }
    })
    .with_migrations(deletion::migrations())
    .with_services(|app| {
        app.instance(Tenants::new(teams()));
        app.instance(TenantDeletions::new(|_key: TenantKey| async { Ok(()) }));
    })
    .with_routing(|routing, _config| {
        routing.routes(|route: &mut Router| {
            route
                .middleware(InitializeTenancy::new(HeaderResolver::new(), teams()))
                .group(tenant_workflows::routes);
            tenant_workflows::central_routes(route);
        });
    })
    .create()
}

async fn prepare() {
    let connection = laravel::db::connection(QUEUE_DB).unwrap();
    connection
        .transaction(async |tx| queue_tables::migrate(tx).await)
        .await
        .unwrap();
    connection
        .transaction(async |tx| workflow_tables::migrate(tx).await)
        .await
        .unwrap();
    connection
        .query(support::q(
            "CREATE TABLE seen (label TEXT NOT NULL, phase TEXT NOT NULL, tenant TEXT, \
             database TEXT NOT NULL, context_tenant TEXT, for_tenant TEXT NOT NULL)",
        ))
        .statement()
        .await
        .unwrap();
}

async fn work(app: &Application) {
    app.command("queue:work database --stop-when-empty --sleep=0")
        .await
        .assert_successful();
}

/// Work the queue, wait out a one-second sleep, and work it again.
async fn work_past_sleep(app: &Application) {
    work(app).await;
    tokio::time::sleep(std::time::Duration::from_millis(1300)).await;
    work(app).await;
}

#[derive(Debug, PartialEq)]
struct Seen {
    label: String,
    phase: String,
    tenant: Option<String>,
    database: String,
    context_tenant: Option<String>,
    for_tenant: String,
}

async fn seen() -> Vec<Seen> {
    laravel::db::connection(QUEUE_DB)
        .unwrap()
        .query(support::q(
            "SELECT label, phase, tenant, database, context_tenant, for_tenant FROM seen ORDER BY label, phase",
        ))
        .select()
        .await
        .unwrap()
        .iter()
        .map(|row| Seen {
            label: row.try_get("label").unwrap(),
            phase: row.try_get("phase").unwrap(),
            tenant: row.try_get("tenant").unwrap(),
            database: row.try_get("database").unwrap(),
            context_tenant: row.try_get("context_tenant").unwrap(),
            for_tenant: row.try_get("for_tenant").unwrap(),
        })
        .collect()
}

/// Record, from inside a step, what the step runs as.
async fn record(label: String, phase: String) -> laravel::Result<()> {
    let database: String = laravel::db::default_connection()?
        .query(support::q("SELECT current_database()::text"))
        .scalar()
        .await?
        .unwrap_or_default();
    let for_tenant = match Note::for_tenant() {
        Ok(_) => "ok".to_owned(),
        Err(error) => error.to_string(),
    };
    laravel::db::connection(QUEUE_DB)?
        .query(support::q(
            "INSERT INTO seen (label, phase, tenant, database, context_tenant, for_tenant) \
             VALUES ($1, $2, $3, $4, $5, $6)",
        ))
        .bind(label)
        .bind(phase)
        .bind(tenancy::current_key())
        .bind(database)
        .bind(laravel::context::get::<String>("tenant"))
        .bind(for_tenant)
        .statement()
        .await?;
    Ok(())
}

fn database_of(key: &str) -> String {
    let config = laravel::config();
    support::database_name(config.section(), key)
}

/// The run as central code sees it.
async fn status(id: RunId) -> String {
    let run = Box::pin(tenancy::central(workflow::find(id)))
        .await
        .unwrap()
        .expect("the run");
    format!("{:?}", run.status())
}

async fn exists(id: RunId) -> bool {
    Box::pin(tenancy::central(workflow::find(id)))
        .await
        .unwrap()
        .is_some()
}

fn tenancy_error(error: &laravel::Error) -> Option<&TenancyError> {
    error.downcast_ref::<TenancyError>()
}

/// Create the central database (`keys[0]`), then the tenants' databases (the rest), and run
/// `body` with a team per key, the central one first.
async fn with_queue<F, Fut>(url: &str, keys: Vec<String>, body: F)
where
    F: FnOnce(Vec<Team>) -> Fut,
    Fut: Future<Output = ()>,
{
    let central = format!("{PREFIX}{}", keys[0]);
    let first = Team(keys[0].clone());
    support::with_database(url, &central, async move {
        with_keys(url, keys[1..].to_vec(), |teams| {
            body(std::iter::once(first).chain(teams).collect())
        })
        .await;
    })
    .await;
}

/// Run `future` inside `team`'s scope.
async fn as_team<W>(team: &Team, future: impl Future<Output = laravel::Result<W>>) -> W {
    Box::pin(tenancy::run(team, future)).await.unwrap().unwrap()
}

// ---------------------------------------------------------------------------------------------
// The workflows.

/// Records what it runs as before and after a sleep: one step wrapped in `as_tenant` each time,
/// and one not.
#[derive(Queueable)]
pub struct ScopeProbe {
    /// The tenant, from the scope that started the run.
    pub tenant: JobTenant,
    /// The tenant key, to tell rows apart.
    pub label: String,
}

#[workflow::workflow(name = "tenancy_tests.scope_probe")]
impl ScopeProbe {
    async fn handle(self, run: &Run) -> laravel::Result<()> {
        let finder = teams();
        run.step(
            "before sleep",
            as_tenant(
                &self.tenant,
                &finder,
                record(self.label.clone(), "1 before".into()),
            ),
        )
        .await?;
        run.sleep(1.seconds()).await?;
        run.step(
            "after sleep",
            as_tenant(
                &self.tenant,
                &finder,
                record(self.label.clone(), "2 after".into()),
            ),
        )
        .await?;
        run.step(
            "unwrapped",
            record(self.label.clone(), "3 unwrapped".into()),
        )
        .await?;
        Ok(())
    }
}

/// Sets the attribute `name` to `value` from the run, then sleeps.
#[derive(Queueable)]
pub struct Relabel {
    /// The tenant, from the scope that started the run.
    pub tenant: JobTenant,
    /// The attribute's name.
    pub name: String,
    /// The attribute's value.
    pub value: String,
}

#[workflow::workflow(name = "tenancy_tests.relabel")]
impl Relabel {
    async fn handle(self, run: &Run) -> laravel::Result<()> {
        run.set_attribute(self.name.clone(), self.value.clone());
        run.sleep(1.hours()).await?;
        Ok(())
    }
}

/// Waits on `expenses.{id}.decision`, then records the decision as its tenant.
#[derive(Queueable)]
pub struct Expense {
    /// The tenant, from the scope that started the run.
    pub tenant: JobTenant,
    /// The tenant key, to tell rows apart.
    pub label: String,
    /// The expense, which names the wait token.
    pub expense_id: i64,
}

#[workflow::workflow(name = "tenancy_tests.expense")]
impl Expense {
    async fn handle(self, run: &Run) -> laravel::Result<()> {
        let decision = run
            .wait_for::<String>(format!("expenses.{}.decision", self.expense_id))
            .await?;
        run.step(
            "decided",
            as_tenant(
                &self.tenant,
                &teams(),
                record(self.label.clone(), format!("decided: {decision}")),
            ),
        )
        .await?;
        Ok(())
    }
}

fn expense(team: &Team, expense_id: i64) -> laravel::Result<Expense> {
    Ok(Expense {
        tenant: JobTenant::require()?,
        label: team.0.clone(),
        expense_id,
    })
}

async fn start_expense(team: &Team, expense_id: i64) -> RunId {
    as_team(team, async { expense(team, expense_id)?.start().await }).await
}

async fn start_probe(team: &Team) -> RunId {
    as_team(team, async {
        ScopeProbe {
            tenant: JobTenant::require()?,
            label: team.0.clone(),
        }
        .start()
        .await
    })
    .await
}

fn decisions(seen: &[Seen]) -> Vec<(&str, &str)> {
    seen.iter()
        .map(|row| (row.label.as_str(), row.phase.as_str()))
        .collect()
}

// ---------------------------------------------------------------------------------------------
// 1. Steps run as the tenant.

const SCOPE: &str = "scope";

fn scope_app() -> Application {
    wf_app(SCOPE)
}

#[laravel::test(app = scope_app)]
async fn a_wrapped_step_runs_as_its_tenant_before_and_after_a_sleep(app: Application) {
    let Some(url) = database_url("a_wrapped_step_runs_as_its_tenant_before_and_after_a_sleep")
    else {
        return;
    };
    let keys = vec![queue_key(SCOPE), process_key("wf_scope_acme")];
    with_queue(&url, keys, |teams| async move {
        prepare().await;
        let acme = &teams[1];
        let id = start_probe(acme).await;

        work_past_sleep(&app).await;
        assert_eq!(status(id).await, "Completed");

        let seen = seen().await;
        assert_eq!(seen.len(), 3, "{seen:#?}");
        // Both wrapped steps, before and after the sleep: the tenant, its database, for_tenant().
        for row in &seen[..2] {
            assert_eq!(row.tenant.as_deref(), Some(acme.0.as_str()), "{row:?}");
            assert_eq!(row.database, database_of(&acme.0), "{row:?}");
            assert_eq!(row.for_tenant, "ok", "{row:?}");
        }
        // A step that isn't wrapped still has no tenant (the framework has no hook), and
        // for_tenant() fails closed there.
        let unwrapped = &seen[2];
        assert_eq!(unwrapped.phase, "3 unwrapped");
        assert_eq!(unwrapped.tenant, None);
        assert!(unwrapped.for_tenant.contains("no tenant"), "{unwrapped:?}");

        // The run carries its segment.
        let run = Box::pin(tenancy::central(workflow::find(id)))
            .await
            .unwrap()
            .unwrap();
        let tenant_segment = format!("tenant:{}", acme.0);
        assert_eq!(
            run.attributes().get(tenant_workflows::SEGMENT_ATTRIBUTE),
            Some(&tenant_segment)
        );
        assert_eq!(
            run.attributes().get(tenant_workflows::TENANT_ATTRIBUTE),
            Some(&acme.0)
        );
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// 2. Wait tokens are the tenant's own.

const TOKENS: &str = "tokens";

fn tokens_app() -> Application {
    wf_app(TOKENS)
}

#[laravel::test(app = tokens_app)]
async fn each_tenant_has_its_own_wait_tokens(app: Application) {
    let Some(url) = database_url("each_tenant_has_its_own_wait_tokens") else {
        return;
    };
    let keys = vec![
        queue_key(TOKENS),
        process_key("wf_tok_acme"),
        process_key("wf_tok_globex"),
    ];
    with_queue(&url, keys, |teams| async move {
        prepare().await;
        let (acme, globex) = (&teams[1], &teams[2]);
        let token = "expenses.42.decision";

        // Both tenants' expense 42 wait on the same token, each its own.
        let acme_run = start_expense(acme, 42).await;
        let globex_run = start_expense(globex, 42).await;
        work(&app).await;
        assert_eq!(status(acme_run).await, "Waiting");
        assert_eq!(status(globex_run).await, "Waiting");

        // Each tenant sees its own run waiting on the token.
        for (team, run) in [(acme, acme_run), (globex, globex_run)] {
            let waiting = as_team(team, workflow::waiting_for(token))
                .await
                .expect("the tenant's own run");
            assert_eq!(waiting.id(), run);
            assert_eq!(waiting.waiting_for().collect::<Vec<_>>(), [token]);
        }

        // A resume from globex reaches globex's run only.
        let resumed = as_team(globex, workflow::resume(token, "from globex".to_owned())).await;
        assert_eq!(resumed, Resumed::Delivered);
        work(&app).await;
        assert_eq!(status(globex_run).await, "Completed");
        assert_eq!(status(acme_run).await, "Waiting");

        // A resume from central code reaches neither.
        let resumed = Box::pin(tenancy::central(workflow::resume(
            token,
            "from central".to_owned(),
        )))
        .await
        .unwrap();
        assert_eq!(resumed, Resumed::NotFound);

        let resumed = as_team(acme, workflow::resume(token, "from acme".to_owned())).await;
        assert_eq!(resumed, Resumed::Delivered);
        work(&app).await;
        assert_eq!(status(acme_run).await, "Completed");

        let seen = seen().await;
        assert_eq!(
            decisions(&seen),
            [
                (acme.0.as_str(), "decided: from acme"),
                (globex.0.as_str(), "decided: from globex")
            ],
            "{seen:#?}"
        );
        for row in &seen {
            assert_eq!(row.tenant.as_deref(), Some(row.label.as_str()));
        }
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// 2b. Resume and webhook URLs on the tenant's route.

const URLS: &str = "urls";

fn urls_app() -> Application {
    wf_app(URLS)
}

fn path(link: &str) -> String {
    let parsed = url::Url::parse(link).unwrap();
    format!("{}?{}", parsed.path(), parsed.query().unwrap_or_default())
}

#[laravel::test(app = urls_app)]
async fn resume_and_webhook_urls_resume_only_their_tenants_runs(app: Application) {
    let Some(url) = database_url("resume_and_webhook_urls_resume_only_their_tenants_runs") else {
        return;
    };
    let keys = vec![
        queue_key(URLS),
        process_key("wf_url_acme"),
        process_key("wf_url_globex"),
    ];
    with_queue(&url, keys, |teams| async move {
        prepare().await;
        let (acme, globex) = (&teams[1], &teams[2]);

        // acme builds links for expenses 7 and 8, with the package and with the framework.
        let (resume_link, webhook_link, framework_link) = as_team(acme, async {
            let resume = tenant_workflows::resume_url(
                "expenses.7.decision",
                "approved by acme's link".to_owned(),
            )?
            .expires(1.hours())
            .to_string();
            let webhook = tenant_workflows::webhook_url("expenses.8.decision")?.to_string();
            let framework =
                workflow::resume_url("expenses.7.decision", "framework link".to_owned())?
                    .to_string();
            Ok::<_, laravel::Error>((resume, webhook, framework))
        })
        .await;
        assert!(
            resume_link.contains(tenant_workflows::RESUME_PATH),
            "{resume_link}"
        );

        // Only globex has runs for expenses 7 and 8.
        let globex_7 = start_expense(globex, 7).await;
        let globex_8 = start_expense(globex, 8).await;
        work(&app).await;

        // acme's links on globex: refused before anything is resumed.
        app.get(path(&resume_link))
            .header("x-tenant", &globex.0)
            .await
            .assert_status(403);
        app.post(path(&webhook_link))
            .header("x-tenant", &globex.0)
            .json(serde_json::json!("posted to acme's webhook"))
            .await
            .assert_status(403);
        // On acme: acme has no run waiting, so nothing is resumed.
        app.get(path(&resume_link))
            .header("x-tenant", &acme.0)
            .await
            .assert_status(404);
        app.post(path(&webhook_link))
            .header("x-tenant", &acme.0)
            .json(serde_json::json!("posted to acme's webhook"))
            .await
            .assert_status(404);
        // The framework's own route runs centrally: it reaches no tenant's run.
        app.get(path(&framework_link)).await.assert_status(404);
        work(&app).await;
        assert_eq!(status(globex_7).await, "Waiting");
        assert_eq!(status(globex_8).await, "Waiting");

        // globex's own links resume globex's runs.
        let (resume_link, webhook_link) = as_team(globex, async {
            let resume =
                tenant_workflows::resume_url("expenses.7.decision", "approved".to_owned())?
                    .to_string();
            let webhook = tenant_workflows::webhook_url("expenses.8.decision")?.to_string();
            Ok::<_, laravel::Error>((resume, webhook))
        })
        .await;
        app.get(path(&resume_link))
            .header("x-tenant", &globex.0)
            .await
            .assert_status(202);
        app.post(path(&webhook_link))
            .header("x-tenant", &globex.0)
            .json(serde_json::json!("scanned"))
            .await
            .assert_status(202);
        work(&app).await;
        assert_eq!(status(globex_7).await, "Completed");
        assert_eq!(status(globex_8).await, "Completed");
        let seen = seen().await;
        assert_eq!(
            decisions(&seen),
            [
                (globex.0.as_str(), "decided: approved"),
                (globex.0.as_str(), "decided: scanned")
            ],
            "{seen:#?}"
        );

        // A link built outside a tenant scope is refused.
        let refused = Box::pin(tenancy::central(async {
            tenant_workflows::resume_url("expenses.7.decision", true)
        }))
        .await
        .unwrap_err();
        assert!(
            matches!(tenancy_error(&refused), Some(TenancyError::NoTenant)),
            "{refused}"
        );
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// 3. Unique keys are the tenant's own.

const UNIQUE: &str = "unique";

fn unique_app() -> Application {
    wf_app(UNIQUE)
}

#[laravel::test(app = unique_app)]
async fn each_tenant_has_its_own_unique_keys(app: Application) {
    let Some(url) = database_url("each_tenant_has_its_own_unique_keys") else {
        return;
    };
    let keys = vec![
        queue_key(UNIQUE),
        process_key("wf_uni_acme"),
        process_key("wf_uni_globex"),
    ];
    with_queue(&url, keys, |teams| async move {
        prepare().await;
        let (acme, globex) = (&teams[1], &teams[2]);
        let unique = |team: &Team| {
            let team = team.clone();
            async move { expense(&team, 42)?.start().unique("expenses.42").await }
        };

        let Started::New(acme_run) = as_team(acme, unique(acme)).await else {
            panic!("acme's start wasn't new");
        };
        let Started::New(globex_run) = as_team(globex, unique(globex)).await else {
            panic!("globex got another run back");
        };
        assert_ne!(acme_run, globex_run);
        // Within one tenant the key still holds.
        assert_eq!(
            as_team(acme, unique(acme)).await,
            Started::Existing(acme_run)
        );
        work(&app).await;
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// 4. Finding and cancelling runs by ID.

const BY_ID: &str = "by_id";

fn by_id_app() -> Application {
    wf_app(BY_ID)
}

#[laravel::test(app = by_id_app)]
async fn a_tenant_finds_and_cancels_only_its_own_runs(app: Application) {
    let Some(url) = database_url("a_tenant_finds_and_cancels_only_its_own_runs") else {
        return;
    };
    let keys = vec![
        queue_key(BY_ID),
        process_key("wf_id_acme"),
        process_key("wf_id_globex"),
    ];
    with_queue(&url, keys, |teams| async move {
        prepare().await;
        let (acme, globex) = (&teams[1], &teams[2]);
        let acme_run = as_team(acme, async {
            expense(acme, 9)?
                .start()
                .attribute("customer", "acme's secret customer")
                .await
        })
        .await;
        work(&app).await;

        let (found, cancelled) = as_team(globex, async {
            let found = workflow::find(acme_run).await?;
            let cancelled = workflow::cancel(acme_run).reason("globex did it").await?;
            Ok::<_, laravel::Error>((found, cancelled))
        })
        .await;
        assert!(found.is_none(), "globex read acme's run");
        assert!(!cancelled, "globex cancelled acme's run");
        assert_eq!(status(acme_run).await, "Waiting");

        // acme, and central code, still see it; acme can cancel its own.
        let found = as_team(acme, workflow::find(acme_run))
            .await
            .expect("acme's run");
        assert_eq!(
            found.attributes().get("customer").map(String::as_str),
            Some("acme's secret customer")
        );
        assert!(as_team(acme, workflow::cancel(acme_run).into_future()).await);
        assert_eq!(status(acme_run).await, "Cancelled");
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// 5. Lifecycle: deprovision, scheduled deletion, maintenance, a tenant that's gone.

const DEPROVISION: &str = "deprovision";

fn deprovision_app() -> Application {
    wf_app(DEPROVISION)
}

#[laravel::test(app = deprovision_app)]
async fn deprovisioning_cancels_and_deletes_the_tenants_runs(app: Application) {
    let Some(url) = database_url("deprovisioning_cancels_and_deletes_the_tenants_runs") else {
        return;
    };
    let keys = vec![
        queue_key(DEPROVISION),
        process_key("wf_dep_acme"),
        process_key("wf_dep_globex"),
    ];
    with_queue(&url, keys, |teams| async move {
        prepare().await;
        let (acme, globex) = (&teams[1], &teams[2]);
        let acme_run = start_probe(acme).await;
        let acme_waiting = start_expense(acme, 1).await;
        let globex_run = start_expense(globex, 1).await;
        work(&app).await;
        assert_eq!(status(acme_run).await, "Waiting");

        laravel::resolve::<Tenants>()
            .await
            .unwrap()
            .deprovision(acme)
            .await
            .unwrap();

        // acme's runs are gone; globex's isn't touched.
        assert!(!exists(acme_run).await);
        assert!(!exists(acme_waiting).await);
        assert_eq!(status(globex_run).await, "Waiting");
        tokio::time::sleep(std::time::Duration::from_millis(1300)).await;
        work(&app).await;
        let seen = seen().await;
        assert_eq!(
            decisions(&seen),
            [(acme.0.as_str(), "1 before")],
            "{seen:#?}"
        );
    })
    .await;
}

const DELETION: &str = "deletion";

fn deletion_app() -> Application {
    wf_app_in(DELETION, Mode::SingleDatabase)
}

#[laravel::test(app = deletion_app)]
async fn scheduled_deletion_cancels_and_deletes_the_tenants_runs(app: Application) {
    let Some(url) = database_url("scheduled_deletion_cancels_and_deletes_the_tenants_runs") else {
        return;
    };
    let keys = vec![queue_key(DELETION)];
    with_queue(&url, keys, |_| async move {
        prepare().await;
        app.command("migrate").await.assert_successful();
        let (acme, globex) = (
            Team(process_key("wf_del_acme")),
            Team(process_key("wf_del_globex")),
        );
        let acme_run = start_expense(&acme, 1).await;
        let globex_run = start_expense(&globex, 1).await;
        work(&app).await;

        let tenants = laravel::resolve::<Tenants>().await.unwrap();
        deletion::schedule(&tenants, &acme.0, std::time::Duration::ZERO)
            .await
            .unwrap();
        app.command("tenants:delete-due").await.assert_successful();

        assert!(!exists(acme_run).await);
        assert_eq!(status(globex_run).await, "Waiting");
    })
    .await;
}

const MAINTENANCE: &str = "maintenance";

fn maintenance_app() -> Application {
    wf_app(MAINTENANCE)
}

#[laravel::test(app = maintenance_app)]
async fn a_tenant_in_maintenance_has_its_runs_held(app: Application) {
    let Some(url) = database_url("a_tenant_in_maintenance_has_its_runs_held") else {
        return;
    };
    let keys = vec![queue_key(MAINTENANCE), process_key("wf_mnt_acme")];
    with_queue(&url, keys, |teams| async move {
        prepare().await;
        let acme = &teams[1];
        let id = start_probe(acme).await;
        app.command(&format!("tenants:down --tenant={}", acme.0))
            .await
            .assert_successful();

        work(&app).await;
        // Held, not run: no step ran, and the run isn't failed.
        assert_eq!(seen().await, []);
        assert_eq!(status(id).await, "Pending");
        // The framework scheduled a fresh advance for later, rather than fail this one and let
        // the queue retry it: its lookup of the held run, with no scope, was answered.
        let jobs = |sql: &'static str| async move {
            laravel::db::connection(QUEUE_DB)
                .unwrap()
                .query(support::q(sql))
                .scalar::<i64>()
                .await
                .unwrap()
                .unwrap_or(0)
        };
        assert_eq!(jobs("SELECT count(*) FROM jobs").await, 1);
        assert_eq!(
            jobs("SELECT count(*) FROM jobs WHERE attempts > 0").await,
            0,
            "the held advance failed and was released for a retry"
        );

        app.command(&format!("tenants:up --tenant={}", acme.0))
            .await
            .assert_successful();
        // The framework tries a held run again 10 seconds later.
        tokio::time::sleep(std::time::Duration::from_millis(10_500)).await;
        work_past_sleep(&app).await;
        assert_eq!(status(id).await, "Completed");
        assert_eq!(seen().await.len(), 3);
    })
    .await;
}

const GONE: &str = "gone";

fn gone_app() -> Application {
    wf_app(GONE)
}

#[laravel::test(app = gone_app)]
async fn a_run_whose_tenant_no_longer_exists_is_cancelled(app: Application) {
    let Some(url) = database_url("a_run_whose_tenant_no_longer_exists_is_cancelled") else {
        return;
    };
    let keys = vec![queue_key(GONE), process_key("gone_wf")];
    with_queue(&url, keys, |teams| async move {
        prepare().await;
        // The finder doesn't know `gone_*` tenants, so enter its scope by hand to start the run.
        let id = start_probe(&teams[1]).await;
        work(&app).await;
        assert_eq!(status(id).await, "Cancelled");
        assert_eq!(seen().await, []);
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// Central runs, runs from before the store, a lost scope, and the boot check.

const CENTRAL: &str = "central";

fn central_app() -> Application {
    wf_app(CENTRAL)
}

#[laravel::test(app = central_app)]
async fn central_runs_are_kept_apart_from_tenants(app: Application) {
    let Some(url) = database_url("central_runs_are_kept_apart_from_tenants") else {
        return;
    };
    let keys = vec![queue_key(CENTRAL), process_key("wf_cen_acme")];
    with_queue(&url, keys, |teams| async move {
        prepare().await;
        let acme = &teams[1];
        let central = Box::pin(tenancy::central(async {
            Expense {
                tenant: JobTenant::central(),
                label: "central".into(),
                expense_id: 5,
            }
            .start()
            .await
        }))
        .await
        .unwrap();
        let acme_run = start_expense(acme, 5).await;
        work(&app).await;

        assert!(as_team(acme, workflow::find(central)).await.is_none());
        let resumed = Box::pin(tenancy::central(workflow::resume(
            "expenses.5.decision",
            "central".to_owned(),
        )))
        .await
        .unwrap();
        assert_eq!(resumed, Resumed::Delivered);
        work(&app).await;
        assert_eq!(status(central).await, "Completed");
        assert_eq!(status(acme_run).await, "Waiting");
        let seen = seen().await;
        assert_eq!(decisions(&seen), [("central", "decided: central")]);
        assert_eq!(seen[0].tenant, None);
    })
    .await;
}

const UNSEGMENTED: &str = "unsegmented";

fn unsegmented_app() -> Application {
    wf_app(UNSEGMENTED)
}

#[laravel::test(app = unsegmented_app)]
async fn a_run_from_before_the_store_is_resumed_only_by_central_code(app: Application) {
    let Some(url) = database_url("a_run_from_before_the_store_is_resumed_only_by_central_code")
    else {
        return;
    };
    let keys = vec![queue_key(UNSEGMENTED), process_key("wf_old_acme")];
    with_queue(&url, keys, |teams| async move {
        prepare().await;
        let acme = &teams[1];
        let id = start_expense(acme, 3).await;
        work(&app).await;
        // Make it a run from before the store: no segment, an unprefixed token.
        let connection = laravel::db::connection(QUEUE_DB).unwrap();
        connection
            .query(support::q(
                "DELETE FROM workflow_attributes WHERE run_id = $1",
            ))
            .bind(id.to_string())
            .statement()
            .await
            .unwrap();
        connection
            .query(support::q(
                "UPDATE workflow_runs SET context = '{}' WHERE id = $1",
            ))
            .bind(id.to_string())
            .statement()
            .await
            .unwrap();
        connection
            .query(support::q(
                "UPDATE workflow_waits SET token = $1 WHERE run_id = $2",
            ))
            .bind("expenses.3.decision")
            .bind(id.to_string())
            .statement()
            .await
            .unwrap();

        // Restart the process's view of it: a fresh app has no remembered segments.
        let token = "expenses.3.decision";
        let resumed = as_team(acme, workflow::resume(token, "tenant".to_owned())).await;
        assert_eq!(resumed, Resumed::NotFound);
        assert!(as_team(acme, workflow::find(id)).await.is_none());
        let refused = Box::pin(tenancy::run(
            acme,
            tenant_workflows::resume_unsegmented(token, "x"),
        ))
        .await
        .unwrap()
        .unwrap_err();
        assert!(
            matches!(
                tenancy_error(&refused),
                Some(TenancyError::UnsegmentedResumeFromTenant)
            ),
            "{refused}"
        );

        let resumed = Box::pin(tenancy::central(tenant_workflows::resume_unsegmented(
            token,
            "drained".to_owned(),
        )))
        .await
        .unwrap();
        assert_eq!(resumed, Resumed::Delivered);
    })
    .await;
}

const LOST: &str = "lost";

fn lost_app() -> Application {
    wf_app(LOST)
}

fn lost_single_app() -> Application {
    wf_app_in("lost_single", Mode::SingleDatabase)
}

/// Starts and resumes inside `db::transaction`, inside `team`'s scope: the framework does both
/// after the commit, in a task of its own, without the scope.
async fn inside_a_transaction(team: &Team) -> (laravel::Result<()>, laravel::Result<()>) {
    let started = Box::pin(tenancy::run(team, async {
        laravel::db::transaction(async |_tx| {
            expense(team, 77)?.start().await?;
            Ok::<_, laravel::Error>(())
        })
        .await
    }))
    .await
    .unwrap();
    let resumed = Box::pin(tenancy::run(team, async {
        laravel::db::transaction(async |_tx| {
            workflow::resume("expenses.77.decision", "x".to_owned()).await?;
            Ok::<_, laravel::Error>(())
        })
        .await
    }))
    .await
    .unwrap();
    (started, resumed)
}

async fn assert_no_central_run(team: &Team) {
    let runs: i64 = laravel::db::connection(QUEUE_DB)
        .unwrap()
        .query(support::q(
            "SELECT count(*) FROM workflow_attributes WHERE name = 'tenancy.segment' AND value = 'central'",
        ))
        .scalar()
        .await
        .unwrap()
        .unwrap_or(0);
    assert_eq!(runs, 0, "{team:?}'s work was filed as central");
}

#[laravel::test(app = lost_app)]
async fn a_start_or_resume_that_lost_its_tenant_fails(_app: Application) {
    let Some(url) = database_url("a_start_or_resume_that_lost_its_tenant_fails") else {
        return;
    };
    let keys = vec![queue_key(LOST), process_key("wf_lost_acme")];
    with_queue(&url, keys, |teams| async move {
        prepare().await;
        let (started, resumed) = inside_a_transaction(&teams[1]).await;
        assert!(started.is_err() && resumed.is_err());
        assert_no_central_run(&teams[1]).await;
    })
    .await;
}

#[laravel::test(app = lost_single_app)]
async fn a_start_or_resume_that_lost_its_tenant_fails_in_single_database_mode(_app: Application) {
    let Some(url) =
        database_url("a_start_or_resume_that_lost_its_tenant_fails_in_single_database_mode")
    else {
        return;
    };
    let keys = vec![queue_key("lost_single")];
    with_queue(&url, keys, |_| async move {
        prepare().await;
        let acme = Team(process_key("wf_lost1_acme"));
        let (started, resumed) = inside_a_transaction(&acme).await;
        for result in [&started, &resumed] {
            let error = result.as_ref().unwrap_err();
            assert!(
                format!("{error:#}").contains("outside the tenant scope"),
                "{error:#}"
            );
        }
        assert_no_central_run(&acme).await;
    })
    .await;
}

fn untenanted_app() -> Application {
    support::database_builder(&support::unreachable_url(), |_| {})
        .with_config(|config, _env| {
            config.workflow.default = "memory".into();
        })
        .create()
}

#[laravel::test]
async fn the_application_refuses_to_boot_with_a_store_that_isnt_tenant_aware() {
    let error = untenanted_app().boot().await.unwrap_err();
    assert!(
        matches!(
            tenancy_error(&error),
            Some(TenancyError::WorkflowStoreNotTenantAware { store }) if store == "memory"
        ),
        "{error}"
    );
    // The error names the one line to add.
    assert!(
        error
            .to_string()
            .contains("add `laravel_rust_tenancy::workflows::configure(config);` after that line"),
        "{error}"
    );
}

fn single_untenanted_app() -> Application {
    support::database_builder(&support::unreachable_url(), |config| {
        config.mode = Mode::SingleDatabase;
    })
    .with_config(|config, _env| {
        config.workflow.default = "database".into();
    })
    .create()
}

#[laravel::test]
async fn single_database_mode_refuses_a_store_that_isnt_tenant_aware_too() {
    let error = single_untenanted_app().boot().await.unwrap_err();
    assert!(
        matches!(
            tenancy_error(&error),
            Some(TenancyError::WorkflowStoreNotTenantAware { .. })
        ),
        "{error}"
    );
}

/// An application with no workflow config of its own: the provider wraps the store
/// `WORKFLOW_STORE` chose.
fn plain_app(store: &'static str, mode: Mode) -> Application {
    support::database_builder(&support::unreachable_url(), move |config| {
        config.mode = mode;
    })
    .with_env("WORKFLOW_STORE", store)
    .create()
}

fn wrapped_store(app: &Application) -> (String, String) {
    let config = app.config();
    let default = config.workflow.default.clone();
    let Some(StoreConfig::Custom(custom)) = config.workflow.stores.get(&default) else {
        panic!("the default `{default}` isn't a custom store");
    };
    let wraps = laravel::config::DriverSettings::downcast::<WorkflowStoreSettings>(
        custom.settings.as_ref(),
        format_args!("workflow store `{default}`"),
    )
    .unwrap()
    .wraps
    .clone();
    (default, wraps)
}

#[laravel::test]
async fn the_provider_makes_the_default_store_tenant_aware_with_no_line_in_the_app() {
    for (store, mode) in [
        ("database", Mode::Database),
        ("memory", Mode::Database),
        ("database", Mode::SingleDatabase),
    ] {
        let app = plain_app(store, mode);
        app.boot().await.unwrap();
        assert_eq!(
            wrapped_store(&app),
            (tenant_workflows::STORE.to_owned(), store.to_owned()),
            "{store} in {mode:?}"
        );
    }
}

fn reconfigured_app() -> Application {
    support::database_builder(&support::unreachable_url(), |_| {})
        .with_config(|config, _env| {
            config.workflow.default = "memory".into();
            tenant_workflows::configure(config);
        })
        .create()
}

#[laravel::test]
async fn configure_after_changing_the_default_wraps_the_new_default() {
    let app = reconfigured_app();
    app.boot().await.unwrap();
    assert_eq!(
        wrapped_store(&app),
        (tenant_workflows::STORE.to_owned(), "memory".to_owned())
    );
}

// ---------------------------------------------------------------------------------------------
// 9. Attributes can't reach the run's tenant (review 9, R9-3).

const ATTRIBUTES: &str = "attributes";

fn attributes_app() -> Application {
    wf_app(ATTRIBUTES)
}

async fn count_runs() -> i64 {
    laravel::db::connection(QUEUE_DB)
        .unwrap()
        .query(support::q("SELECT count(*) FROM workflow_runs"))
        .scalar()
        .await
        .unwrap()
        .unwrap_or(0)
}

#[laravel::test(app = attributes_app)]
async fn attributes_that_would_collide_or_overflow_are_refused(app: Application) {
    let Some(url) = database_url("attributes_that_would_collide_or_overflow_are_refused") else {
        return;
    };
    let keys = vec![queue_key(ATTRIBUTES), process_key("wf_attr_acme")];
    with_queue(&url, keys, |teams| async move {
        prepare().await;
        let acme = &teams[1];

        // At start: nothing is saved.
        for (name, value) in [
            ("Tenant", "acme".to_owned()),
            ("TENANT", acme.0.clone()),
            ("tenant", "someone-else".to_owned()),
            ("tenancy.segment", "central".to_owned()),
            ("Tenancy.Segment", format!("tenant:{}", acme.0)),
            ("customer", "x".repeat(256)),
            (&*"n".repeat(256), "x".to_owned()),
        ] {
            let error = Box::pin(tenancy::run(acme, async {
                expense(acme, 1)?.start().attribute(name, value).await
            }))
            .await
            .unwrap()
            .unwrap_err();
            assert!(
                matches!(
                    tenancy_error(&error),
                    Some(
                        TenancyError::ReservedWorkflowAttribute { .. }
                            | TenancyError::WorkflowAttributeTooLong { .. }
                    )
                ),
                "{name}: {error}"
            );
        }
        assert_eq!(count_runs().await, 0, "a refused start saved a run");
        // 255 characters fit.
        as_team(acme, async {
            expense(acme, 2)?
                .start()
                .attribute("customer", "x".repeat(255))
                .await
        })
        .await;

        // From the run: the advance fails and changes nothing.
        let id = as_team(acme, async {
            Relabel {
                tenant: JobTenant::require()?,
                name: "Tenant".into(),
                value: "someone-else".into(),
            }
            .start()
            .await
        })
        .await;
        let _ = tokio::time::timeout(std::time::Duration::from_secs(10), work(&app)).await;
        let run = Box::pin(tenancy::central(workflow::find(id)))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            run.attributes().get(tenant_workflows::TENANT_ATTRIBUTE),
            Some(&acme.0)
        );
        assert_eq!(run.attributes().get("Tenant"), None);
        assert_eq!(
            run.attributes().get(tenant_workflows::SEGMENT_ATTRIBUTE),
            Some(&format!("tenant:{}", acme.0))
        );
    })
    .await;
}

const LOST_ATTRIBUTES: &str = "lost_attrs";

fn lost_attributes_app() -> Application {
    wf_app_in(LOST_ATTRIBUTES, Mode::SingleDatabase)
}

#[laravel::test(app = lost_attributes_app)]
async fn a_run_keeps_its_tenant_when_its_attributes_are_lost(app: Application) {
    let Some(url) = database_url("a_run_keeps_its_tenant_when_its_attributes_are_lost") else {
        return;
    };
    let keys = vec![queue_key(LOST_ATTRIBUTES)];
    with_queue(&url, keys, |_| async move {
        prepare().await;
        app.command("migrate").await.assert_successful();
        // A key that another key starts with.
        let acme = Team(process_key("wf_lost_acme"));
        let acme_2 = Team(format!("{}-2", acme.0));
        let id = start_expense(&acme, 7).await;
        let other = start_expense(&acme_2, 7).await;
        work(&app).await;
        // What a failed attribute write in the framework leaves: no attributes at all.
        laravel::db::connection(QUEUE_DB)
            .unwrap()
            .query(support::q("DELETE FROM workflow_attributes"))
            .statement()
            .await
            .unwrap();

        // Still acme's: acme sees it, another tenant doesn't.
        assert!(as_team(&acme, workflow::find(id)).await.is_some());
        assert!(as_team(&acme_2, workflow::find(id)).await.is_none());
        assert!(as_team(&acme_2, workflow::find(other)).await.is_some());

        // And deleted with acme, and only with acme.
        let tenants = laravel::resolve::<Tenants>().await.unwrap();
        deletion::schedule(&tenants, &acme.0, std::time::Duration::ZERO)
            .await
            .unwrap();
        app.command("tenants:delete-due").await.assert_successful();
        assert!(!exists(id).await, "acme's run outlived acme");
        assert_eq!(status(other).await, "Waiting");
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// 10. A missing scope is never central (review 9, R9-1).

const NO_SCOPE: &str = "no_scope";
const NO_SCOPE_SINGLE: &str = "no_scope_single";

fn no_scope_app() -> Application {
    wf_app(NO_SCOPE)
}

fn no_scope_single_app() -> Application {
    wf_app_in(NO_SCOPE_SINGLE, Mode::SingleDatabase)
}

fn without_scope(error: &laravel::Error) -> bool {
    matches!(
        tenancy_error(error),
        Some(TenancyError::WorkflowWithoutScope)
    )
}

async fn a_missing_scope_is_refused(app: &Application, acme: &Team) {
    let central = Box::pin(tenancy::central(async {
        Expense {
            tenant: JobTenant::central(),
            label: "central".into(),
            expense_id: 3,
        }
        .start()
        .await
    }))
    .await
    .unwrap();
    let acme_run = start_expense(acme, 3).await;
    work(app).await;

    // No scope at all: refused, whatever the call.
    let started = Expense {
        tenant: JobTenant::central(),
        label: "none".into(),
        expense_id: 4,
    }
    .start()
    .await
    .unwrap_err();
    assert!(without_scope(&started), "{started}");
    let resumed = workflow::resume("expenses.3.decision", "no scope".to_owned())
        .await
        .unwrap_err();
    assert!(without_scope(&resumed), "{resumed}");
    let found = workflow::find(central).await.unwrap_err();
    assert!(without_scope(&found), "{found}");
    let cancelled = workflow::cancel(central).into_future().await.unwrap_err();
    assert!(without_scope(&cancelled), "{cancelled}");
    let waiting = workflow::waiting_for("expenses.3.decision")
        .await
        .unwrap_err();
    assert!(without_scope(&waiting), "{waiting}");
    assert_eq!(status(central).await, "Waiting");
    assert_eq!(status(acme_run).await, "Waiting");

    // The framework's commands run as central code.
    app.command(&format!("workflow:show {acme_run}"))
        .await
        .assert_successful();
    app.command(&format!("workflow:list --attribute tenant={}", acme.0))
        .await
        .assert_successful();
    app.command(&format!("workflow:cancel {central} --reason=operator"))
        .await
        .assert_successful();
    assert_eq!(status(central).await, "Cancelled");
    assert_eq!(status(acme_run).await, "Waiting");
}

#[laravel::test(app = no_scope_app)]
async fn a_missing_scope_is_never_central(app: Application) {
    let Some(url) = database_url("a_missing_scope_is_never_central") else {
        return;
    };
    let keys = vec![queue_key(NO_SCOPE), process_key("wf_none_acme")];
    with_queue(&url, keys, |teams| async move {
        prepare().await;
        a_missing_scope_is_refused(&app, &teams[1]).await;
    })
    .await;
}

#[laravel::test(app = no_scope_single_app)]
async fn a_missing_scope_is_never_central_in_single_database_mode(app: Application) {
    let Some(url) = database_url("a_missing_scope_is_never_central_in_single_database_mode") else {
        return;
    };
    let keys = vec![queue_key(NO_SCOPE_SINGLE)];
    with_queue(&url, keys, |_| async move {
        prepare().await;
        a_missing_scope_is_refused(&app, &Team(process_key("wf_none_s_acme"))).await;
    })
    .await;
}

const CENTRAL_LINKS: &str = "central_links";

fn central_links_app() -> Application {
    wf_app(CENTRAL_LINKS)
}

#[laravel::test(app = central_links_app)]
async fn central_runs_are_resumed_through_the_central_route(app: Application) {
    let Some(url) = database_url("central_runs_are_resumed_through_the_central_route") else {
        return;
    };
    let keys = vec![queue_key(CENTRAL_LINKS), process_key("wf_clink_acme")];
    with_queue(&url, keys, |teams| async move {
        prepare().await;
        let acme = &teams[1];
        let central = Box::pin(tenancy::central(async {
            Expense {
                tenant: JobTenant::central(),
                label: "central".into(),
                expense_id: 6,
            }
            .start()
            .await
        }))
        .await
        .unwrap();
        work(&app).await;

        let (link, framework_link) = Box::pin(tenancy::central(async {
            let link =
                tenant_workflows::central_resume_url("expenses.6.decision", "paid".to_owned())?
                    .to_string();
            let framework =
                workflow::resume_url("expenses.6.decision", "framework".to_owned())?.to_string();
            Ok::<_, laravel::Error>((link, framework))
        }))
        .await
        .unwrap();
        assert!(
            link.contains(tenant_workflows::CENTRAL_RESUME_PATH),
            "{link}"
        );
        // A tenant can't build one.
        let refused = Box::pin(tenancy::run(acme, async {
            tenant_workflows::central_webhook_url("expenses.6.decision")
        }))
        .await
        .unwrap()
        .unwrap_err();
        assert!(
            matches!(
                tenancy_error(&refused),
                Some(TenancyError::CentralWorkflowLinkInTenant)
            ),
            "{refused}"
        );

        // The framework's route resumes nothing; the central route does, on a central domain.
        assert_eq!(
            url::Url::parse(&link).unwrap().host_str(),
            Some("localhost"),
            "{link}"
        );
        app.get(path(&framework_link))
            .header("host", "localhost")
            .await
            .assert_status(404);
        app.get(path(&link))
            .header("host", "elsewhere.test")
            .await
            .assert_status(404);
        assert_eq!(status(central).await, "Waiting");
        app.get(path(&link))
            .header("host", "localhost")
            .await
            .assert_status(202);
        work(&app).await;
        assert_eq!(status(central).await, "Completed");
        assert_eq!(decisions(&seen().await), [("central", "decided: paid")]);
    })
    .await;
}
