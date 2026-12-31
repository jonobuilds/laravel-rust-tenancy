//! Rolling tenant migrations: `tenants:migrate --rolling`.
//!
//! A rollout runs tenant migrations as one durable [workflow](crate::workflows) run instead of
//! one long loop in a console process:
//!
//! 1. **A canary batch** first: one tenant by default, `--canary=COUNT` tenants, or the tenants
//!    `--canary-tenant=KEY` names. If any canary fails, the rollout stops before it touches
//!    anyone else.
//! 2. **Then the rest in batches** of `--batch=COUNT` (default 10), waiting `--batch-pause=SECONDS`
//!    (default 0) between batches. A batch's tenants migrate at the same time.
//!
//! Each tenant migrates exactly as plain `tenants:migrate` migrates it: through the provisioning
//! code path, on the tenant's server, inside its own scope, under the migration lock, with the
//! same checks, and the same handling of tenants in maintenance. Pending databases aren't tenants,
//! so a rollout doesn't see them. A tenant that fails is recorded with its error and the rollout
//! carries on; `--retry-failed` starts a rollout of only the latest rollout's failed tenants.
//!
//! # Durable
//!
//! Each tenant is one step of the run, recorded when it finishes. A worker that crashes, or a
//! deploy that stops it, leaves the run to the next worker once its lease ends (60 seconds;
//! `workflow:recover` wakes it), and the run carries on from the first tenant that hadn't
//! finished. A tenant that was migrating when the worker stopped is migrated again: migrations
//! that ran are skipped, and the migration lock keeps two workers off one tenant.
//!
//! # Control
//!
//! Before each batch the run reads its control inbox: `--pause`, `--resume` and `--cancel` send it
//! a message. A pause or a cancel takes effect before the next batch, never in the middle of a
//! tenant's migration. A paused run holds no worker. Only one rollout runs at a time: the run is
//! started with a unique key, and a second `--rolling` or `--retry-failed` is refused while one is
//! unfinished.
//!
//! # Scope
//!
//! A rollout is central code: the command starts it, finds it and sends it messages inside
//! [`tenancy::central`], through the application's tenant-aware workflow store, so its run, its
//! unique key and its tokens are in the central segment. Tenant code can't see or resume it.

use std::collections::HashSet;
use std::future::IntoFuture as _;
use std::num::NonZeroUsize;
use std::time::Duration;

use laravel::console::{Console, clap};
use laravel::queue::Queueable;
use laravel::workflow::store::{Entry, EntryStatus, Kind, RunRecord};
use laravel::workflow::{Inbox, Resumed, Run, RunId, Started, Status, workflow};
use laravel_workflow::context::Internals as _;
use serde::{Deserialize, Serialize};

use crate::selection::{Selection, Targets};
use crate::{TenancyError, TenantKey, Tenants, tenancy};

/// The workflow name a rollout's runs are saved under.
pub const WORKFLOW: &str = "tenancy.migrate.rolling";

/// The unique key that keeps a second rollout from starting while one is unfinished.
const UNIQUE: &str = "tenancy.migrate.rolling";

/// Each step that migrates a tenant is named this, followed by the tenant's key.
const STEP_PREFIX: &str = "migrate ";

/// Run attributes, shown by `workflow:show` and read by `--status`.
const ATTR_KIND: &str = "rollout.kind";
const ATTR_TOTAL: &str = "rollout.tenants";
const ATTR_CANARY: &str = "rollout.canary";
const ATTR_BATCH: &str = "rollout.batch_size";
const ATTR_PAUSE: &str = "rollout.batch_pause";
const ATTR_SEGMENTS: &str = "rollout.control_tokens";
const ATTR_STATE: &str = "rollout.state";
const ATTR_RETRY_OF: &str = "rollout.retry_of";

/// The batch checkpoints read from one control inbox before the run moves to the next one. The
/// framework lets a run read one inbox 1,000 times; the rest is room for control messages.
const CHECKS_PER_TOKEN: usize = 400;

/// The control inbox token for checkpoints `segment * CHECKS_PER_TOKEN ..`. Tokens are fixed:
/// only one rollout is unfinished at a time, and a run gives its tokens up when it finishes.
fn control_token(segment: usize) -> String {
    format!("{WORKFLOW}.control.{segment}")
}

/// What a control message asks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Pause,
    Resume,
    Cancel,
}

impl Action {
    const fn verb(self) -> &'static str {
        match self {
            Self::Pause => "pause",
            Self::Resume => "resume",
            Self::Cancel => "cancel",
        }
    }
}

/// A control message. Each is sent to every control token the run may still read, so `id` lets
/// the run apply it once.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Message {
    id: String,
    action: Action,
}

/// How a rollout ended: the run's output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Ending {
    /// Every planned tenant was tried.
    Completed,
    /// A canary failed, so no other tenant was touched.
    CanaryFailed,
    /// `--cancel` stopped it before a batch.
    Cancelled,
}

/// A rollout's run: the plan it was started with.
#[derive(Debug, Queueable)]
pub(crate) struct RollingMigration {
    /// The canary tenants' keys.
    pub(crate) canary: Vec<String>,
    /// Every other tenant's key, in the order they're migrated.
    pub(crate) rest: Vec<String>,
    /// How many tenants a batch holds.
    pub(crate) batch_size: usize,
    /// Seconds to wait between batches.
    pub(crate) batch_pause: u64,
    /// How many control tokens the run claimed when it started.
    pub(crate) control_tokens: usize,
    /// In a retry: failed tenants left out because a migration is partially applied, each with
    /// the migration's name. The run records each as failed, needing repair, without touching it.
    pub(crate) repair: Vec<(String, String)>,
}

#[workflow(name = "tenancy.migrate.rolling")]
impl RollingMigration {
    async fn handle(self, run: &Run) -> laravel::Result<Ending> {
        let mut control = Control::new(run);
        record_needing_repair(run, &self.repair).await;
        let size = self.batch_size.max(1);
        let batches = self.rest.chunks(size).count();
        let mut first = true;
        if !self.canary.is_empty() {
            if control.checkpoint(Duration::ZERO).await? == Flow::Stop {
                run.set_attribute(ATTR_STATE, "cancelled");
                return Ok(Ending::Cancelled);
            }
            run.set_attribute(ATTR_STATE, "canary");
            if migrate_batch(run, &self.canary).await > 0 {
                run.set_attribute(ATTR_STATE, "stopped: a canary failed");
                return Ok(Ending::CanaryFailed);
            }
            first = false;
        }
        for (index, batch) in self.rest.chunks(size).enumerate() {
            let pause = if first {
                Duration::ZERO
            } else {
                Duration::from_secs(self.batch_pause)
            };
            first = false;
            if control.checkpoint(pause).await? == Flow::Stop {
                run.set_attribute(ATTR_STATE, "cancelled");
                return Ok(Ending::Cancelled);
            }
            run.set_attribute(ATTR_STATE, format!("batch {} of {batches}", index + 1));
            migrate_batch(run, batch).await;
        }
        run.set_attribute(ATTR_STATE, "completed");
        Ok(Ending::Completed)
    }
}

/// Record each tenant that needs repair as a failed step, so `--status` lists it and the next
/// `--retry-failed` checks it again. Nothing reaches the tenant.
async fn record_needing_repair(run: &Run, repair: &[(String, String)]) {
    let steps = repair.iter().map(|(key, migration)| {
        let error = format!(
            "needs repair, not retried: tenant migration `{migration}` is partially applied; see {REPAIR_STEPS}"
        );
        run.step(format!("{STEP_PREFIX}{key}"), async move {
            Err::<String, _>(laravel::workflow::fatal(laravel::Error::msg(error)))
        })
        .tries(1)
        .into_future()
    });
    futures_util::future::join_all(steps).await;
}

/// Migrate a batch's tenants at the same time, one step each, and count those that failed.
async fn migrate_batch(run: &Run, keys: &[String]) -> usize {
    let steps = keys.iter().map(|key| {
        run.step(format!("{STEP_PREFIX}{key}"), migrate_one(key.clone()))
            .tries(1)
            .into_future()
    });
    futures_util::future::join_all(steps)
        .await
        .iter()
        .filter(|result| result.is_err())
        .count()
}

/// One tenant's step: what plain `tenants:migrate` does for it. Fails the step, with the error,
/// for a tenant that fails; a step's failure is recorded and the rollout carries on.
async fn migrate_one(key: String) -> laravel::Result<String> {
    let migrated = async {
        let tenants = laravel::resolve::<Tenants>().await?;
        let key = TenantKey::parse(&key)?;
        let Some(tenant) = tenants.find(&key).await? else {
            return Ok("skipped: the tenant no longer exists".to_owned());
        };
        Box::pin(crate::commands::migrate(&tenant, &tenants)).await
    };
    migrated.await.map_err(laravel::workflow::fatal)
}

/// Whether the run goes on after a checkpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flow {
    Go,
    Stop,
}

/// The run's side of pause, resume and cancel. Everything here is decided by what the run reads
/// from its inboxes, so a replay comes to the same state.
struct Control<'r> {
    run: &'r Run,
    inbox: Inbox<'r, Message>,
    segment: usize,
    checks: usize,
    seen: HashSet<String>,
    paused: bool,
}

impl<'r> Control<'r> {
    fn new(run: &'r Run) -> Self {
        Self {
            run,
            inbox: run.inbox_for(control_token(0)),
            segment: 0,
            checks: 0,
            seen: HashSet::new(),
            paused: false,
        }
    }

    /// Before a batch: wait up to `pause` for control messages, apply them, and stay here while
    /// paused.
    async fn checkpoint(&mut self, pause: Duration) -> laravel::Result<Flow> {
        if self.checks == CHECKS_PER_TOKEN {
            self.segment += 1;
            self.checks = 0;
            self.inbox = self.run.inbox_for(control_token(self.segment));
        }
        self.checks += 1;
        let mut wait = pause;
        loop {
            let message = if self.paused {
                Some(self.inbox.next().await?)
            } else {
                self.inbox.next().timeout(wait).await?
            };
            // Drain what else has arrived without waiting again.
            wait = Duration::ZERO;
            let Some(message) = message else {
                return Ok(Flow::Go);
            };
            if !self.seen.insert(message.id) {
                continue;
            }
            match message.action {
                Action::Pause => {
                    self.paused = true;
                    self.run.set_attribute(ATTR_STATE, "paused");
                }
                Action::Resume => self.paused = false,
                Action::Cancel => return Ok(Flow::Stop),
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The command's side

/// The options `tenants:migrate` takes for rolling migrations.
#[derive(Debug, Default, clap::Args)]
#[allow(clippy::struct_excessive_bools)]
pub struct RollingOptions {
    /// Start a rolling migration: a canary batch, then the rest in batches, run by a queue worker.
    #[arg(long)]
    rolling: bool,
    /// With --rolling: how many tenants the canary batch holds (default 1; 0 for none).
    #[arg(long, value_name = "COUNT")]
    canary: Option<usize>,
    /// With --rolling: a canary tenant, by key, instead of the first tenants. Repeat it for more.
    #[arg(long = "canary-tenant", value_name = "KEY")]
    canary_tenants: Vec<String>,
    /// With --rolling or --retry-failed: how many tenants each batch holds (default 10).
    #[arg(long, value_name = "COUNT")]
    batch: Option<NonZeroUsize>,
    /// With --rolling or --retry-failed: seconds to wait between batches (default 0).
    #[arg(long = "batch-pause", value_name = "SECONDS")]
    batch_pause: Option<u64>,
    /// Show the latest rolling migration's progress.
    #[arg(long)]
    status: bool,
    /// With --status: print JSON.
    #[arg(long)]
    json: bool,
    /// Pause the running rolling migration before its next batch.
    #[arg(long)]
    pause: bool,
    /// Resume a paused rolling migration.
    #[arg(long)]
    resume: bool,
    /// Cancel the running rolling migration before its next batch.
    #[arg(long)]
    cancel: bool,
    /// Start a rolling migration of only the latest rolling migration's failed tenants.
    #[arg(long = "retry-failed")]
    retry_failed: bool,
}

impl RollingOptions {
    /// Whether any rolling option was given: plain `tenants:migrate` runs only without them.
    pub(crate) fn any(&self) -> bool {
        self.rolling
            || self.status
            || self.pause
            || self.resume
            || self.cancel
            || self.retry_failed
            || self.json
            || self.canary.is_some()
            || !self.canary_tenants.is_empty()
            || self.batch.is_some()
            || self.batch_pause.is_some()
    }

    /// Check the options go together, and run the one asked for.
    pub(crate) async fn handle(
        self,
        selection: &Selection,
        concurrency: bool,
        tenants: &Tenants,
        console: &mut Console,
    ) -> laravel::Result<u8> {
        let actions = [
            ("--rolling", self.rolling),
            ("--status", self.status),
            ("--pause", self.pause),
            ("--resume", self.resume),
            ("--cancel", self.cancel),
            ("--retry-failed", self.retry_failed),
        ];
        let chosen: Vec<&str> = actions
            .iter()
            .filter(|(_, on)| *on)
            .map(|(name, _)| *name)
            .collect();
        let refuse = |message: String| Err(laravel::Error::msg(message));
        match chosen.as_slice() {
            [] => {
                return refuse(
                    "the canary, batch and --json options need --rolling, --retry-failed or \
                     --status"
                        .to_owned(),
                );
            }
            [_] => {}
            many => return refuse(format!("choose one of {}", many.join(", "))),
        }
        if concurrency {
            return refuse(format!(
                "--concurrency doesn't go with {}: a rolling migration has --batch",
                chosen[0]
            ));
        }
        if selection.skips() && !self.rolling {
            return refuse(format!("--skip-tenant doesn't go with {}", chosen[0]));
        }
        if selection.picks() {
            return refuse(format!(
                "--tenant doesn't go with {}: a rolling migration covers every tenant",
                chosen[0]
            ));
        }
        if !self.rolling && (self.canary.is_some() || !self.canary_tenants.is_empty()) {
            return refuse("--canary and --canary-tenant need --rolling".to_owned());
        }
        if !(self.rolling || self.retry_failed)
            && (self.batch.is_some() || self.batch_pause.is_some())
        {
            return refuse("--batch and --batch-pause need --rolling or --retry-failed".to_owned());
        }
        if self.json && !self.status {
            return refuse("--json needs --status".to_owned());
        }
        if self.canary.is_some() && !self.canary_tenants.is_empty() {
            return refuse("give --canary or --canary-tenant, not both".to_owned());
        }
        crate::provisioning::require_database_mode("tenants:migrate")?;

        if self.status {
            return Box::pin(tenancy::central(status(console, self.json))).await;
        }
        if self.pause || self.resume || self.cancel {
            let action = if self.pause {
                Action::Pause
            } else if self.resume {
                Action::Resume
            } else {
                Action::Cancel
            };
            return Box::pin(tenancy::central(send(console, action))).await;
        }
        // Fail early, before planning anything, when there's nothing to run.
        crate::commands::tenant_migrations().await?;
        let mut needs_repair = false;
        let plan = if self.retry_failed {
            match Box::pin(retry_plan(tenants, console)).await? {
                Ok((plan, skipped)) => {
                    needs_repair = skipped;
                    plan
                }
                Err(code) => return Ok(code),
            }
        } else {
            self.plan(tenants, selection).await?
        };
        let started = Box::pin(tenancy::central(start(
            console,
            plan,
            self.batch.map_or(10, NonZeroUsize::get),
            self.batch_pause.unwrap_or(0),
        )))
        .await?;
        // The retry started, but tenants were left out: say so in the exit code.
        Ok(if needs_repair {
            started.max(1)
        } else {
            started
        })
    }

    /// Every tenant but those skipped, in the finder's order, with the canary first.
    async fn plan(&self, tenants: &Tenants, selection: &Selection) -> laravel::Result<Plan> {
        let mut keys = Vec::new();
        let mut walk = Targets::new(tenants, selection).await?;
        while let Some(chunk) = walk.next_chunk().await? {
            keys.extend(chunk.iter().map(|tenant| tenant.key().to_string()));
        }
        let canary: Vec<String> = if self.canary_tenants.is_empty() {
            keys.iter()
                .take(self.canary.unwrap_or(1))
                .cloned()
                .collect()
        } else {
            let mut named = Vec::new();
            for key in &self.canary_tenants {
                let key = TenantKey::parse(key)?.to_string();
                if !keys.contains(&key) {
                    return Err(TenancyError::TenantNotFound
                        .into_error()
                        .context(format!("the canary tenant `{key}`")));
                }
                if !named.contains(&key) {
                    named.push(key);
                }
            }
            named
        };
        let rest = keys
            .into_iter()
            .filter(|key| !canary.contains(key))
            .collect();
        Ok(Plan {
            canary,
            rest,
            retry_of: None,
            repair: Vec::new(),
        })
    }
}

/// The latest rollout's failed tenants to retry, and whether any were left out because they need
/// repair; or the exit code when nothing is retried.
async fn retry_plan(
    tenants: &Tenants,
    console: &mut Console,
) -> laravel::Result<Result<(Plan, bool), u8>> {
    let (keys, of) = match Box::pin(tenancy::central(failed_of_latest())).await? {
        Retry::Nothing(why) => {
            console.info(why);
            return Ok(Err(0));
        }
        Retry::Busy(why) => {
            console.error(why);
            return Ok(Err(1));
        }
        Retry::Plan { keys, of } => (keys, of),
    };
    let (keys, repair) = Box::pin(needing_repair(tenants, keys)).await?;
    for (key, migration) in &repair {
        console.error(format!(
            "{key}: skipped, needs repair: tenant migration `{migration}` is partially applied. \
             Repair it by hand, then delete its row from the tenant's `tenant_migrations`: \
             {REPAIR_STEPS}"
        ));
    }
    if keys.is_empty() {
        console.error(format!(
            "Nothing retried: every failed tenant of {of} needs repair first."
        ));
        return Ok(Err(1));
    }
    let skipped = !repair.is_empty();
    let plan = Plan {
        canary: Vec::new(),
        rest: keys,
        retry_of: Some(of),
        repair,
    };
    Ok(Ok((plan, skipped)))
}

/// Where the docs say how to repair a partially applied migration.
const REPAIR_STEPS: &str = "https://jonobuilds.github.io/laravel-rust-tenancy/database/mysql#migrations-mysql-can-t-roll-back-schema-changes";

/// Split failed tenants into those to retry and those with a partially applied migration, which a
/// retry would only fail on again, each with the migration's name. Only MySQL leaves migrations
/// partially applied, so elsewhere every tenant is retried. A tenant that can't be checked is
/// retried: the migrator refuses a partially applied migration anyway.
async fn needing_repair(
    tenants: &Tenants,
    keys: Vec<String>,
) -> laravel::Result<(Vec<String>, Vec<(String, String)>)> {
    let mysql = crate::config::with_config(|config| {
        crate::driver::tenant_driver(config).map(|driver| driver == laravel::db::Driver::MySql)
    })??;
    if !mysql {
        return Ok((keys, Vec::new()));
    }
    let migrations = crate::commands::tenant_migrations().await?;
    let (mut retry, mut repair) = (Vec::new(), Vec::new());
    for key in keys {
        let Some(tenant) = tenants.find(&TenantKey::parse(&key)?).await? else {
            retry.push(key);
            continue;
        };
        let found = std::sync::Arc::new(std::sync::Mutex::new(None));
        let (noted, migrations) = (
            std::sync::Arc::clone(&found),
            std::sync::Arc::clone(&migrations),
        );
        let checked = Box::pin(crate::servers::scoped(
            tenant.database_server(),
            tenant.run_provisioning(async move {
                let statuses = migrations
                    .status(&laravel::db::default_connection()?)
                    .await?;
                *noted
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = statuses
                    .into_iter()
                    .find(|status| status.partially_applied)
                    .map(|status| status.name);
                Ok(())
            }),
        ))
        .await;
        let partial = *found
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match (checked, partial) {
            (Ok(Ok(())), Some(migration)) => repair.push((key, migration.to_owned())),
            _ => retry.push(key),
        }
    }
    Ok((retry, repair))
}

/// The tenants a rollout migrates.
struct Plan {
    canary: Vec<String>,
    rest: Vec<String>,
    retry_of: Option<RunId>,
    /// Failed tenants a retry leaves out, needing repair: see [`RollingMigration::repair`].
    repair: Vec<(String, String)>,
}

async fn start(
    console: &mut Console,
    plan: Plan,
    batch_size: usize,
    batch_pause: u64,
) -> laravel::Result<u8> {
    let total = plan.canary.len() + plan.rest.len() + plan.repair.len();
    let retried = plan.rest.len();
    if total == 0 {
        console.info("No tenants to migrate.");
        return Ok(0);
    }
    let batches = plan.rest.len().div_ceil(batch_size);
    let checkpoints = batches + usize::from(!plan.canary.is_empty());
    let control_tokens = checkpoints.div_ceil(CHECKS_PER_TOKEN).max(1);
    let canary = plan.canary.len();
    let kind = if plan.retry_of.is_some() {
        "retry"
    } else {
        "rollout"
    };
    let mut start = RollingMigration {
        canary: plan.canary,
        rest: plan.rest,
        batch_size,
        batch_pause,
        control_tokens,
        repair: plan.repair,
    }
    .start()
    .attribute(ATTR_KIND, kind)
    .attribute(ATTR_TOTAL, total.to_string())
    .attribute(ATTR_CANARY, canary.to_string())
    .attribute(ATTR_BATCH, batch_size.to_string())
    .attribute(ATTR_PAUSE, batch_pause.to_string())
    .attribute(ATTR_SEGMENTS, control_tokens.to_string())
    .attribute(ATTR_STATE, "waiting for a worker");
    if let Some(of) = plan.retry_of {
        start = start.attribute(ATTR_RETRY_OF, of.to_string());
    }
    for segment in 0..control_tokens {
        start = start.claim(control_token(segment));
    }
    match start.unique(UNIQUE).await? {
        Started::New(id) => {
            let what = if kind == "retry" {
                format!("Started retrying {retried} failed tenants")
            } else if canary > 0 {
                format!(
                    "Started a rolling migration of {total} tenants: {canary} canary, then {batches} batches of up to {batch_size}"
                )
            } else {
                format!(
                    "Started a rolling migration of {total} tenants in {batches} batches of up to {batch_size}"
                )
            };
            console.success(format!("{what} (run {id})."));
            console.info(
                "A queue worker runs it. Follow it with `tenants:migrate --status`; pause, resume \
                 or cancel it with --pause, --resume or --cancel.",
            );
            Ok(0)
        }
        Started::Existing(id) => {
            console.error(format!(
                "A rolling migration is already running (run {id}): only one runs at a time. See \
                 `tenants:migrate --status`."
            ));
            Ok(1)
        }
        _ => Err(laravel::Error::msg(
            "the rolling migration's start returned an outcome this package doesn't know",
        )),
    }
}

/// The workflow store, the application's default: the tenant-aware one.
fn store() -> laravel::Result<std::sync::Arc<dyn laravel_workflow::workflow::ErasedStore>> {
    let context = laravel::context::Context::current()
        .ok_or_else(|| laravel::Error::msg("rolling migrations need an application context"))?;
    laravel_workflow::workflow::Manager::of(context.services()).store()
}

/// The latest rollout's run, and its entries.
async fn latest() -> laravel::Result<Option<(RunRecord, Vec<Entry>)>> {
    let Some(run) = crate::workflows::latest_central_runs(WORKFLOW, 1)
        .await?
        .into_iter()
        .next()
    else {
        return Ok(None);
    };
    let entries = store()?.entries(run.id).await?;
    Ok(Some((run, entries)))
}

/// A rollout's progress, as `--status` shows it.
#[derive(Debug, Serialize)]
struct Progress {
    run: String,
    kind: String,
    retry_of: Option<String>,
    status: Status,
    state: String,
    tenants: usize,
    canary: usize,
    batch_size: usize,
    batch_pause: u64,
    done: usize,
    failed: usize,
    remaining: usize,
    failures: Vec<Failure>,
    started_at: String,
    finished_at: Option<String>,
    error: Option<String>,
}

#[derive(Debug, Serialize)]
struct Failure {
    tenant: String,
    error: String,
}

fn attribute<T: std::str::FromStr + Default>(run: &RunRecord, name: &str) -> T {
    run.attributes
        .get(name)
        .and_then(|value| value.parse().ok())
        .unwrap_or_default()
}

fn progress(run: &RunRecord, entries: &[Entry]) -> Progress {
    let steps = entries
        .iter()
        .filter(|entry| entry.kind == Kind::Step && entry.name.starts_with(STEP_PREFIX));
    let mut done = 0;
    let mut failures = Vec::new();
    for step in steps {
        match step.status {
            EntryStatus::Completed => done += 1,
            EntryStatus::Failed => failures.push(Failure {
                tenant: step.name[STEP_PREFIX.len()..].to_owned(),
                error: step.error.clone().unwrap_or_default(),
            }),
            _ => {}
        }
    }
    let tenants: usize = attribute(run, ATTR_TOTAL);
    let ending = run
        .output
        .as_deref()
        .and_then(|output| serde_json::from_str::<Ending>(output).ok());
    let state = match run.status {
        Status::Pending => "waiting for a worker".to_owned(),
        Status::Running => match run.attributes.get(ATTR_STATE).map(String::as_str) {
            Some("paused") => "resuming".to_owned(),
            Some(state) if state.starts_with("batch") || state == "canary" => {
                format!("running ({state})")
            }
            _ => "running".to_owned(),
        },
        Status::Waiting => match run.attributes.get(ATTR_STATE).map(String::as_str) {
            Some("paused") => "paused".to_owned(),
            _ => "waiting between batches".to_owned(),
        },
        Status::Completed => match ending {
            Some(Ending::CanaryFailed) => "stopped: a canary failed".to_owned(),
            Some(Ending::Cancelled) => "cancelled".to_owned(),
            _ => "completed".to_owned(),
        },
        Status::Failed => "failed".to_owned(),
        Status::Cancelled => "cancelled by workflow:cancel".to_owned(),
        _ => run.status.as_str().to_owned(),
    };
    Progress {
        run: run.id.to_string(),
        kind: run
            .attributes
            .get(ATTR_KIND)
            .cloned()
            .unwrap_or_else(|| "rollout".to_owned()),
        retry_of: run.attributes.get(ATTR_RETRY_OF).cloned(),
        status: run.status,
        state,
        tenants,
        canary: attribute(run, ATTR_CANARY),
        batch_size: attribute(run, ATTR_BATCH),
        batch_pause: attribute(run, ATTR_PAUSE),
        done,
        failed: failures.len(),
        remaining: tenants.saturating_sub(done + failures.len()),
        failures,
        started_at: run.created_at.to_string(),
        finished_at: run.finished_at.map(|at| at.to_string()),
        error: (run.status == Status::Failed || run.status == Status::Cancelled)
            .then(|| run.error.clone())
            .flatten(),
    }
}

async fn status(console: &mut Console, json: bool) -> laravel::Result<u8> {
    let Some((run, entries)) = latest().await? else {
        if json {
            console.line("null");
        } else {
            console.info("No rolling migration has run.");
        }
        return Ok(0);
    };
    let progress = progress(&run, &entries);
    if json {
        console.line(serde_json::to_string_pretty(&progress)?);
        return Ok(0);
    }
    let what = if progress.kind == "retry" {
        "Retry of failed tenants"
    } else {
        "Rolling migration"
    };
    console.info(format!("{what} {}: {}", progress.run, progress.state));
    if let Some(of) = &progress.retry_of {
        console.line(format!("Retrying the failed tenants of {of}."));
    }
    console.line(format!(
        "{} tenants: {} done, {} failed, {} remaining.",
        progress.tenants, progress.done, progress.failed, progress.remaining
    ));
    console.line(format!(
        "Canary {}, batches of {}, {} seconds between batches. Started {}{}.",
        progress.canary,
        progress.batch_size,
        progress.batch_pause,
        progress.started_at,
        progress
            .finished_at
            .as_ref()
            .map_or_else(String::new, |at| format!(", finished {at}"))
    ));
    if let Some(error) = &progress.error {
        console.error(format!("The run ended: {error}"));
    }
    if !progress.failures.is_empty() {
        console.table(
            ["Tenant", "Error"],
            progress
                .failures
                .iter()
                .map(|failure| [failure.tenant.clone(), failure.error.clone()])
                .collect::<Vec<_>>(),
        );
        if progress.state == "stopped: a canary failed" {
            console.line(
                "No other tenant was touched. Fix the cause, then start again with \
                 `tenants:migrate --rolling`.",
            );
        } else if run.status.has_ended() {
            console.line("`tenants:migrate --retry-failed` reruns them.");
        } else {
            console.line("Once it finishes, `tenants:migrate --retry-failed` reruns them.");
        }
    }
    Ok(0)
}

/// Send `action` to the unfinished rollout.
async fn send(console: &mut Console, action: Action) -> laravel::Result<u8> {
    let Some((run, entries)) = latest().await?.filter(|(run, _)| !run.status.has_ended()) else {
        console.error(format!(
            "No rolling migration is running, so there's nothing to {}.",
            action.verb()
        ));
        return Ok(1);
    };
    let paused = run.status == Status::Waiting
        && run.attributes.get(ATTR_STATE).map(String::as_str) == Some("paused");
    if action == Action::Pause && paused {
        console.info(format!(
            "The rolling migration {} is already paused.",
            run.id
        ));
        return Ok(0);
    }
    let segments: usize = attribute::<usize>(&run, ATTR_SEGMENTS).max(1);
    // The run has read from these tokens; it can't go back to an earlier one.
    let reached = (0..segments)
        .rev()
        .find(|segment| {
            let reads = format!("{} #", control_token(*segment));
            entries
                .iter()
                .any(|entry| entry.kind == Kind::Inbox && entry.name.starts_with(&reads))
        })
        .unwrap_or(0);
    let message = Message {
        id: laravel::str::uuid7().to_string(),
        action,
    };
    let mut delivered = false;
    for segment in reached..segments {
        let resumed = laravel::workflow::resume(control_token(segment), message.clone()).await?;
        delivered |= resumed != Resumed::NotFound;
    }
    if !delivered {
        console.error(format!(
            "The rolling migration {} took no message: it may have just finished. See \
             `tenants:migrate --status`.",
            run.id
        ));
        return Ok(1);
    }
    match action {
        Action::Pause => console.success(format!(
            "The rolling migration {} pauses before its next batch. Resume it with `tenants:migrate --resume`.",
            run.id
        )),
        Action::Resume => console.success(format!("Resumed the rolling migration {}.", run.id)),
        Action::Cancel => console.success(format!(
            "The rolling migration {} stops before its next batch.",
            run.id
        )),
    }
    Ok(0)
}

enum Retry {
    Nothing(String),
    Busy(String),
    Plan { keys: Vec<String>, of: RunId },
}

/// The latest rollout's failed tenants.
async fn failed_of_latest() -> laravel::Result<Retry> {
    let Some((run, entries)) = latest().await? else {
        return Ok(Retry::Nothing(
            "No rolling migration has run: nothing to retry.".to_owned(),
        ));
    };
    if !run.status.has_ended() {
        return Ok(Retry::Busy(format!(
            "The rolling migration {} is still running: retry its failed tenants once it finishes.",
            run.id
        )));
    }
    let keys: Vec<String> = progress(&run, &entries)
        .failures
        .into_iter()
        .map(|failure| failure.tenant)
        .collect();
    if keys.is_empty() {
        return Ok(Retry::Nothing(format!(
            "The rolling migration {} has no failed tenants: nothing to retry.",
            run.id
        )));
    }
    Ok(Retry::Plan { keys, of: run.id })
}
