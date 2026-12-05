//! Investigation, not a feature: how Laravel Rust workflows behave under this package today.
//!
//! Each test drives real runs with the framework's `database` workflow store and `database`
//! queue against a real server (`TENANCY_TEST_DATABASE_URL`, any driver), worked by
//! `queue:work`. The store, the queue tables and a `seen` table live in a per-test database,
//! `tenancy_test_q_wf_<test>_<pid>`. Each assertion pins down the behaviour as it is **now**;
//! a test named `finding_*` asserts behaviour that crosses tenants or loses the tenant, so it
//! flips when the behaviour is fixed. See WORKFLOWS-INVESTIGATION.md.

#![allow(clippy::unused_async, clippy::large_futures)]

mod support;

use laravel::Application;
use laravel::config::database::ConnectionConfig;
use laravel::config::{queue, workflow as workflow_config};
use laravel::model::model;
use laravel::queue::Queueable;
use laravel::routing::Router;
use laravel::testing::{MakesConsoleRequests, MakesHttpRequests};
use laravel::time::ToSpan as _;
use laravel::workflow::{self, Resumed, Run, RunId, Started};
use laravel_rust_tenancy::models::TenantModel;
use laravel_rust_tenancy::resolvers::find_with;
use laravel_rust_tenancy::{TenantKey, Tenants, tenancy, tenant_model};
use support::{
    PREFIX, Team, database_builder, database_url, process_key, url_or_unreachable, with_keys,
};

/// The connection that holds the queue, workflow and `seen` tables.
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

// ---------------------------------------------------------------------------------------------
// The application.

fn queue_key(test: &str) -> String {
    process_key(&format!("q_wf_{test}"))
}

fn wf_app(test: &'static str) -> Application {
    let url = url_or_unreachable();
    let queue_url = support::with_database_name(&url, &format!("{PREFIX}{}", queue_key(test)));

    database_builder(&url, |_| {})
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

            // The framework's `database` store, pinned as the boot check requires.
            config.workflow.default = "database".into();
            for store in config.workflow.stores.values_mut() {
                if let workflow_config::StoreConfig::Database(store) = store {
                    store.connection = Some(QUEUE_DB.into());
                }
            }
        })
        .with_services(|app| {
            app.instance(Tenants::new(find_with(|key: TenantKey| async move {
                Ok(Some(Team(key.into())))
            })));
        })
        .with_routing(|routing, _config| {
            routing.routes(|_: &mut Router| {});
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

async fn status(id: RunId) -> String {
    let run = workflow::find(id).await.unwrap().expect("the run");
    format!("{:?}", run.status())
}

async fn error_of(id: RunId) -> Option<String> {
    workflow::find(id)
        .await
        .unwrap()
        .and_then(|run| run.error().map(ToOwned::to_owned))
}

// ---------------------------------------------------------------------------------------------
// The workflows.

/// Records what it runs as before and after a sleep.
#[derive(Queueable)]
pub struct ScopeProbe {
    /// The tenant key, to tell rows apart.
    pub label: String,
}

#[workflow::workflow(name = "tenancy_tests.scope_probe")]
impl ScopeProbe {
    async fn handle(self, run: &Run) -> laravel::Result<()> {
        run.step(
            "before sleep",
            record(self.label.clone(), "1 before".into()),
        )
        .await?;
        run.sleep(1.seconds()).await?;
        run.step("after sleep", record(self.label.clone(), "2 after".into()))
            .await?;
        Ok(())
    }
}

/// Re-enters its tenant by hand inside a step, from the key in its input.
#[derive(Queueable)]
pub struct ReenterProbe {
    /// The tenant key.
    pub label: String,
}

#[workflow::workflow(name = "tenancy_tests.reenter_probe")]
impl ReenterProbe {
    async fn handle(self, run: &Run) -> laravel::Result<()> {
        run.sleep(1.seconds()).await?;
        let team = Team(self.label.clone());
        run.step("re-entered", async move {
            tenancy::run(&team, record(team.0.clone(), "3 re-entered".into())).await?
        })
        .await?;
        Ok(())
    }
}

/// Waits on `expenses.{id}.decision`, then records the decision.
#[derive(Queueable)]
pub struct Expense {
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
            record(self.label.clone(), format!("decided: {decision}")),
        )
        .await?;
        Ok(())
    }
}

/// Start `workflow` inside `team`'s scope.
async fn start_as<W>(team: &Team, start: impl Future<Output = laravel::Result<W>>) -> W {
    Box::pin(tenancy::run(team, start)).await.unwrap().unwrap()
}

// ---------------------------------------------------------------------------------------------
// 1. The tenant scope inside an advance.

const SCOPE: &str = "scope";

fn scope_app() -> Application {
    wf_app(SCOPE)
}

#[laravel::test(app = scope_app)]
async fn finding_an_advance_runs_without_the_tenant_scope_but_with_its_log_label(app: Application) {
    let Some(url) = database_url("finding_an_advance_runs_without_the_tenant_scope") else {
        return;
    };
    let keys = vec![queue_key(SCOPE), process_key("wf_scope_acme")];
    let central = support::url_database(&url);
    with_keys(&url, keys, |teams| async move {
        prepare().await;
        let acme = &teams[1];
        let id = start_as(acme, async {
            ScopeProbe {
                label: acme.0.clone(),
            }
            .start()
            .await
        })
        .await;
        let reentered = start_as(acme, async {
            ReenterProbe {
                label: acme.0.clone(),
            }
            .start()
            .await
        })
        .await;

        work_past_sleep(&app).await;
        assert_eq!(status(id).await, "Completed");
        assert_eq!(status(reentered).await, "Completed");

        let mut seen = seen().await;
        assert_eq!(seen.len(), 3, "{seen:#?}");
        // A step that wraps itself in `tenancy::run` gets the scope, the tenant's database and
        // for_tenant(): the workaround today, and what a tenant-aware advance would do for it.
        let by_hand = seen.pop().unwrap();
        assert_eq!(by_hand.phase, "3 re-entered");
        assert_eq!(by_hand.tenant.as_deref(), Some(acme.0.as_str()));
        assert_eq!(by_hand.database, database_of(&acme.0));
        assert_eq!(by_hand.for_tenant, "ok");
        for row in &seen {
            // No tenant scope, before or after the sleep: the step runs centrally...
            assert_eq!(row.tenant, None, "{row:?}");
            assert_eq!(row.database, central, "{row:?}");
            assert_ne!(row.database, database_of(&acme.0));
            // ...for_tenant() fails closed with NoTenant...
            assert!(row.for_tenant.contains("no tenant"), "{row:?}");
            // ...but the framework restored the context's `tenant` log label, so the logs say
            // acme while the queries ran on the central connection.
            assert_eq!(
                row.context_tenant.as_deref(),
                Some(acme.0.as_str()),
                "{row:?}"
            );
        }
        eprintln!("SCOPE {seen:#?}");
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// 2. Wait tokens across tenants.

const TOKENS: &str = "tokens";

fn tokens_app() -> Application {
    wf_app(TOKENS)
}

#[laravel::test(app = tokens_app)]
async fn finding_wait_tokens_are_shared_by_every_tenant(app: Application) {
    let Some(url) = database_url("finding_wait_tokens_are_shared_by_every_tenant") else {
        return;
    };
    let keys = vec![
        queue_key(TOKENS),
        process_key("wf_tok_acme"),
        process_key("wf_tok_globex"),
    ];
    with_keys(&url, keys, |teams| async move {
        prepare().await;
        let (acme, globex) = (&teams[1], &teams[2]);
        let token = "expenses.42.decision";

        // acme's run waits on expense 42's token.
        let acme_run = start_as(acme, async {
            Expense {
                label: acme.0.clone(),
                expense_id: 42,
            }
            .start()
            .await
        })
        .await;
        work(&app).await;
        assert_eq!(status(acme_run).await, "Waiting");

        // globex's own expense 42: its run fails, and the error names acme's run.
        let globex_first = start_as(globex, async {
            Expense {
                label: globex.0.clone(),
                expense_id: 42,
            }
            .start()
            .await
        })
        .await;
        work(&app).await;
        assert_eq!(status(globex_first).await, "Failed");
        let error = error_of(globex_first).await.unwrap();
        assert!(error.contains(&acme_run.to_string()), "{error}");
        eprintln!("TOKENS globex's run failed with: {error}");

        // globex can see acme's waiting run by token...
        let waiting = Box::pin(tenancy::run(globex, workflow::waiting_for(token)))
            .await
            .unwrap()
            .unwrap()
            .expect("acme's run, seen from globex");
        assert_eq!(waiting.id(), acme_run);

        // ...and a resume from globex's scope wakes acme's run.
        let resumed = Box::pin(tenancy::run(
            globex,
            workflow::resume(token, "from globex".to_owned()),
        ))
        .await
        .unwrap()
        .unwrap();
        assert_eq!(resumed, Resumed::Delivered);
        work(&app).await;
        assert_eq!(status(acme_run).await, "Completed");

        // The other way: globex's new run owns the token now, and acme's resume wakes it.
        let globex_run = start_as(globex, async {
            Expense {
                label: globex.0.clone(),
                expense_id: 42,
            }
            .start()
            .await
        })
        .await;
        work(&app).await;
        assert_eq!(status(globex_run).await, "Waiting");
        let resumed = Box::pin(tenancy::run(
            acme,
            workflow::resume(token, "from acme".to_owned()),
        ))
        .await
        .unwrap()
        .unwrap();
        assert_eq!(resumed, Resumed::Delivered);
        work(&app).await;
        assert_eq!(status(globex_run).await, "Completed");

        let seen = seen().await;
        let decided: Vec<_> = seen
            .iter()
            .map(|row| (row.label.as_str(), row.phase.as_str()))
            .collect();
        assert!(
            decided.contains(&(acme.0.as_str(), "decided: from globex")),
            "{seen:#?}"
        );
        assert!(
            decided.contains(&(globex.0.as_str(), "decided: from acme")),
            "{seen:#?}"
        );
        eprintln!("TOKENS {seen:#?}");
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// 2b. Resume and webhook URLs built in one tenant.

const URLS: &str = "urls";

fn urls_app() -> Application {
    wf_app(URLS)
}

#[laravel::test(app = urls_app)]
async fn finding_resume_and_webhook_urls_built_in_acme_resume_globex(app: Application) {
    let Some(url) = database_url("finding_resume_and_webhook_urls_built_in_acme_resume_globex")
    else {
        return;
    };
    let keys = vec![
        queue_key(URLS),
        process_key("wf_url_acme"),
        process_key("wf_url_globex"),
    ];
    with_keys(&url, keys, |teams| async move {
        prepare().await;
        let (acme, globex) = (&teams[1], &teams[2]);

        // acme builds the links for its own expenses 7 and 8.
        let (resume_link, webhook_link) = Box::pin(tenancy::run(acme, async {
            let resume =
                workflow::resume_url("expenses.7.decision", "approved by acme's link".to_owned())?
                    .expires(1.hours())
                    .to_string();
            let webhook = workflow::webhook_url("expenses.8.decision")?.to_string();
            Ok::<_, laravel::Error>((resume, webhook))
        }))
        .await
        .unwrap()
        .unwrap();
        eprintln!("URLS acme's links:\n  {resume_link}\n  {webhook_link}");

        // globex's runs for its own expenses 7 and 8.
        let globex_7 = start_as(globex, async {
            Expense {
                label: globex.0.clone(),
                expense_id: 7,
            }
            .start()
            .await
        })
        .await;
        let globex_8 = start_as(globex, async {
            Expense {
                label: globex.0.clone(),
                expense_id: 8,
            }
            .start()
            .await
        })
        .await;
        work(&app).await;

        let path = |link: &str| {
            let parsed = url::Url::parse(link).unwrap();
            format!("{}?{}", parsed.path(), parsed.query().unwrap_or_default())
        };
        let response = app.get(path(&resume_link)).await;
        eprintln!("URLS resume link answered {}", response.status());
        response.assert_status(202);
        let response = app
            .post(path(&webhook_link))
            .json(serde_json::json!("posted to acme's webhook"))
            .await;
        eprintln!("URLS webhook link answered {}", response.status());
        response.assert_status(202);
        work(&app).await;

        assert_eq!(status(globex_7).await, "Completed");
        assert_eq!(status(globex_8).await, "Completed");
        let seen = seen().await;
        let phases: Vec<_> = seen
            .iter()
            .map(|row| (row.label.as_str(), row.phase.as_str()))
            .collect();
        assert!(
            phases.contains(&(globex.0.as_str(), "decided: approved by acme's link")),
            "{seen:#?}"
        );
        assert!(
            phases.contains(&(globex.0.as_str(), "decided: posted to acme's webhook")),
            "{seen:#?}"
        );
        eprintln!("URLS {seen:#?}");
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// 3. Unique keys across tenants.

const UNIQUE: &str = "unique";

fn unique_app() -> Application {
    wf_app(UNIQUE)
}

#[laravel::test(app = unique_app)]
async fn finding_a_unique_key_returns_another_tenants_run(app: Application) {
    let Some(url) = database_url("finding_a_unique_key_returns_another_tenants_run") else {
        return;
    };
    let keys = vec![
        queue_key(UNIQUE),
        process_key("wf_uni_acme"),
        process_key("wf_uni_globex"),
    ];
    with_keys(&url, keys, |teams| async move {
        prepare().await;
        let (acme, globex) = (&teams[1], &teams[2]);

        let acme_started = start_as(acme, async {
            Expense {
                label: acme.0.clone(),
                expense_id: 42,
            }
            .start()
            .unique("expenses.42")
            .await
        })
        .await;
        let Started::New(acme_run) = acme_started else {
            panic!("acme's start wasn't new: {acme_started:?}");
        };
        let globex_started = start_as(globex, async {
            Expense {
                label: globex.0.clone(),
                expense_id: 42,
            }
            .start()
            .unique("expenses.42")
            .await
        })
        .await;
        eprintln!("UNIQUE acme {acme_started:?}, globex {globex_started:?}");
        assert_eq!(globex_started, Started::Existing(acme_run));
        work(&app).await;
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// 4. Finding and cancelling another tenant's run by ID.

const BY_ID: &str = "by_id";

fn by_id_app() -> Application {
    wf_app(BY_ID)
}

#[laravel::test(app = by_id_app)]
async fn finding_any_tenant_can_find_and_cancel_any_run_by_id(app: Application) {
    let Some(url) = database_url("finding_any_tenant_can_find_and_cancel_any_run_by_id") else {
        return;
    };
    let keys = vec![
        queue_key(BY_ID),
        process_key("wf_id_acme"),
        process_key("wf_id_globex"),
    ];
    with_keys(&url, keys, |teams| async move {
        prepare().await;
        let (acme, globex) = (&teams[1], &teams[2]);
        let acme_run = start_as(acme, async {
            Expense {
                label: acme.0.clone(),
                expense_id: 9,
            }
            .start()
            .attribute("customer", "acme's secret customer")
            .await
        })
        .await;
        work(&app).await;

        let (found, cancelled) = Box::pin(tenancy::run(globex, async {
            let found = workflow::find(acme_run).await?;
            let cancelled = workflow::cancel(acme_run).reason("globex did it").await?;
            Ok::<_, laravel::Error>((found, cancelled))
        }))
        .await
        .unwrap()
        .unwrap();
        let found = found.expect("globex reads acme's run");
        eprintln!(
            "BY_ID globex read {:?}, cancelled: {cancelled}",
            found.attributes()
        );
        assert_eq!(
            found.attributes().get("customer").map(String::as_str),
            Some("acme's secret customer")
        );
        assert!(cancelled);
        assert_eq!(status(acme_run).await, "Cancelled");
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// 5. Lifecycle: deprovision and maintenance.

const DEPROVISION: &str = "deprovision";

fn deprovision_app() -> Application {
    wf_app(DEPROVISION)
}

#[laravel::test(app = deprovision_app)]
async fn finding_a_deprovisioned_tenants_run_keeps_running(app: Application) {
    let Some(url) = database_url("finding_a_deprovisioned_tenants_run_keeps_running") else {
        return;
    };
    let keys = vec![queue_key(DEPROVISION), process_key("wf_dep_acme")];
    let central = support::url_database(&url);
    with_keys(&url, keys, |teams| async move {
        prepare().await;
        let acme = &teams[1];
        let id = start_as(acme, async {
            ScopeProbe {
                label: acme.0.clone(),
            }
            .start()
            .await
        })
        .await;
        work(&app).await;
        assert_eq!(status(id).await, "Waiting");

        Tenants::new(find_with(|key: TenantKey| async move {
            Ok(Some(Team(key.into())))
        }))
        .deprovision(acme)
        .await
        .unwrap();

        tokio::time::sleep(std::time::Duration::from_millis(1300)).await;
        work(&app).await;
        // The tenant's database is gone; its run woke, ran its step centrally, and completed.
        assert_eq!(status(id).await, "Completed");
        let seen = seen().await;
        assert_eq!(seen.len(), 2, "{seen:#?}");
        assert_eq!(seen[1].database, central);
        eprintln!("DEPROVISION {seen:#?}");
    })
    .await;
}

const MAINTENANCE: &str = "maintenance";

fn maintenance_app() -> Application {
    wf_app(MAINTENANCE)
}

#[laravel::test(app = maintenance_app)]
async fn finding_a_tenant_in_maintenance_keeps_advancing_its_runs(app: Application) {
    let Some(url) = database_url("finding_a_tenant_in_maintenance_keeps_advancing_its_runs") else {
        return;
    };
    let keys = vec![queue_key(MAINTENANCE), process_key("wf_mnt_acme")];
    with_keys(&url, keys, |teams| async move {
        prepare().await;
        let acme = &teams[1];
        app.command(&format!("tenants:down --tenant={}", acme.0))
            .await
            .assert_successful();

        let id = start_as(acme, async {
            ScopeProbe {
                label: acme.0.clone(),
            }
            .start()
            .await
        })
        .await;
        work_past_sleep(&app).await;
        // A `TenantAware` job is released while its tenant is down (tests/maintenance.rs). A
        // workflow advance ran both steps.
        assert_eq!(status(id).await, "Completed");
        assert_eq!(seen().await.len(), 2);

        app.command(&format!("tenants:up --tenant={}", acme.0))
            .await
            .assert_successful();
    })
    .await;
}
