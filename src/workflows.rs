//! Tenant-aware [workflows](https://laravel.com/rust/docs/workflows).
//!
//! The framework keeps every workflow run in one store and knows nothing about tenants: on its
//! own, every tenant shares one set of wait tokens and unique keys, a resume from one tenant can
//! reach another's run, and `workflow::find` and `workflow::cancel` act on any run. This module
//! makes the store tenant-aware, and gives tenant workflows a way to run their steps as their
//! tenant.
//!
//! # The store
//!
//! [`TenantWorkflowStore`] (driver [`DRIVER`], `tenancy`) wraps the framework's `database` or
//! `memory` store, named by [`WorkflowStoreSettings::wraps`]. It segments runs by the scope that
//! starts them, as the [tenant cache store](crate::cache::TenantStore) segments keys:
//!
//! - **Tokens and unique keys** are stored under `tenant:{key}:` inside a tenant scope and under
//!   `central:` outside one. acme's `expenses.42.decision` and globex's are different tokens, and
//!   a resume reaches only its own scope's runs. Tenant keys can't contain `:`, so no token of one
//!   segment can name another's.
//! - **Each run records its segment** in its own row, as a hidden context value written in the
//!   same statement that creates the run, where no attribute can reach it. It's also written to
//!   the reserved attribute [`SEGMENT_ATTRIBUTE`], and a tenant's run to `tenant` (so
//!   `workflow:list --attribute tenant=acme` works). An attribute named either of those in any
//!   letter case ([`TenancyError::ReservedWorkflowAttribute`]), or longer than the attributes
//!   table's 255 characters ([`TenancyError::WorkflowAttributeTooLong`]), is refused before
//!   anything is written.
//! - **`workflow::find`, `cancel`, `waiting_for` and listing, and `workflow:retry`**, inside a
//!   tenant scope, see only that tenant's runs. Central code sees every run. Neither is assumed:
//!   see [below](self#central-code-says-so).
//! - **A run whose tenant is in [maintenance](crate::maintenance)** isn't claimed: the store
//!   answers that another worker holds it, and the framework tries again 10 seconds later. The
//!   check is made when an advance claims the run, not before each step, so an advance already
//!   running finishes its steps. **A run whose tenant the finder no longer knows** is cancelled
//!   when a worker next claims it. Both need the application's [`Tenants`] registered as a
//!   service, as `tenancy:install` does.
//!
//! [`TenancyServiceProvider`](crate::TenancyServiceProvider) sets it up: before the application's
//! config runs, it adds a `tenancy` store named [`STORE`] wrapping the default that
//! `WORKFLOW_STORE` chose (`database`, or `memory` under `APP_ENV=testing`), and makes it the
//! default. An application that sets `config.workflow.default` in its own config calls
//! [`configure`] after that line. To wrap a store of your choosing, add the store yourself:
//!
//! ```no_run
//! use laravel::config::workflow::StoreConfig;
//! use laravel_rust_tenancy::workflows::{self, WorkflowStoreSettings};
//!
//! # fn configure(config: &mut laravel::config::Config) {
//! config.workflow.add_store(
//!     "tenancy",
//!     StoreConfig::custom(workflows::DRIVER).settings(WorkflowStoreSettings::wrapping("database")),
//! );
//! config.workflow.default = "tenancy".into();
//! # }
//! ```
//!
//! The application doesn't boot with any other default workflow store
//! ([`TenancyError::WorkflowStoreNotTenantAware`]); the error names the line to add.
//!
//! # Steps run as the tenant: [`as_tenant`]
//!
//! The framework advances a run on a queue worker without the tenant scope, and it has no hook the
//! package could use to enter it. Until it has one, keep the tenant in the workflow's input as a
//! [`JobTenant`] and wrap each step's work in [`as_tenant`]:
//!
//! ```no_run
//! use laravel::queue::Queueable;
//! use laravel::workflow::{Run, workflow};
//! use laravel_rust_tenancy::jobs::JobTenant;
//! use laravel_rust_tenancy::workflows::as_tenant;
//! # use laravel_rust_tenancy::resolvers::find_with;
//! # #[derive(Clone)] struct Team(String);
//! # impl laravel_rust_tenancy::Tenant for Team { fn tenant_key(&self) -> String { self.0.clone() } }
//! # #[derive(Clone, Copy)] struct Teams;
//! # impl laravel_rust_tenancy::resolvers::TenantFinder for Teams {
//! #     type Tenant = Team;
//! #     async fn find(&self, key: &laravel_rust_tenancy::TenantKey) -> laravel::Result<Option<Team>> { Ok(Some(Team(key.to_string()))) }
//! # }
//!
//! #[derive(Queueable)]
//! pub struct ApproveExpense {
//!     tenant: JobTenant,
//!     expense_id: i64,
//! }
//!
//! #[workflow(name = "expenses.approve")]
//! impl ApproveExpense {
//!     async fn handle(self, run: &Run) -> laravel::Result<()> {
//!         run.step("ask the manager", as_tenant(&self.tenant, &Teams, async {
//!             // Runs as the tenant, on its database connection.
//!             Ok(())
//!         }))
//!         .await?;
//!
//!         let approved = run
//!             .wait_for::<bool>(format!("expenses.{}.decision", self.expense_id))
//!             .await?;
//!         # let _ = approved;
//!         Ok(())
//!     }
//! }
//!
//! # async fn start() -> laravel::Result<()> {
//! // Inside a tenant scope, such as a tenant route's handler:
//! ApproveExpense { tenant: JobTenant::require()?, expense_id: 42 }.start().await?;
//! # Ok(()) }
//! ```
//!
//! Code outside a step (`handle` itself, the `failed` method, `RunCompleted` and `RunFailed`
//! listeners) still runs with no tenant scope.
//!
//! # Central code says so
//!
//! The store never treats a missing scope as central. Starting, resuming, finding, listing,
//! cancelling or retrying a run needs a tenant scope or [`tenancy::central`]; with neither, it
//! fails with [`TenancyError::WorkflowWithoutScope`], or [`TenancyError::WorkflowScopeLost`] when
//! the context's `tenant` log label says a tenant scope ended under the work. A central route
//! behind [`EnsureCentral`](crate::middleware::EnsureCentral) is inside `tenancy::central`.
//!
//! So these are refused rather than filed under the central segment: a start or resume inside
//! `db::transaction` (the framework does both after the commit, in a task of its own, whoever
//! opened the transaction), one from a task spawned without [`tenancy::spawn`], and a start,
//! resume, find or cancel from a step of a tenant's run that isn't wrapped in [`as_tenant`].
//!
//! Two framework paths are exempt, because they can't carry a scope: the framework's own
//! `workflow:*` commands, which look runs up as central code (any console command's lookups are,
//! since a command's context can't say which command it is; its starts and resumes aren't), and
//! the advance's lookup of a run this store has just held.
//!
//! # Resume and webhook URLs
//!
//! The framework serves its own resume URLs at `/_workflow/resume` on every host, without the
//! application's middleware. A request there has no scope, so the store resumes nothing and the
//! route answers `404`: no link built with `workflow::resume_url` or `webhook_url` resumes a run.
//! A tenant's run is resumed through [`routes`], mounted inside the application's tenant
//! middleware, with links from [`resume_url`] and [`webhook_url`]. Each link carries its tenant's
//! key as `_tenant`, signed, and
//! [`ValidateTenantSignature`](crate::signed::ValidateTenantSignature) refuses it on any other
//! tenant. A central run is resumed through [`central_routes`], with links from
//! [`central_resume_url`] and [`central_webhook_url`].
//!
//! # Deprovisioning and deletion
//!
//! [`Tenants::deprovision`] and `tenants:delete-due` cancel the tenant's unfinished runs (each
//! dispatching `RunCancelled`) and delete all of its runs, with their steps, values and
//! attributes, before anything else. Single-database mode has no `deprovision`, so there only
//! `tenants:delete-due` deletes them: an application that removes tenants another way leaves their
//! runs, and a waiting run with no timeout is never claimed, so never cancelled.
//!
//! # Runs from before this store
//!
//! Runs started before the store was installed carry no segment, and their tokens and unique keys
//! aren't segmented. Tenant code can't see or cancel them; their sleeps and steps continue, and
//! their waits are resumed with [`resume_unsegmented`], from central code. A tenant's resume can
//! still reach one whose token happens to read `tenant:{key}:…` for that tenant's key, since the
//! segmented and unsegmented tokens share one column.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use laravel::config::workflow::StoreConfig;
use laravel::container::Container;
use laravel::db::col;
use laravel::time::Timestamp;
use laravel::workflow::store::{
    Claim, Created, Delivery, Entry, Filter, Lease, NewRun, Outcome, RunRecord, Store, Waited,
};
use laravel::workflow::{Resume, ResumeUrl, Resumed, RunId, StoreDefinition, Token};
use laravel_workflow::context::Internals as _;
use laravel_workflow::workflow::DriversInternals as _;
use laravel_workflow::workflow::ErasedStore;
use serde::Serialize;

use crate::jobs::JobTenant;
use crate::resolvers::TenantFinder;
use crate::{Mode, TenancyConfig, TenancyError, TenantKey, Tenants, tenancy};

/// The driver name of [`TenantWorkflowStore`].
pub const DRIVER: &str = "tenancy";

/// The reserved run attribute that records a run's segment: `tenant:{key}` or `central`.
pub const SEGMENT_ATTRIBUTE: &str = "tenancy.segment";

/// The run attribute that names a tenant's run's tenant, for `workflow:list --attribute`.
pub const TENANT_ATTRIBUTE: &str = "tenant";

/// The path [`routes`] serves tenants' resume and webhook URLs at.
pub const RESUME_PATH: &str = "/_tenancy/workflows/resume";

/// Settings of a [`TenantWorkflowStore`]: the framework store it wraps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowStoreSettings {
    /// The name of the framework store in `config.workflow.stores` that keeps the runs: a
    /// `database` or `memory` store. Defaults to `database`.
    pub wraps: String,
}

impl Default for WorkflowStoreSettings {
    fn default() -> Self {
        Self::wrapping("database")
    }
}

impl WorkflowStoreSettings {
    /// Settings that wrap the framework store named `store`.
    #[must_use]
    pub fn wrapping(store: impl Into<String>) -> Self {
        Self {
            wraps: store.into(),
        }
    }
}

/// The name of the workflow store that [`TenancyServiceProvider`](crate::TenancyServiceProvider)
/// and [`configure`] add.
pub const STORE: &str = "tenancy";

/// Make the default workflow store tenant-aware: a `tenancy` store named [`STORE`] wrapping the
/// default the application chose (the framework's `database` store, or `memory` under
/// `APP_ENV=testing`).
///
/// [`TenancyServiceProvider`](crate::TenancyServiceProvider) already does this, before the
/// application's own config runs, so most applications never call it. Call it at the end of your
/// config if the config changes `config.workflow.default` itself:
///
/// ```no_run
/// # fn configure(config: &mut laravel::config::Config) {
/// config.workflow.default = "database".into();
/// laravel_rust_tenancy::workflows::configure(config);
/// # }
/// ```
///
/// A default that is already a `tenancy` store is left alone. Any other default that isn't a
/// framework `database` or `memory` store is replaced by one wrapping `database` (`memory` in
/// tests).
pub fn configure(config: &mut laravel::config::Config) {
    if untenanted_default_store(config).is_none() || wrap_default(config) {
        return;
    }
    let wraps = if config.app.env == laravel::config::app::Environment::Testing {
        "memory"
    } else {
        "database"
    };
    add_store(config, wraps);
}

/// Wrap the default workflow store when it's a framework `database` or `memory` store, as the
/// provider does before the application's config runs. `false` when it's anything else.
pub(crate) fn wrap_default(config: &mut laravel::config::Config) -> bool {
    let name = config.workflow.default.clone();
    match config.workflow.stores.get(&name) {
        Some(StoreConfig::Database(_) | StoreConfig::Memory) => {
            add_store(config, &name);
            true
        }
        _ => false,
    }
}

fn add_store(config: &mut laravel::config::Config, wraps: &str) {
    config.workflow.add_store(
        STORE,
        StoreConfig::custom(DRIVER).settings(WorkflowStoreSettings::wrapping(wraps)),
    );
    config.workflow.default = STORE.into();
}

// ---------------------------------------------------------------------------------------------
// Segments

/// Whose runs, tokens and unique keys something belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Segment {
    Tenant(TenantKey),
    Central,
    /// A run from before the store, with no segment: its tokens aren't prefixed.
    Unsegmented,
}

impl Segment {
    fn prefix(&self) -> String {
        match self {
            Self::Tenant(key) => format!("tenant:{key}:"),
            Self::Central => "central:".to_owned(),
            Self::Unsegmented => String::new(),
        }
    }

    fn apply(&self, name: &str) -> String {
        format!("{}{name}", self.prefix())
    }

    fn strip(&self, name: &str) -> String {
        name.strip_prefix(&self.prefix()).unwrap_or(name).to_owned()
    }

    fn attribute(&self) -> Option<String> {
        match self {
            Self::Tenant(key) => Some(format!("tenant:{key}")),
            Self::Central => Some("central".to_owned()),
            Self::Unsegmented => None,
        }
    }

    fn parse(value: Option<&str>) -> Self {
        match value {
            None => Self::Unsegmented,
            Some("central") => Self::Central,
            Some(other) => other
                .strip_prefix("tenant:")
                .and_then(|key| TenantKey::parse(key).ok())
                // A value the store didn't write: no one's.
                .map_or(Self::Unsegmented, Self::Tenant),
        }
    }

    /// The run's segment: the one the store wrote into the run's context when it created the
    /// run, as a hidden value in the same row and statement, where attributes can't reach it.
    ///
    /// A run is central only on that evidence. Runs from before 0.2.0-beta.6 have no such value,
    /// and their attributes were anyone's to set, so the attribute never makes a run central. It
    /// still names a tenant's run whose context was purged after it finished; a run with neither
    /// is no one's.
    fn of_run(run: &RunRecord) -> Self {
        let in_context = serde_json::from_str::<serde_json::Value>(&run.context)
            .ok()
            .and_then(|context| {
                context
                    .get("hidden")?
                    .get(SEGMENT_ATTRIBUTE)?
                    .as_str()
                    .map(str::to_owned)
            });
        match in_context {
            Some(value) => Self::parse(Some(&value)),
            None => match Self::parse(run.attributes.get(SEGMENT_ATTRIBUTE).map(String::as_str)) {
                Self::Central => Self::Unsegmented,
                other => other,
            },
        }
    }

    /// Write the segment into a new run's context, as a hidden context value.
    fn stamp_context(&self, context: &mut String) -> laravel::Result<()> {
        let Some(value) = self.attribute() else {
            return Ok(());
        };
        let mut parsed: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(context).unwrap_or_default();
        let hidden = parsed
            .entry("hidden")
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
        if !hidden.is_object() {
            *hidden = serde_json::Value::Object(serde_json::Map::new());
        }
        if let serde_json::Value::Object(hidden) = hidden {
            hidden.insert(
                SEGMENT_ATTRIBUTE.to_owned(),
                serde_json::Value::String(value),
            );
        }
        *context = serde_json::to_string(&parsed)?;
        Ok(())
    }

    /// Refuse attributes that would collide with the store's own, or that the attributes table
    /// can't hold, so a write never fails halfway. `attributes` may hold the store's own
    /// attributes only with the values the store writes for this segment.
    fn check(&self, attributes: &BTreeMap<String, String>) -> laravel::Result<()> {
        const LONGEST: usize = 255;
        for (name, value) in attributes {
            let reserved = [SEGMENT_ATTRIBUTE, TENANT_ATTRIBUTE]
                .into_iter()
                // A run from before the store keeps whatever it had.
                .filter(|_| *self != Self::Unsegmented)
                .find(|reserved| name.to_lowercase() == reserved.to_lowercase());
            if let Some(reserved) = reserved {
                let ours = match (reserved, self) {
                    (SEGMENT_ATTRIBUTE, _) => self.attribute(),
                    (_, Self::Tenant(key)) => Some(key.to_string()),
                    _ => None,
                };
                if name != reserved || ours.as_deref() != Some(value.as_str()) {
                    return Err(
                        TenancyError::ReservedWorkflowAttribute { name: name.clone() }.into_error(),
                    );
                }
            }
            if name.chars().count() > LONGEST || value.chars().count() > LONGEST {
                return Err(TenancyError::WorkflowAttributeTooLong {
                    name: name.chars().take(64).collect(),
                }
                .into_error());
            }
        }
        Ok(())
    }

    /// Write the segment's attributes over whatever `attributes` holds.
    fn stamp(&self, attributes: &mut BTreeMap<String, String>) {
        match self.attribute() {
            Some(value) => {
                attributes.insert(SEGMENT_ATTRIBUTE.to_owned(), value);
            }
            None => {
                attributes.remove(SEGMENT_ATTRIBUTE);
            }
        }
        if let Self::Tenant(key) = self {
            attributes.insert(TENANT_ATTRIBUTE.to_owned(), key.to_string());
        }
    }
}

/// The segment of code that starts or resumes a run. A missing scope is never central: see
/// [the module](self#central-code-says-so).
fn caller() -> laravel::Result<Segment> {
    let segment = decided()?.ok_or_else(without_scope)?;
    if segment == Segment::Central && UNSEGMENTED.try_with(|()| ()).is_ok() {
        return Ok(Segment::Unsegmented);
    }
    Ok(segment)
}

/// The segment of code that looks runs up: a tenant sees its own runs, central code every run.
/// As [`caller`], except that the framework's `workflow:*` commands, which run with no scope, are
/// central.
fn viewer() -> laravel::Result<Segment> {
    match decided()? {
        Some(segment) => Ok(segment),
        None if in_command() => Ok(Segment::Central),
        None => Err(without_scope()),
    }
}

/// The scope's segment: `None` when neither a tenant scope nor [`tenancy::central`] is in
/// effect.
fn decided() -> laravel::Result<Option<Segment>> {
    Ok(match tenancy::checked_key()? {
        Some(key) => Some(Segment::Tenant(TenantKey::parse(key)?)),
        None if tenancy::scope_decided() => Some(Segment::Central),
        None => None,
    })
}

/// The error for work with no scope: [`TenancyError::WorkflowScopeLost`] when the context's
/// `tenant` log label says a tenant scope ended under it, else
/// [`TenancyError::WorkflowWithoutScope`].
fn without_scope() -> laravel::Error {
    if scope_lost() {
        TenancyError::WorkflowScopeLost.into_error()
    } else {
        TenancyError::WorkflowWithoutScope.into_error()
    }
}

/// Inside a console command: the framework sets the command's `Invoker` on its context. Queued
/// jobs, including a workflow's advance, run in contexts of their own, without it.
fn in_command() -> bool {
    laravel::context::Context::current().is_some_and(|context| {
        context
            .local::<laravel_workflow::console::Invoker>()
            .0
            .get()
            .is_some()
    })
}

/// The framework's own resume route, `/_workflow/resume`, which the package can't remove. A
/// request there has no scope, so the store answers that no run waits on the token.
const FRAMEWORK_RESUME_PATH: &str = "/_workflow/resume";

/// A request to [`FRAMEWORK_RESUME_PATH`], with no scope.
fn framework_route_without_scope() -> bool {
    !tenancy::scope_decided()
        && laravel::context::Context::current().is_some_and(|context| {
            context
                .request()
                .is_some_and(|request| request.path() == FRAMEWORK_RESUME_PATH)
        })
}

/// No tenant scope, but the context's `tenant` log label is set: a scope ended under work that
/// still belongs to it.
fn scope_lost() -> bool {
    laravel::context::Context::current().is_some()
        && laravel::context::get::<String>("tenant").is_some()
}

/// The time on the application's clock, which workflow runs keep their times by: a test that
/// moves the clock moves it. Outside the application (a task spawned without its context), the
/// system's, as the framework's own store falls back to.
fn clock_now() -> Timestamp {
    if laravel::context::Context::current().is_some() {
        laravel::now().timestamp()
    } else {
        Timestamp::now()
    }
}

fn visible(viewer: &Segment, run: &RunRecord) -> bool {
    match viewer {
        Segment::Tenant(_) => Segment::of_run(run) == *viewer,
        _ => true,
    }
}

// ---------------------------------------------------------------------------------------------
// The store

/// What the store can delete when a tenant goes: see [`forget_tenant`].
#[derive(Debug, Clone)]
enum Kept {
    Database(laravel::config::workflow::DatabaseStore),
    Memory,
}

/// The tenant-aware workflow store: see [the module](self).
pub struct TenantWorkflowStore {
    inner: Arc<dyn ErasedStore>,
    /// Each run's segment, which never changes, once the store has seen it.
    segments: Mutex<HashMap<RunId, Segment>>,
    /// Runs this store just answered [`Claim::Held`] for: the framework's advance looks each up
    /// once, with no scope, to schedule the next try.
    held: Mutex<HashSet<RunId>>,
    tenants: Option<Arc<Tenants>>,
}

impl std::fmt::Debug for TenantWorkflowStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenantWorkflowStore")
            .finish_non_exhaustive()
    }
}

/// The runs each segment started in `memory` stores, which have no tables to search, so a
/// deprovision can cancel them.
static MEMORY_RUNS: Mutex<Vec<(String, RunId)>> = Mutex::new(Vec::new());

impl TenantWorkflowStore {
    /// Whether this store just held the run `id`, forgetting it.
    fn take_held(&self, id: RunId) -> bool {
        self.held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id)
    }

    fn remember(&self, id: RunId, segment: Segment) {
        self.segments
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id, segment);
    }

    /// The run's segment, or `None` when there's no such run.
    async fn segment_of(&self, id: RunId) -> laravel::Result<Option<Segment>> {
        if let Some(segment) = self
            .segments
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&id)
        {
            return Ok(Some(segment.clone()));
        }
        let Some(run) = self.inner.find(id).await? else {
            return Ok(None);
        };
        let segment = Segment::of_run(&run);
        self.remember(id, segment.clone());
        Ok(Some(segment))
    }

    /// Whether the viewer may see the run `id`.
    async fn may_see(&self, viewer: &Segment, id: RunId) -> laravel::Result<bool> {
        if !matches!(viewer, Segment::Tenant(_)) {
            return Ok(true);
        }
        Ok(self.segment_of(id).await?.as_ref() == Some(viewer))
    }

    /// Before a run of `key` advances: `Some(claim)` to answer instead of claiming it.
    async fn hold(&self, id: RunId, key: &TenantKey) -> laravel::Result<Option<Claim>> {
        let Some(tenants) = &self.tenants else {
            return Ok(None);
        };
        let Some(entry) = Box::pin(tenancy::central(tenants.find(key))).await? else {
            let reason = format!("the tenant `{key}` no longer exists");
            self.inner.cancel(id, Some(reason), clock_now()).await?;
            return Ok(Some(Claim::Ended));
        };
        if crate::config::with_config(|config| config.mode)? != Mode::Database {
            return Ok(None);
        }
        let down = Arc::new(Mutex::new(false));
        let noted = Arc::clone(&down);
        let entered = entry
            .run(async move {
                let maintenance = crate::maintenance::current().await?;
                *noted.lock().unwrap_or_else(PoisonError::into_inner) = maintenance.is_some();
                Ok(())
            })
            .await;
        match entered {
            Ok(()) => {}
            // Being provisioned or deprovisioned: not now.
            Err(error)
                if matches!(
                    error.downcast_ref::<TenancyError>(),
                    Some(TenancyError::TenantNotReady { .. })
                ) =>
            {
                return Ok(Some(Claim::Held));
            }
            Err(error) => return Err(error),
        }
        let down = *down.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(down.then_some(Claim::Held))
    }
}

impl Store for TenantWorkflowStore {
    async fn create(&self, mut run: NewRun) -> laravel::Result<Created> {
        let segment = caller()?;
        segment.check(&run.attributes)?;
        segment.stamp(&mut run.attributes);
        segment.stamp_context(&mut run.context)?;
        run.unique = run.unique.map(|unique| segment.apply(&unique));
        run.tokens = run
            .tokens
            .iter()
            .map(|token| segment.apply(token))
            .collect();
        let id = run.id;
        let created = self.inner.create(run).await?;
        match created {
            Created::Saved => {
                self.remember(id, segment.clone());
                if let Some(attribute) = segment.attribute() {
                    MEMORY_RUNS
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push((attribute, id));
                }
                Ok(Created::Saved)
            }
            Created::Taken { token, owner } => Ok(Created::Taken {
                token: segment.strip(&token),
                owner,
            }),
            other => Ok(other),
        }
    }

    async fn claim(&self, id: RunId, lease: Duration) -> laravel::Result<Claim> {
        if let Some(Segment::Tenant(key)) = self.segment_of(id).await?
            && let Some(answer) = self.hold(id, &key).await?
        {
            if answer == Claim::Held {
                self.held
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(id);
            }
            return Ok(answer);
        }
        self.inner.claim(id, lease).await
    }

    async fn record(&self, id: RunId, lease: &Lease, entry: Entry) -> laravel::Result<bool> {
        self.inner.record(id, lease, entry).await
    }

    async fn wait(
        &self,
        id: RunId,
        lease: &Lease,
        token: &str,
        number: u32,
    ) -> laravel::Result<Waited> {
        let Some(segment) = self.segment_of(id).await? else {
            return Ok(Waited::Lost);
        };
        self.inner
            .wait(id, lease, &segment.apply(token), number)
            .await
    }

    async fn stop_waiting(&self, id: RunId, lease: &Lease, token: &str) -> laravel::Result<bool> {
        let Some(segment) = self.segment_of(id).await? else {
            return Ok(false);
        };
        self.inner
            .stop_waiting(id, lease, &segment.apply(token))
            .await
    }

    fn resume(
        &self,
        token: &str,
        value: String,
    ) -> impl Future<Output = laravel::Result<Delivery>> + Send {
        // Fails closed on the framework's own route: see [`FRAMEWORK_RESUME_PATH`].
        let segment = (!framework_route_without_scope()).then(caller);
        let token = token.to_owned();
        async move {
            let Some(segment) = segment else {
                return Ok(Delivery::NotFound);
            };
            self.inner.resume(&segment?.apply(&token), value).await
        }
    }

    fn waiting(&self, token: &str) -> impl Future<Output = laravel::Result<Option<RunId>>> + Send {
        let segment = caller();
        let token = token.to_owned();
        async move { self.inner.waiting(&segment?.apply(&token)).await }
    }

    async fn set_attributes(
        &self,
        id: RunId,
        lease: &Lease,
        mut attributes: BTreeMap<String, String>,
    ) -> laravel::Result<bool> {
        let Some(segment) = self.segment_of(id).await? else {
            return Ok(false);
        };
        segment.check(&attributes)?;
        segment.stamp(&mut attributes);
        self.inner.set_attributes(id, lease, attributes).await
    }

    async fn renew(&self, id: RunId, lease: &Lease, duration: Duration) -> laravel::Result<bool> {
        self.inner.renew(id, lease, duration).await
    }

    async fn release(
        &self,
        id: RunId,
        lease: &Lease,
        outcome: Outcome,
        now: Timestamp,
    ) -> laravel::Result<bool> {
        self.inner.release(id, lease, outcome, now).await
    }

    fn find(&self, id: RunId) -> impl Future<Output = laravel::Result<Option<RunRecord>>> + Send {
        let viewer = match viewer() {
            // The framework's advance, after this store held the run: see `held`.
            Err(_) if self.take_held(id) => Ok(Segment::Central),
            viewer => viewer,
        };
        async move {
            let viewer = viewer?;
            Ok(self
                .inner
                .find(id)
                .await?
                .filter(|run| visible(&viewer, run)))
        }
    }

    fn entries(&self, id: RunId) -> impl Future<Output = laravel::Result<Vec<Entry>>> + Send {
        let viewer = viewer();
        async move {
            if !self.may_see(&viewer?, id).await? {
                return Ok(Vec::new());
            }
            self.inner.entries(id).await
        }
    }

    fn list(
        &self,
        mut filter: Filter,
    ) -> impl Future<Output = laravel::Result<Vec<RunRecord>>> + Send {
        let viewer = viewer();
        async move {
            let viewer = viewer?;
            if let (Segment::Tenant(_), Some(attribute)) = (&viewer, viewer.attribute()) {
                filter
                    .attributes
                    .insert(SEGMENT_ATTRIBUTE.to_owned(), attribute);
            }
            let mut runs = self.inner.list(filter).await?;
            runs.retain(|run| visible(&viewer, run));
            Ok(runs)
        }
    }

    fn cancel(
        &self,
        id: RunId,
        reason: Option<String>,
        now: Timestamp,
    ) -> impl Future<Output = laravel::Result<bool>> + Send {
        let viewer = viewer();
        async move {
            if !self.may_see(&viewer?, id).await? {
                return Ok(false);
            }
            self.inner.cancel(id, reason, now).await
        }
    }

    fn retry(
        &self,
        id: RunId,
        now: Timestamp,
    ) -> impl Future<Output = laravel::Result<bool>> + Send {
        let viewer = viewer();
        async move {
            if !self.may_see(&viewer?, id).await? {
                return Ok(false);
            }
            self.inner.retry(id, now).await
        }
    }

    fn overdue(
        &self,
        now: Timestamp,
    ) -> impl Future<Output = laravel::Result<Vec<RunRecord>>> + Send {
        self.inner.overdue(now)
    }

    fn prune(&self, before: Timestamp) -> impl Future<Output = laravel::Result<u64>> + Send {
        self.inner.prune(before)
    }
}

/// The framework store a `tenancy` store wraps, checked: a `database` store on a central
/// connection, or `memory`.
fn wrapped(config: &laravel::config::Config, name: &str, wraps: &str) -> laravel::Result<Kept> {
    let refuse = |why: String| {
        laravel::Error::msg(format!(
            "the tenancy workflow store `{name}` can't wrap `{wraps}`: {why}"
        ))
    };
    match config.workflow.stores.get(wraps) {
        None => Err(refuse(
            "no workflow store has that name in `config.workflow.stores`".to_owned(),
        )),
        Some(StoreConfig::Memory) => Ok(Kept::Memory),
        Some(StoreConfig::Database(store)) => {
            if let Some(tenancy) = config.get::<TenancyConfig>()
                && let Some(connection) = &store.connection
                && *connection == tenancy.template_connection
            {
                return Err(refuse(
                    "its connection is the tenant template; use a central connection".to_owned(),
                ));
            }
            Ok(Kept::Database(store.clone()))
        }
        Some(_) => Err(refuse(
            "only a framework `database` or `memory` store can be wrapped".to_owned(),
        )),
    }
}

/// The `tenancy` driver's factory.
pub(crate) async fn build(
    app: Container,
    definition: StoreDefinition,
) -> laravel::Result<TenantWorkflowStore> {
    let settings = definition
        .settings::<WorkflowStoreSettings>()
        .cloned()
        .unwrap_or_default();
    let config = app.config().clone();
    let kept = wrapped(&config, definition.name(), &settings.wraps)?;
    // The framework's own store, built as its manager builds it for a configuration that holds
    // only that store.
    let mut workflow = config.workflow.clone();
    workflow.stores.retain(|name, _| *name == settings.wraps);
    workflow.default.clone_from(&settings.wraps);
    let mut only = config.clone();
    only.workflow = workflow.clone();
    let factories = laravel_workflow::workflow::Drivers::default()
        .register(&only)
        .map_err(laravel::Error::msg)?;
    if matches!(kept, Kept::Database(_)) {
        app.resolve::<laravel::db::DatabaseManager>().await?;
    }
    let inner =
        laravel_workflow::workflow::Manager::new(&workflow, factories, app.clone()).store()?;
    let tenants = app.resolve::<Tenants>().await.ok();
    Ok(TenantWorkflowStore {
        inner,
        segments: Mutex::default(),
        held: Mutex::default(),
        tenants,
    })
}

/// The default workflow store's name when it isn't a `tenancy` store wrapping a framework
/// `database` or `memory` store.
pub(crate) fn untenanted_default_store(config: &laravel::config::Config) -> Option<String> {
    let name = &config.workflow.default;
    let tenanted = match config.workflow.stores.get(name) {
        Some(StoreConfig::Custom(custom)) if custom.driver.eq_ignore_ascii_case(DRIVER) => {
            let settings = match &custom.settings {
                Some(_) => StoreDefinitionSettings::of(config, name),
                None => Some(WorkflowStoreSettings::default()),
            };
            settings.is_some_and(|settings| wrapped(config, name, &settings.wraps).is_ok())
        }
        // The framework refuses to start without the default store; nothing to add.
        None => true,
        Some(_) => false,
    };
    (!tenanted).then(|| name.clone())
}

/// Reads a `tenancy` store's settings from the configuration, as its factory will.
struct StoreDefinitionSettings;

impl StoreDefinitionSettings {
    fn of(config: &laravel::config::Config, name: &str) -> Option<WorkflowStoreSettings> {
        let Some(StoreConfig::Custom(custom)) = config.workflow.stores.get(name) else {
            return None;
        };
        let settings = custom.settings.as_ref()?;
        laravel::config::DriverSettings::downcast::<WorkflowStoreSettings>(
            Some(settings),
            format_args!("workflow store `{name}`"),
        )
        .ok()
        .cloned()
    }
}

// ---------------------------------------------------------------------------------------------
// Steps

/// Run `work` as `tenant`, loading it with `finder`, or centrally for a central [`JobTenant`].
/// Wrap each step's work in it: `run.step("name", as_tenant(&self.tenant, &Teams, work))`.
///
/// It does what [`JobTenant::scope`] does, inside the step, where the framework allows I/O.
///
/// # Errors
///
/// `work`'s error, the finder's, [`TenancyError::TenantNotFound`] when the finder no longer knows
/// the tenant, and an error entering the tenant scope. Each fails the step's try, as any error
/// does, so the framework retries it.
pub async fn as_tenant<F, W, T>(tenant: &JobTenant, finder: &F, work: W) -> laravel::Result<T>
where
    F: TenantFinder + Sync,
    W: Future<Output = laravel::Result<T>> + Send,
    T: Send,
{
    tenant.scope(finder, work).await?
}

// ---------------------------------------------------------------------------------------------
// Resume and webhook URLs

/// Serve tenants' resume and webhook URLs at [`RESUME_PATH`]. Mount it **inside** the group that
/// identifies the tenant, such as the one with `InitializeTenancy`:
///
/// ```no_run
/// use laravel::routing::Router;
/// use laravel_rust_tenancy::workflows;
///
/// # fn routes(route: &mut Router) {
/// // Inside the tenant group, after InitializeTenancy:
/// workflows::routes(route);
/// # }
/// ```
///
/// A request answers `202` when a run of the request's tenant took the value, `404` when none
/// owns the token, and `403` for a signature that's invalid, has expired, or was made for another
/// tenant.
pub fn routes(route: &mut laravel::routing::Router) {
    route
        .middleware(crate::signed::ValidateTenantSignature)
        .group(|route| {
            route.on(
                &[laravel::http::Method::GET, laravel::http::Method::POST],
                RESUME_PATH,
                accept,
            );
        });
}

/// The handler [`routes`] mounts.
async fn accept(resume: Resume<serde_json::Value>) -> laravel::http::StatusCode {
    match resume.outcome {
        Resumed::NotFound => laravel::http::StatusCode::NOT_FOUND,
        _ => laravel::http::StatusCode::ACCEPTED,
    }
}

/// A signed link that resumes the current tenant's run waiting on `token` with `value`, served by
/// [`routes`] on the tenant's host. Chain `expires(..)`, then `to_string()`.
///
/// Build it inside the tenant scope, on the tenant's host: in a request for the tenant, or (from a
/// step) for routes in a domain group whose parameter is `{tenant}`, such as
/// `route.domain("{tenant}.example.com")`.
///
/// # Errors
///
/// [`TenancyError::NoTenant`] outside a tenant scope, the framework's errors building the link
/// (such as no `APP_KEY`, or [`routes`] not mounted), and [`TenancyError::TenantUrlNotSignable`]
/// when the framework built it on another host than the tenant's.
pub fn resume_url<T: Serialize>(
    token: impl Into<Token<T>>,
    value: T,
) -> laravel::Result<ResumeUrl> {
    tenant_link(laravel::workflow::resume_url(token, value)?)
}

/// A signed callback URL that an outside service POSTs JSON to, to resume the current tenant's run
/// waiting on `token`, served by [`routes`] on the tenant's host. See [`resume_url`].
///
/// # Errors
///
/// As [`resume_url`].
pub fn webhook_url(token: impl Into<String>) -> laravel::Result<ResumeUrl> {
    tenant_link(laravel::workflow::webhook_url(token)?)
}

fn tenant_link(link: ResumeUrl) -> laravel::Result<ResumeUrl> {
    let key = tenancy::require_key()?;
    let link = link.respond(
        accept,
        [
            (crate::signed::TENANT_PARAMETER, key.clone()),
            ("tenant", key.clone()),
        ],
    )?;
    let host = url::Url::parse(&link.to_string())
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned));
    let central = crate::config::with_config(|config| config.central_domains.clone())?;
    if host.is_none_or(|host| {
        central
            .iter()
            .any(|domain| domain.eq_ignore_ascii_case(&host))
    }) {
        return Err(TenancyError::TenantUrlNotSignable { key }.into_error());
    }
    Ok(link)
}

/// The path [`central_routes`] serves central runs' resume and webhook URLs at.
pub const CENTRAL_RESUME_PATH: &str = "/_tenancy/workflows/central/resume";

/// Serve central runs' resume and webhook URLs at [`CENTRAL_RESUME_PATH`], behind
/// [`EnsureCentral`](crate::middleware::EnsureCentral): only on a central domain, and inside
/// [`tenancy::central`]. Mount it with the application's central routes:
///
/// ```no_run
/// use laravel::routing::Router;
/// use laravel_rust_tenancy::workflows;
///
/// # fn routes(route: &mut Router) {
/// workflows::central_routes(route);
/// # }
/// ```
///
/// A request answers `202` when a central run took the value, `404` when none owns the token or
/// the host isn't a central domain, and `403` for a signature that's invalid or has expired.
pub fn central_routes(route: &mut laravel::routing::Router) {
    route
        .middleware(crate::middleware::EnsureCentral)
        .group(|route| {
            route.on(
                &[laravel::http::Method::GET, laravel::http::Method::POST],
                CENTRAL_RESUME_PATH,
                central_accept,
            );
        });
}

/// The handler [`central_routes`] mounts.
async fn central_accept(resume: Resume<serde_json::Value>) -> laravel::http::StatusCode {
    match resume.outcome {
        Resumed::NotFound => laravel::http::StatusCode::NOT_FOUND,
        _ => laravel::http::StatusCode::ACCEPTED,
    }
}

/// A signed link that resumes the central run waiting on `token` with `value`, served by
/// [`central_routes`]. Chain `expires(..)`, then `to_string()`. The framework's own
/// `workflow::resume_url` points at `/_workflow/resume`, where the tenant-aware store resumes
/// nothing.
///
/// # Errors
///
/// [`TenancyError::CentralWorkflowLinkInTenant`] inside a tenant scope, and the framework's
/// errors building the link (such as no `APP_KEY`, or [`central_routes`] not mounted).
pub fn central_resume_url<T: Serialize>(
    token: impl Into<Token<T>>,
    value: T,
) -> laravel::Result<ResumeUrl> {
    central_link(laravel::workflow::resume_url(token, value)?)
}

/// A signed callback URL that an outside service POSTs JSON to, to resume the central run
/// waiting on `token`, served by [`central_routes`]. See [`central_resume_url`].
///
/// # Errors
///
/// As [`central_resume_url`].
pub fn central_webhook_url(token: impl Into<String>) -> laravel::Result<ResumeUrl> {
    central_link(laravel::workflow::webhook_url(token)?)
}

fn central_link(link: ResumeUrl) -> laravel::Result<ResumeUrl> {
    if tenancy::checked_key()?.is_some() {
        return Err(TenancyError::CentralWorkflowLinkInTenant.into_error());
    }
    link.respond(central_accept, ())
}

/// Resume a run from before the tenant-aware store, whose tokens aren't segmented. Central code
/// only; use it to finish such runs after upgrading. See
/// [the module](self#runs-from-before-this-store).
///
/// # Errors
///
/// [`TenancyError::UnsegmentedResumeFromTenant`] inside a tenant scope,
/// [`TenancyError::WorkflowScopeLost`] where the scope was lost, and the errors of
/// `laravel::workflow::resume`.
pub async fn resume_unsegmented<T: Serialize>(token: &str, value: T) -> laravel::Result<Resumed> {
    if !matches!(caller()?, Segment::Central) {
        return Err(TenancyError::UnsegmentedResumeFromTenant.into_error());
    }
    UNSEGMENTED
        .scope((), laravel::workflow::resume(token.to_owned(), value))
        .await
}

tokio::task_local! {
    /// Set by [`resume_unsegmented`]: its resume uses the unsegmented tokens.
    static UNSEGMENTED: ();
}

// ---------------------------------------------------------------------------------------------
// Deprovisioning

/// Cancel the tenant `key`'s unfinished runs and delete all of its runs. Does nothing when the
/// default workflow store isn't a `tenancy` store, or its tables don't exist.
pub(crate) async fn forget_tenant(key: &TenantKey, reason: &str) -> laravel::Result<()> {
    let config = laravel::config();
    let name = config.workflow.default.clone();
    if untenanted_default_store(&config).is_some() {
        return Ok(());
    }
    let settings = StoreDefinitionSettings::of(&config, &name).unwrap_or_default();
    let Ok(kept) = wrapped(&config, &name, &settings.wraps) else {
        return Ok(());
    };
    let segment = Segment::Tenant(key.clone())
        .attribute()
        .expect("a tenant's segment has an attribute");
    Box::pin(tenancy::central(async move {
        match kept {
            Kept::Memory => {
                let ids: Vec<RunId> = MEMORY_RUNS
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .iter()
                    .filter(|(owner, _)| *owner == segment)
                    .map(|(_, id)| *id)
                    .collect();
                for id in ids {
                    laravel::workflow::cancel(id).reason(reason).await?;
                }
                Ok(())
            }
            Kept::Database(store) => purge(&store, &segment, reason).await,
        }
    }))
    .await
}

/// The newest central runs of the workflow named exactly `workflow`, newest first, at most
/// `limit`, as [`RunRecord`]s read through the default store. The framework has no public way to
/// list runs, so the IDs come from the wrapped store's runs table, a page at a time until `limit`
/// are found, or from the runs this process started in a `memory` store. A run counts as central
/// only when the store stamped it so in its own row ([`Segment::of_run`]). Call it as central
/// code.
pub(crate) async fn latest_central_runs(
    workflow: &str,
    limit: usize,
) -> laravel::Result<Vec<RunRecord>> {
    const PAGE: u64 = 100;
    let config = laravel::config();
    let name = config.workflow.default.clone();
    if let Some(name) = untenanted_default_store(&config) {
        return Err(TenancyError::WorkflowStoreNotTenantAware { store: name }.into_error());
    }
    let settings = StoreDefinitionSettings::of(&config, &name).unwrap_or_default();
    let kept = wrapped(&config, &name, &settings.wraps)?;
    let context = laravel::context::Context::current()
        .ok_or_else(|| laravel::Error::msg("listing workflow runs needs an application context"))?;
    let store = laravel_workflow::workflow::Manager::of(context.services()).store()?;
    let mut runs = Vec::new();
    // Keeps `run` when it's a central run of exactly this workflow: `true` once `limit` are kept.
    let keep = async |id: RunId, runs: &mut Vec<RunRecord>| -> laravel::Result<bool> {
        if let Some(run) = store.find(id).await?
            && run.workflow == workflow
            && Segment::of_run(&run) == Segment::Central
        {
            runs.push(run);
        }
        Ok(runs.len() >= limit)
    };
    if limit == 0 {
        return Ok(runs);
    }
    match kept {
        Kept::Memory => {
            let ids: Vec<RunId> = MEMORY_RUNS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .rev()
                .filter(|(owner, _)| owner == "central")
                .map(|(_, id)| *id)
                .collect();
            for id in ids {
                if keep(id, &mut runs).await? {
                    break;
                }
            }
        }
        Kept::Database(kept) => {
            // The name goes into a `like` pattern, where it must match only itself.
            if workflow.contains(['%', '_', '\\', '*', '?', '[']) {
                return Err(laravel::Error::msg(format!(
                    "can't look up runs of the workflow `{workflow}` by name"
                )));
            }
            let connection = match &kept.connection {
                Some(name) => laravel::db::connection(name)?,
                None => laravel::db::default_connection()?,
            };
            // Central runs of exactly this workflow, newest first, a page at a time until enough
            // are found, so no number of other runs can hide one. `like_case_sensitive` compares
            // byte for byte on MySQL too, where `=` ignores case. The segment the store stamped
            // into the row's context narrows the rows; `keep` reads it properly.
            let stamp =
                serde_json::to_string(&serde_json::json!({ SEGMENT_ATTRIBUTE: "central" }))?;
            let stamp = stamp
                .trim_start_matches('{')
                .trim_end_matches('}')
                .to_owned();
            let mut before: Option<String> = None;
            'pages: loop {
                let mut query = connection
                    .table(kept.runs_table.as_str())
                    .filter(col("workflow").eq(workflow))
                    .filter(col("workflow").like_case_sensitive(workflow))
                    .filter(col("context").contains(stamp.as_str()));
                if let Some(before) = &before {
                    query = query.filter(col("id").lt(before.as_str()));
                }
                let ids: Vec<String> = query
                    .order_by(col("id").desc())
                    .limit(PAGE)
                    .use_write_connection()
                    .pluck("id")
                    .await?;
                let Some(last) = ids.last() else {
                    break;
                };
                before = Some(last.clone());
                for id in &ids {
                    if let Ok(id) = id.parse()
                        && keep(id, &mut runs).await?
                    {
                        break 'pages;
                    }
                }
            }
        }
    }
    Ok(runs)
}

async fn purge(
    store: &laravel::config::workflow::DatabaseStore,
    segment: &str,
    reason: &str,
) -> laravel::Result<()> {
    const CHUNK: u64 = 200;
    let connection = match &store.connection {
        Some(name) => laravel::db::connection(name)?,
        None => laravel::db::default_connection()?,
    };
    if !connection
        .schema()
        .has_table(store.attributes_table.as_str())
        .await?
    {
        return Ok(());
    }
    // The segment the store wrote into each run's context, which a failed attribute write
    // can't take away. The closing quote keeps `acme` from matching `acme-2`.
    let in_context = serde_json::to_string(&serde_json::json!({ SEGMENT_ATTRIBUTE: segment }))?;
    let in_context = in_context.trim_start_matches('{').trim_end_matches('}');
    loop {
        let mut ids: Vec<String> = connection
            .table(store.attributes_table.as_str())
            .filter(col("name").eq(SEGMENT_ATTRIBUTE) & col("value").eq(segment))
            .limit(CHUNK)
            .use_write_connection()
            .pluck("run_id")
            .await?;
        if ids.is_empty() {
            ids = connection
                .table(store.runs_table.as_str())
                .filter(col("context").contains(in_context))
                .limit(CHUNK)
                .use_write_connection()
                .pluck("id")
                .await?;
        }
        if ids.is_empty() {
            return Ok(());
        }
        for id in &ids {
            if let Ok(id) = id.parse::<RunId>() {
                laravel::workflow::cancel(id).reason(reason).await?;
            }
        }
        for table in [
            &store.steps_table,
            &store.waits_table,
            &store.resumes_table,
            &store.attributes_table,
        ] {
            connection
                .table(table.as_str())
                .filter(col("run_id").is_in(&ids))
                .delete()
                .await?;
        }
        connection
            .table(store.runs_table.as_str())
            .filter(col("id").is_in(&ids))
            .delete()
            .await?;
    }
}
