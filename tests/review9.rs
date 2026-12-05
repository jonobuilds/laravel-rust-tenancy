//! Review 9: tenant-aware workflows (PR #24, d951d0b). See REVIEW-9.md.
//!
//! One `#[ignore]`d test per finding, named `r9_<n>_…`. Each asserts the behaviour the docs and
//! CHANGELOG promise, so each **fails** at d951d0b and passes once its finding is fixed:
//!
//! ```bash
//! cargo test --all-features --test review9 -- --ignored --test-threads=1
//! ```
//!
//! The `holds_…` tests aren't ignored: attacks that were tried and refused.
//!
//! The harness is the one `tests/workflows.rs` uses: real runs through the `tenancy` store
//! wrapping the framework's `database` store, the `database` queue worked by `queue:work`, on the
//! server `TENANCY_TEST_DATABASE_URL` names (or SQLite with `TENANCY_TEST_DRIVER=sqlite`).

#![allow(
    clippy::unused_async,
    clippy::large_futures,
    clippy::too_many_lines,
    clippy::doc_markdown
)]

mod support;

use std::future::IntoFuture as _;
use std::sync::Mutex;

use laravel::Application;
use laravel::config::database::ConnectionConfig;
use laravel::config::queue;
use laravel::config::workflow::StoreConfig;
use laravel::queue::Queueable;
use laravel::routing::Router;
use laravel::testing::{MakesConsoleRequests, MakesHttpRequests};
use laravel::time::ToSpan as _;
use laravel::workflow::{self, Resumed, Run, RunId};
use laravel_rust_tenancy::jobs::JobTenant;
use laravel_rust_tenancy::maintenance::{self, Maintenance};
use laravel_rust_tenancy::middleware::InitializeTenancy;
use laravel_rust_tenancy::resolvers::{FindWith, HeaderResolver, find_with};
use laravel_rust_tenancy::workflows::{self as tenant_workflows, WorkflowStoreSettings, as_tenant};
use laravel_rust_tenancy::{Mode, TenantKey, Tenants, tenancy};
use support::{
    PREFIX, Team, TestDriver, database_builder_on, database_url, process_key, url_or_unreachable,
    with_keys,
};

/// The connection that holds the queue, workflow and `r9_seen` tables: the central database.
const QUEUE_DB: &str = "queue_db";

mod queue_tables {
    laravel::queue::tables!();
}

mod workflow_tables {
    laravel::workflow::tables!();
}

type Finder = FindWith<Team, fn(TenantKey) -> std::future::Ready<laravel::Result<Option<Team>>>>;

/// Keys the finder has stopped knowing: tenants an application removed.
static REMOVED: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn teams() -> Finder {
    fn find(key: TenantKey) -> std::future::Ready<laravel::Result<Option<Team>>> {
        let removed = REMOVED
            .lock()
            .unwrap()
            .iter()
            .any(|gone| gone == key.as_str());
        std::future::ready(Ok((!removed).then(|| Team(key.into()))))
    }
    find_with(find as fn(_) -> _)
}

fn queue_key(test: &str) -> String {
    process_key(&format!("q_r9_{test}"))
}

fn r9_app(test: &'static str, mode: Mode) -> Application {
    let url = url_or_unreachable();
    let queue_url = support::with_database_name(&url, &format!("{PREFIX}{}", queue_key(test)));

    database_builder_on(&url, &queue_url.clone(), move |config| config.mode = mode)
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
            // As tests/workflows.rs: the provider has already wrapped the `database` store.
            if let Some(StoreConfig::Database(store)) = config.workflow.stores.get_mut("database") {
                store.connection = Some(QUEUE_DB.into());
            }
        })
        .with_services(|app| {
            app.instance(Tenants::new(teams()));
        })
        .with_routing(|routing, _config| {
            routing.routes(|route: &mut Router| {
                route
                    .middleware(InitializeTenancy::new(HeaderResolver::new(), teams()))
                    .group(tenant_workflows::routes);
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
            "CREATE TABLE r9_seen (label TEXT NOT NULL, phase TEXT NOT NULL, tenant TEXT)",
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

/// What a step saw: `(label, phase, the tenant scope it ran in)`.
async fn seen() -> Vec<(String, String, Option<String>)> {
    laravel::db::connection(QUEUE_DB)
        .unwrap()
        .query(support::q(
            "SELECT label, phase, tenant FROM r9_seen ORDER BY label, phase",
        ))
        .select()
        .await
        .unwrap()
        .iter()
        .map(|row| {
            (
                row.try_get("label").unwrap(),
                row.try_get("phase").unwrap(),
                row.try_get("tenant").unwrap(),
            )
        })
        .collect()
}

/// Record, from inside a step, the tenant scope the step runs in.
async fn note(label: String, phase: String) -> laravel::Result<()> {
    laravel::db::connection(QUEUE_DB)?
        .query(support::q(
            "INSERT INTO r9_seen (label, phase, tenant) VALUES ($1, $2, $3)",
        ))
        .bind(label)
        .bind(phase)
        .bind(tenancy::current_key())
        .statement()
        .await?;
    Ok(())
}

async fn count(sql: &str) -> i64 {
    laravel::db::connection(QUEUE_DB)
        .unwrap()
        .query(support::q(sql))
        .scalar()
        .await
        .unwrap()
        .unwrap_or(0)
}

/// Runs filed under the central segment.
async fn central_runs() -> i64 {
    count("SELECT count(*) FROM workflow_attributes WHERE name = 'tenancy.segment' AND value = 'central'")
        .await
}

/// Runs with no segment at all: what the store treats as "from before the store".
async fn unsegmented_runs() -> i64 {
    count(
        "SELECT count(*) FROM workflow_runs r WHERE NOT EXISTS (SELECT 1 FROM workflow_attributes a \
         WHERE a.run_id = r.id AND a.name = 'tenancy.segment')",
    )
    .await
}

/// The run as central code sees it.
async fn status(id: RunId) -> String {
    let run = Box::pin(tenancy::central(workflow::find(id)))
        .await
        .unwrap()
        .expect("the run");
    format!("{:?}", run.status())
}

/// Create the central database (`keys[0]`), then the tenants' databases (the rest).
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

async fn as_team<W>(team: &Team, future: impl Future<Output = laravel::Result<W>>) -> W {
    Box::pin(tenancy::run(team, future)).await.unwrap().unwrap()
}

fn path(link: &str) -> String {
    let parsed = url::Url::parse(link).unwrap();
    format!("{}?{}", parsed.path(), parsed.query().unwrap_or_default())
}

// ---------------------------------------------------------------------------------------------
// The workflows.

/// Waits on `token`, then records the value as its tenant.
#[derive(Queueable)]
pub struct Waiter {
    /// The tenant, from the scope that started the run.
    pub tenant: JobTenant,
    /// Tells rows apart.
    pub label: String,
    /// The wait token, as the workflow writes it.
    pub token: String,
}

#[workflow::workflow(name = "review9.waiter")]
impl Waiter {
    async fn handle(self, run: &Run) -> laravel::Result<()> {
        let decision = run.wait_for::<String>(self.token.clone()).await?;
        run.step(
            "decided",
            as_tenant(
                &self.tenant,
                &teams(),
                note(self.label.clone(), format!("decided: {decision}")),
            ),
        )
        .await?;
        Ok(())
    }
}

fn waiter(label: &str, token: &str) -> laravel::Result<Waiter> {
    Ok(Waiter {
        tenant: JobTenant::current()?,
        label: label.to_owned(),
        token: token.to_owned(),
    })
}

async fn start_waiter(team: &Team, token: &str) -> RunId {
    as_team(team, async { waiter(&team.0, token)?.start().await }).await
}

/// A tenant's run with one step that isn't wrapped in `as_tenant`: it looks up and cancels the
/// run `target`.
#[derive(Queueable)]
pub struct Meddler {
    /// The tenant, from the scope that started the run.
    pub tenant: JobTenant,
    /// Tells rows apart.
    pub label: String,
    /// A run ID, as tenant code received it.
    pub target: String,
}

#[workflow::workflow(name = "review9.meddler")]
impl Meddler {
    async fn handle(self, run: &Run) -> laravel::Result<()> {
        let (label, target) = (self.label.clone(), self.target.clone());
        run.step("meddle", async move {
            let id: RunId = target
                .parse()
                .map_err(|_| laravel::Error::msg("not a run ID"))?;
            let found = workflow::find(id).await?.is_some();
            let cancelled = workflow::cancel(id).await?;
            note(label, format!("found={found} cancelled={cancelled}")).await
        })
        .await?;
        Ok(())
    }
}

/// Labels itself with a value the attributes table can't hold, then sleeps.
#[derive(Queueable)]
pub struct Labeller {
    /// The tenant, from the scope that started the run.
    pub tenant: JobTenant,
    /// Tells rows apart.
    pub label: String,
    /// The label's value: tenant data, such as a customer's name.
    pub value: String,
}

#[workflow::workflow(name = "review9.labeller")]
impl Labeller {
    async fn handle(self, run: &Run) -> laravel::Result<()> {
        run.step(
            "one",
            as_tenant(
                &self.tenant,
                &teams(),
                note(self.label.clone(), "one".into()),
            ),
        )
        .await?;
        run.set_attribute("customer", self.value.clone());
        run.sleep(1.hours()).await?;
        Ok(())
    }
}

/// Two tenant steps in one advance, with the tenant put into maintenance between them.
#[derive(Queueable)]
pub struct Gate {
    /// The tenant, from the scope that started the run.
    pub tenant: JobTenant,
    /// Tells rows apart.
    pub label: String,
}

#[workflow::workflow(name = "review9.gate")]
impl Gate {
    async fn handle(self, run: &Run) -> laravel::Result<()> {
        let finder = teams();
        run.step(
            "one",
            as_tenant(
                &self.tenant,
                &finder,
                note(self.label.clone(), "one".into()),
            ),
        )
        .await?;
        // An operator runs `tenants:down` here, while the advance is between two steps.
        let key = self.tenant.key().cloned();
        run.step("the operator puts the tenant down", async move {
            let key = key.ok_or_else(|| laravel::Error::msg("a tenant's run"))?;
            Box::pin(tenancy::central(async move {
                let tenants = laravel::resolve::<Tenants>().await?;
                let entry = tenants
                    .find(&key)
                    .await?
                    .ok_or_else(|| laravel::Error::msg("the tenant"))?;
                maintenance::down(&entry, Maintenance::new()).await
            }))
            .await
        })
        .await?;
        run.step(
            "two",
            as_tenant(
                &self.tenant,
                &finder,
                note(self.label.clone(), "two".into()),
            ),
        )
        .await?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------
// R9-1: a start or resume that lost its tenant scope is filed as central when the `tenant` log
// label is no longer set. Three ways to get there: (a) the tenant scope was entered inside a
// transaction that central code opened; (b) another tenant's scope ended on the same request;
// (c) a task spawned with `laravel::task::spawn` outlived the scope it was spawned in.

/// Central code (a central webhook, a signup, a command) opens a transaction, then enters acme
/// to start its run; the framework starts the run after the commit. Then the same shape for
/// globex, deciding its own expense 42.
async fn inside_a_central_transaction(
    app: &Application,
    acme: &Team,
    globex: &Team,
) -> (laravel::Result<RunId>, laravel::Result<Resumed>) {
    let started = laravel::db::transaction(async |_tx| {
        Box::pin(tenancy::run(acme, async {
            waiter(&acme.0, "expenses.42.decision")?.start().await
        }))
        .await?
    })
    .await;
    work(app).await;
    let resumed = laravel::db::transaction(async |_tx| {
        Box::pin(tenancy::run(
            globex,
            workflow::resume("expenses.42.decision", "from globex".to_owned()),
        ))
        .await?
    })
    .await;
    work(app).await;
    (started, resumed)
}

/// What `Tenants::run_each_concurrent` does: two tenants' scopes on one request context.
/// globex's scope starts first and ends while acme's is still running. Then acme does exactly
/// what the docs say is refused: a start inside `db::transaction`, inside its own scope.
async fn after_another_scope_ended(acme: &Team, globex: &Team) -> laravel::Result<()> {
    let (globex_in, globex_is_in) = tokio::sync::oneshot::channel::<()>();
    let (let_globex_out, globex_may_leave) = tokio::sync::oneshot::channel::<()>();
    let (globex_left, globex_has_left) = tokio::sync::oneshot::channel::<()>();
    let globex_work = async {
        Box::pin(tenancy::run(globex, async {
            let _ = globex_in.send(());
            let _ = globex_may_leave.await;
        }))
        .await
        .unwrap();
        let _ = globex_left.send(());
    };
    let acme_work = async {
        let _ = globex_is_in.await;
        Box::pin(tenancy::run(acme, async {
            let _ = let_globex_out.send(());
            let _ = globex_has_left.await;
            laravel::db::transaction(async |_tx| {
                waiter(&acme.0, "expenses.43.decision")?.start().await?;
                Ok::<_, laravel::Error>(())
            })
            .await
        }))
        .await
        .unwrap()
    };
    let (started, ()) = tokio::join!(acme_work, globex_work);
    started
}

/// A tenant's handler hands work to `laravel::task::spawn` (not `tenancy::spawn`) and returns.
/// The task starts a run a moment after the handler's scope has ended.
async fn in_a_task_that_outlives_its_scope(acme: &Team) -> laravel::Result<RunId> {
    let (scope_ended, scope_has_ended) = tokio::sync::oneshot::channel::<()>();
    let label = acme.0.clone();
    let task = Box::pin(tenancy::run(acme, async move {
        // Built in the handler, as the tenant.
        let run = waiter(&label, "expenses.44.decision")?;
        Ok::<_, laravel::Error>(laravel::task::spawn(async move {
            let _ = scope_has_ended.await;
            run.start().await
        }))
    }))
    .await
    .unwrap()
    .unwrap();
    let _ = scope_ended.send(());
    task.await.unwrap()
}

fn r9_1_app() -> Application {
    r9_app("lost_a", Mode::SingleDatabase)
}

#[laravel::test(app = r9_1_app)]
#[ignore = "R9-1: fails until a lost scope is refused without relying on the log label"]
async fn r9_1_a_tenant_scope_inside_a_central_transaction_is_filed_as_central_and_crosses_tenants(
    app: Application,
) {
    let Some(url) = database_url("r9_1") else {
        return;
    };
    let keys = vec![queue_key("lost_a")];
    with_queue(&url, keys, |_| async move {
        prepare().await;
        let (acme, globex) = (
            &Team(process_key("r9_1_acme")),
            &Team(process_key("r9_1_globex")),
        );

        let (started, resumed) = inside_a_central_transaction(&app, acme, globex).await;

        let (central, seen) = (central_runs().await, seen().await);
        eprintln!(
            "R9-1a: started={started:?} resumed={resumed:?} central runs={central} seen={seen:?}"
        );
        // Promised: "A start or resume that lost its tenant scope … is refused rather than filed
        // as central."
        assert_eq!(central, 0, "acme's run was filed under the central segment");
        assert!(
            !seen
                .iter()
                .any(|(label, phase, _)| *label == acme.0 && phase.contains("from globex")),
            "globex's resume decided acme's run: {seen:?}"
        );
    })
    .await;
}

fn r9_1b_app() -> Application {
    r9_app("lost_b", Mode::SingleDatabase)
}

#[laravel::test(app = r9_1b_app)]
#[ignore = "R9-1 (second way in): fails until a lost scope is refused without the log label"]
async fn r9_1_b_a_start_inside_a_transaction_is_filed_as_central_when_another_scope_ended_first(
    _app: Application,
) {
    let Some(url) = database_url("r9_1b") else {
        return;
    };
    let keys = vec![queue_key("lost_b")];
    with_queue(&url, keys, |_| async move {
        prepare().await;
        let (acme, globex) = (
            &Team(process_key("r9_1b_acme")),
            &Team(process_key("r9_1b_globex")),
        );

        let started = after_another_scope_ended(acme, globex).await;

        let central = central_runs().await;
        eprintln!("R9-1b: started={started:?} central runs={central}");
        assert_eq!(central, 0, "acme's run was filed under the central segment");
        assert!(
            started.is_err(),
            "the start inside the transaction wasn't refused"
        );
    })
    .await;
}

fn r9_1c_app() -> Application {
    r9_app("lost_c", Mode::SingleDatabase)
}

#[laravel::test(app = r9_1c_app)]
#[ignore = "R9-1 (third way in): fails until a lost scope is refused without the log label"]
async fn r9_1_c_a_spawned_task_that_outlives_its_scope_starts_a_central_run(_app: Application) {
    let Some(url) = database_url("r9_1c") else {
        return;
    };
    let keys = vec![queue_key("lost_c")];
    with_queue(&url, keys, |_| async move {
        prepare().await;
        let acme = Team(process_key("r9_1c_acme"));

        let started = in_a_task_that_outlives_its_scope(&acme).await;

        let central = central_runs().await;
        eprintln!("R9-1c: started={started:?} central runs={central}");
        // Promised: "The same refusal catches a start or resume from a task spawned without
        // `tenancy::spawn`".
        assert_eq!(
            central, 0,
            "the task's run was filed under the central segment"
        );
        assert!(
            started.is_err(),
            "the start in the spawned task wasn't refused"
        );
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// R9-2: a link built with the framework's helper inside a tenant (every link sent before the
// upgrade is one) resumes a *central* run that waits on the same token.

fn r9_2_app() -> Application {
    r9_app("link", Mode::Database)
}

#[laravel::test(app = r9_2_app)]
#[ignore = "R9-2: fails until a tenant's framework link can't resume a central run"]
async fn r9_2_a_tenants_framework_link_resumes_a_central_run(app: Application) {
    let Some(url) = database_url("r9_2") else {
        return;
    };
    let keys = vec![queue_key("link"), process_key("r9_2_acme")];
    with_queue(&url, keys, |teams| async move {
        prepare().await;
        let acme = &teams[1];

        // The platform bills its tenants: a central run waits for invoice 7 to be paid.
        let central = Box::pin(tenancy::central(async {
            waiter("central", "invoices.7.paid")?.start().await
        }))
        .await
        .unwrap();
        work(&app).await;
        assert_eq!(status(central).await, "Waiting");

        // acme bills its customers the same way. Its link for *its* invoice 7, built with the
        // framework's helper (as every release before this one did).
        let link = as_team(acme, async {
            Ok::<_, laravel::Error>(
                workflow::resume_url("invoices.7.paid", "paid, says acme's link".to_owned())?
                    .to_string(),
            )
        })
        .await;
        let response = app.get(path(&link)).header("x-tenant", &acme.0).await;
        work(&app).await;

        let (state, seen) = (status(central).await, seen().await);
        eprintln!("R9-2: link={link} central run={state} seen={seen:?}");
        // Promised: "A link built with the framework's `workflow::resume_url` inside a tenant
        // finds no run there and answers 404, so it fails closed rather than resume anything."
        assert_eq!(
            state, "Waiting",
            "acme's link resumed the central run: {seen:?}"
        );
        response.assert_status(404);
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// R9-3: the segment lives in the attributes table, which the framework writes in a statement of
// its own. A failed attribute write (a value the column can't hold) leaves a tenant's run with no
// segment: a run "from before the store".

fn r9_3_app() -> Application {
    r9_app("attrs", Mode::Database)
}

#[laravel::test(app = r9_3_app)]
#[ignore = "R9-3: fails until a run can't lose (or never get) its segment"]
async fn r9_3_a_failed_attribute_write_leaves_a_tenants_run_with_no_segment(app: Application) {
    let Some(url) = database_url("r9_3") else {
        return;
    };
    if support::driver() == TestDriver::Sqlite {
        eprintln!("SKIPPED r9_3: SQLite doesn't enforce the column's length");
        return;
    }
    let keys = vec![
        queue_key("attrs"),
        process_key("r9_3_acme"),
        process_key("r9_3_globex"),
    ];
    with_queue(&url, keys, |teams| async move {
        prepare().await;
        let (acme, globex) = (&teams[1], &teams[2]);
        let long = "x".repeat(300);

        // A start labelled with tenant data that's too long for `workflow_attributes.value`.
        let mut started = Vec::new();
        for team in [acme, globex] {
            let result = Box::pin(tenancy::run(team, async {
                waiter(&team.0, "expenses.4.decision")?
                    .start()
                    .attribute("customer", long.clone())
                    .await
            }))
            .await
            .unwrap();
            started.push(result.map(|id| id.to_string()).map_err(|error| format!("{error:#}")));
        }
        // MySQL's default collation ignores case: an attribute named `Tenant` collides with the
        // store's own `tenant`, and the write fails the same way.
        if support::driver() == TestDriver::MySql {
            let result = Box::pin(tenancy::run(acme, async {
                waiter(&acme.0, "expenses.5.decision")?
                    .start()
                    .attribute("Tenant", "acme")
                    .await
            }))
            .await
            .unwrap();
            started.push(result.map(|id| id.to_string()).map_err(|error| format!("{error:#}")));
        }
        let orphans = unsegmented_runs().await;
        // The scheduled `workflow:recover` picks the orphans up, and they advance.
        app.command("workflow:recover").await.assert_successful();
        work(&app).await;
        let tokens: Vec<String> = laravel::db::connection(QUEUE_DB)
            .unwrap()
            .query(support::q("SELECT token FROM workflow_waits ORDER BY token"))
            .select()
            .await
            .unwrap()
            .iter()
            .map(|row| row.try_get("token").unwrap())
            .collect();
        let errors: Vec<Option<String>> = laravel::db::connection(QUEUE_DB)
            .unwrap()
            .query(support::q("SELECT error FROM workflow_runs ORDER BY id"))
            .select()
            .await
            .unwrap()
            .iter()
            .map(|row| row.try_get("error").unwrap())
            .collect();
        eprintln!("R9-3: started={started:?} runs with no segment={orphans} tokens={tokens:?} errors={errors:?}");
        assert_eq!(
            orphans, 0,
            "the starts failed, but left runs that belong to no tenant and advance anyway"
        );
    })
    .await;
}

fn r9_3b_app() -> Application {
    r9_app("attrs_b", Mode::Database)
}

#[laravel::test(app = r9_3b_app)]
#[ignore = "R9-3 (second way in): fails until a run can't lose its segment"]
async fn r9_3_b_a_failed_set_attribute_strips_a_running_runs_segment(app: Application) {
    let Some(url) = database_url("r9_3b") else {
        return;
    };
    if support::driver() == TestDriver::Sqlite {
        eprintln!("SKIPPED r9_3b: SQLite doesn't enforce the column's length");
        return;
    }
    let keys = vec![queue_key("attrs_b"), process_key("r9_3b_acme")];
    with_queue(&url, keys, |teams| async move {
        prepare().await;
        let acme = &teams[1];
        let id = as_team(acme, async {
            Labeller {
                tenant: JobTenant::require()?,
                label: acme.0.clone(),
                value: "x".repeat(300),
            }
            .start()
            .await
        })
        .await;
        assert_eq!(unsegmented_runs().await, 0);
        // The worker retries the failing advance; don't wait for it to give up.
        let _ = tokio::time::timeout(std::time::Duration::from_secs(20), work(&app)).await;

        let orphans = unsegmented_runs().await;
        eprintln!(
            "R9-3b: run {id} status={} runs with no segment={orphans}",
            status(id).await
        );
        assert_eq!(
            orphans, 0,
            "the run lost `tenancy.segment`: every other process sees a run of no tenant"
        );
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// R9-4: where the tenant scope was lost, `find`, `cancel` and `retry` aren't refused as `start`
// and `resume` are: they run as central code and reach every tenant's runs.

fn r9_4_app() -> Application {
    r9_app("meddle", Mode::Database)
}

#[laravel::test(app = r9_4_app)]
#[ignore = "R9-4: fails until find/cancel/retry are refused where the scope was lost"]
async fn r9_4_an_unwrapped_step_finds_and_cancels_another_tenants_run(app: Application) {
    let Some(url) = database_url("r9_4") else {
        return;
    };
    let keys = vec![
        queue_key("meddle"),
        process_key("r9_4_acme"),
        process_key("r9_4_globex"),
    ];
    with_queue(&url, keys, |teams| async move {
        prepare().await;
        let (acme, globex) = (&teams[1], &teams[2]);
        let globex_run = start_waiter(globex, "expenses.1.decision").await;
        work(&app).await;

        // In acme's scope the ID finds nothing and cancels nothing: that part of the fix holds.
        assert!(as_team(acme, workflow::find(globex_run)).await.is_none());
        assert!(!as_team(acme, workflow::cancel(globex_run).into_future()).await);

        // The same ID handed to a step of acme's run that isn't wrapped in `as_tenant`.
        as_team(acme, async {
            Meddler {
                tenant: JobTenant::require()?,
                label: acme.0.clone(),
                target: globex_run.to_string(),
            }
            .start()
            .await
        })
        .await;
        work(&app).await;

        let (state, seen) = (status(globex_run).await, seen().await);
        eprintln!("R9-4: globex's run={state} seen={seen:?}");
        assert_eq!(
            state, "Waiting",
            "a step of acme's run cancelled globex's run: {seen:?}"
        );
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// R9-5: runs with no segment keep unprefixed tokens, and the segmented tokens are plain strings
// in the same column. A tenant's resume reaches an unsegmented run whose token *is* that string.

fn r9_5_app() -> Application {
    r9_app("overlap", Mode::Database)
}

#[laravel::test(app = r9_5_app)]
#[ignore = "R9-5: fails until unsegmented tokens can't be named from a tenant's segment"]
async fn r9_5_a_tenant_resumes_a_run_from_before_the_store_whose_token_looks_segmented(
    app: Application,
) {
    let Some(url) = database_url("r9_5") else {
        return;
    };
    let keys = vec![
        queue_key("overlap"),
        process_key("r9_5_acme"),
        process_key("r9_5_globex"),
    ];
    with_queue(&url, keys, |teams| async move {
        prepare().await;
        let (acme, globex) = (&teams[1], &teams[2]);
        // acme's run from before the store. Its token held a reference its user typed:
        // `tenant:<globex>:expenses.9`.
        let old_token = format!("tenant:{}:expenses.9.decision", globex.0);
        let old = start_waiter(acme, &old_token).await;
        work(&app).await;
        let connection = laravel::db::connection(QUEUE_DB).unwrap();
        connection
            .query(support::q(
                "DELETE FROM workflow_attributes WHERE run_id = $1",
            ))
            .bind(old.to_string())
            .statement()
            .await
            .unwrap();
        connection
            .query(support::q(
                "UPDATE workflow_waits SET token = $1 WHERE run_id = $2",
            ))
            .bind(old_token.clone())
            .bind(old.to_string())
            .statement()
            .await
            .unwrap();

        // After the upgrade, globex decides its own expense 9.
        let resumed = as_team(
            globex,
            workflow::resume("expenses.9.decision", "from globex".to_owned()),
        )
        .await;
        work(&app).await;
        let seen = seen().await;
        eprintln!(
            "R9-5: resumed={resumed:?} old run={} seen={seen:?}",
            status(old).await
        );
        // Promised: "tenant code can't see, resume or cancel them".
        assert_eq!(
            resumed,
            Resumed::NotFound,
            "globex's resume reached acme's old run: {seen:?}"
        );
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// R9-6: maintenance is checked when a run is claimed, not before each step. An advance that is
// already running keeps running the tenant's steps after `tenants:down`.

fn r9_6_app() -> Application {
    r9_app("gate", Mode::Database)
}

#[laravel::test(app = r9_6_app)]
#[ignore = "R9-6: fails until a step doesn't start while its tenant is down"]
async fn r9_6_an_advance_in_flight_keeps_running_steps_after_tenants_down(app: Application) {
    let Some(url) = database_url("r9_6") else {
        return;
    };
    let keys = vec![queue_key("gate"), process_key("r9_6_acme")];
    with_queue(&url, keys, |teams| async move {
        prepare().await;
        let acme = &teams[1];
        as_team(acme, async {
            Gate {
                tenant: JobTenant::require()?,
                label: acme.0.clone(),
            }
            .start()
            .await
        })
        .await;
        work(&app).await;

        let seen = seen().await;
        eprintln!("R9-6: seen={seen:?}");
        assert!(
            seen.iter().any(|(_, phase, _)| phase == "one"),
            "the first step ran: {seen:?}"
        );
        assert!(
            !seen.iter().any(|(_, phase, _)| phase == "two"),
            "a tenant step started while the tenant was down: {seen:?}"
        );
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// R9-7: a waiting run outlives its tenant. Nothing cancels it until a worker claims it, nothing
// deletes it outside `deprovision` / `tenants:delete-due`, and a new tenant with the same key
// inherits it.

fn r9_7_app() -> Application {
    r9_app("reuse", Mode::SingleDatabase)
}

#[laravel::test(app = r9_7_app)]
#[ignore = "R9-7: fails until a tenant's runs can be forgotten in single-database mode"]
async fn r9_7_a_new_tenant_with_a_reused_key_inherits_the_old_tenants_runs(app: Application) {
    let Some(url) = database_url("r9_7") else {
        return;
    };
    let keys = vec![queue_key("reuse")];
    with_queue(&url, keys, |_| async move {
        prepare().await;
        let acme = Team(process_key("r9_7_acme"));
        let old = as_team(&acme, async {
            waiter(&acme.0, "expenses.1.decision")?
                .start()
                .attribute("customer", "the first acme's customer")
                .await
        })
        .await;
        work(&app).await;

        // The application removes the tenant. Single-database mode has no `deprovision`
        // (it refuses), and the store offers no way to forget a tenant's runs.
        REMOVED.lock().unwrap().push(acme.0.clone());
        app.command("workflow:recover").await.assert_successful();
        work(&app).await;
        let after_removal = status(old).await;

        // Someone else registers the freed key.
        REMOVED.lock().unwrap().clear();
        let found = as_team(&acme, workflow::find(old)).await;
        let customer = found
            .as_ref()
            .and_then(|run| run.attributes().get("customer").cloned());
        let resumed = as_team(
            &acme,
            workflow::resume("expenses.1.decision", "from the second acme".to_owned()),
        )
        .await;
        eprintln!("R9-7: after removal={after_removal} customer={customer:?} resumed={resumed:?}");
        assert!(
            found.is_none(),
            "the new tenant reads the old tenant's run: customer={customer:?}"
        );
        assert_eq!(resumed, Resumed::NotFound);
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// Attacks that were refused.

fn holds_lost_app() -> Application {
    r9_app("h_lost", Mode::Database)
}

/// R9-1's shapes in database-per-tenant mode, where a second check (the tenant's connection
/// is in use with no tenant) refuses what the log label misses.
#[laravel::test(app = holds_lost_app)]
async fn holds_database_per_tenant_mode_refuses_every_lost_scope_shape(app: Application) {
    let Some(url) = database_url("holds_lost") else {
        return;
    };
    let keys = vec![
        queue_key("h_lost"),
        process_key("r9_hs_acme"),
        process_key("r9_hs_globex"),
    ];
    with_queue(&url, keys, |teams| async move {
        prepare().await;
        let (acme, globex) = (&teams[1], &teams[2]);
        let (started, resumed) = inside_a_central_transaction(&app, acme, globex).await;
        let second = after_another_scope_ended(acme, globex).await;
        let third = in_a_task_that_outlives_its_scope(acme).await;
        for (shape, error) in [
            (
                "start in a central transaction",
                started.map(drop).unwrap_err(),
            ),
            (
                "resume in a central transaction",
                resumed.map(drop).unwrap_err(),
            ),
            ("start after a sibling scope ended", second.unwrap_err()),
            ("start in a spawned task", third.map(drop).unwrap_err()),
        ] {
            let text = format!("{error:#}");
            eprintln!(
                "holds (database mode): {shape}: {}",
                &text[..text.len().min(260)]
            );
        }
        assert_eq!(central_runs().await, 0);
        assert_eq!(unsegmented_runs().await, 0);
    })
    .await;
}

fn holds_tokens_app() -> Application {
    r9_app("h_tokens", Mode::Database)
}

#[laravel::test(app = holds_tokens_app)]
async fn holds_separators_prefix_keys_and_long_tokens_stay_in_their_segment(app: Application) {
    let Some(url) = database_url("holds_tokens") else {
        return;
    };
    // One key is a prefix of the other.
    let short = process_key("r9_h");
    let long = format!("{short}-2");
    let keys = vec![queue_key("h_tokens"), short, long];
    with_queue(&url, keys, |teams| async move {
        prepare().await;
        let (short, long) = (&teams[1], &teams[2]);
        let target = start_waiter(long, "expenses.1.decision").await;
        work(&app).await;

        // The shorter key writes the rest of the longer key's prefix into its token.
        let crafted = "-2:expenses.1.decision";
        assert_eq!(
            as_team(short, workflow::resume(crafted, "x".to_owned())).await,
            Resumed::NotFound
        );
        assert!(
            as_team(short, workflow::waiting_for(crafted))
                .await
                .is_none()
        );
        // Central code that names the whole stored token reaches nothing either.
        let stored = format!("tenant:{}:expenses.1.decision", long.0);
        let central = Box::pin(tenancy::central(workflow::resume(
            stored.clone(),
            "x".to_owned(),
        )))
        .await
        .unwrap();
        assert_eq!(central, Resumed::NotFound);
        // Nor does the other tenant naming it, or its upper-case and accented forms (MySQL's
        // default collation ignores case and accents).
        for token in [
            stored.clone(),
            stored.to_uppercase(),
            stored.replace("tenant", "ténant"),
            "EXPENSES.1.DECISION ".to_owned(),
        ] {
            assert_eq!(
                as_team(short, workflow::resume(token.clone(), "x".to_owned())).await,
                Resumed::NotFound,
                "{token}"
            );
        }
        // A token longer than the column: an error or nothing, never another run.
        let huge = format!("{}expenses.1.decision", "a".repeat(400));
        let outcome = Box::pin(tenancy::run(short, workflow::resume(huge, "x".to_owned())))
            .await
            .unwrap();
        assert!(!matches!(outcome, Ok(Resumed::Delivered)), "{outcome:?}");
        // A unique key that names another segment stays in its own.
        let first = as_team(long, async {
            waiter(&long.0, "u.1")?.start().unique("expenses.1").await
        })
        .await;
        let second = as_team(short, async {
            waiter(&short.0, "u.2")?
                .start()
                .unique("-2:expenses.1")
                .await
        })
        .await;
        assert_ne!(first.id(), second.id());
        assert!(matches!(second, workflow::Started::New(_)), "{second:?}");

        work(&app).await;
        assert_eq!(status(target).await, "Waiting");
    })
    .await;
}

fn holds_links_app() -> Application {
    r9_app("h_links", Mode::Database)
}

#[laravel::test(app = holds_links_app)]
async fn holds_edited_expired_moved_and_replayed_links_are_refused(app: Application) {
    let Some(url) = database_url("holds_links") else {
        return;
    };
    let keys = vec![
        queue_key("h_links"),
        process_key("r9_hl_acme"),
        process_key("r9_hl_globex"),
    ];
    with_queue(&url, keys, |teams| async move {
        prepare().await;
        let (acme, globex) = (&teams[1], &teams[2]);
        let acme_run = start_waiter(acme, "expenses.7.decision").await;
        let globex_run = start_waiter(globex, "expenses.7.decision").await;
        work(&app).await;

        let (good, expired) = as_team(acme, async {
            let good = tenant_workflows::resume_url("expenses.7.decision", "ok".to_owned())?
                .expires(1.hours())
                .to_string();
            let expired = tenant_workflows::resume_url("expenses.7.decision", "late".to_owned())?
                .expires(1.seconds())
                .to_string();
            Ok::<_, laravel::Error>((good, expired))
        })
        .await;
        tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
        let good = path(&good);

        // Expired.
        app.get(path(&expired))
            .header("x-tenant", &acme.0)
            .await
            .assert_status(403);
        // The tenant in the link edited to globex's, on globex.
        app.get(good.replace(&acme.0, &globex.0))
            .header("x-tenant", &globex.0)
            .await
            .assert_status(403);
        // The value edited.
        app.get(good.replace("ok", "no"))
            .header("x-tenant", &acme.0)
            .await
            .assert_status(403);
        // Replayed on globex, with no tenant, and moved to the framework's route.
        app.get(good.clone())
            .header("x-tenant", &globex.0)
            .await
            .assert_status(403);
        let no_tenant = app.get(good.clone()).await;
        assert_ne!(no_tenant.status().as_u16(), 202);
        app.get(good.replace(tenant_workflows::RESUME_PATH, "/_workflow/resume"))
            .header("x-tenant", &acme.0)
            .await
            .assert_status(403);
        // A second `_tenant` appended.
        app.get(format!("{good}&_tenant={}", globex.0))
            .header("x-tenant", &globex.0)
            .await
            .assert_status(403);
        work(&app).await;
        assert_eq!(status(acme_run).await, "Waiting");
        assert_eq!(status(globex_run).await, "Waiting");

        // And as it was signed, on its own tenant, it works.
        app.get(good)
            .header("x-tenant", &acme.0)
            .await
            .assert_status(202);
        work(&app).await;
        assert_eq!(status(acme_run).await, "Completed");
        assert_eq!(status(globex_run).await, "Waiting");
    })
    .await;
}

fn boots_tenant_aware(app: &Application) -> bool {
    let config = app.config();
    let default = config.workflow.default.clone();
    let Some(StoreConfig::Custom(custom)) = config.workflow.stores.get(&default) else {
        return false;
    };
    custom.driver == tenant_workflows::DRIVER
        && laravel::config::DriverSettings::downcast::<WorkflowStoreSettings>(
            custom.settings.as_ref(),
            format_args!("workflow store `{default}`"),
        )
        .is_ok()
}

/// The application `build` makes, if it gets as far as booting. The framework panics in `create`
/// on a default that names no store, and the package errs in `boot`.
async fn boots(build: impl FnOnce() -> Application) -> Option<Application> {
    let app = std::panic::catch_unwind(std::panic::AssertUnwindSafe(build)).ok()?;
    let booted = {
        let boot = std::panic::AssertUnwindSafe(app.boot());
        futures_util::FutureExt::catch_unwind(boot).await
    };
    matches!(booted, Ok(Ok(()))).then_some(app)
}

type Reconfigure = fn(&mut laravel::config::Config);

#[laravel::test]
async fn holds_no_workflow_store_value_or_config_boots_an_unwrapped_default() {
    // WORKFLOW_STORE values: every one either boots wrapped or doesn't boot.
    for store in [
        "database", "memory", "tenancy", "Database", "MEMORY", "", "null",
    ] {
        for mode in [Mode::Database, Mode::SingleDatabase] {
            let booted = boots(move || {
                support::database_builder(&support::unreachable_url(), move |config| {
                    config.mode = mode;
                })
                .with_env("WORKFLOW_STORE", store)
                .create()
            })
            .await;
            eprintln!(
                "WORKFLOW_STORE={store:?} in {mode:?}: {}",
                if booted.is_some() {
                    "boots"
                } else {
                    "doesn't boot"
                }
            );
            if let Some(app) = booted {
                assert!(
                    boots_tenant_aware(&app),
                    "WORKFLOW_STORE={store} in {mode:?}"
                );
            }
        }
    }

    // The application's own config, after the provider's.
    let attempts: [(&str, Reconfigure); 5] = [
        ("the default set back", |config| {
            config.workflow.default = "database".into();
        }),
        ("the section replaced", |config| {
            config.workflow = laravel::config::workflow::Workflow::default();
        }),
        ("the tenancy store replaced by a database store", |config| {
            config
                .workflow
                .add_store("tenancy", laravel::config::workflow::DatabaseStore::new());
        }),
        ("a tenancy store wrapping itself", |config| {
            config.workflow.add_store(
                "tenancy",
                StoreConfig::custom(tenant_workflows::DRIVER)
                    .settings(WorkflowStoreSettings::wrapping("tenancy")),
            );
        }),
        ("a tenancy store wrapping the tenant template", |config| {
            config.workflow.add_store(
                "database",
                laravel::config::workflow::DatabaseStore::new().connection("tenant_template"),
            );
        }),
    ];
    for (what, reconfigure) in attempts {
        let booted = boots(move || {
            support::database_builder(&support::unreachable_url(), |_| {})
                .with_config(move |config, _env| reconfigure(config))
                .create()
        })
        .await;
        assert!(booted.is_none(), "booted with {what}");
    }
}
