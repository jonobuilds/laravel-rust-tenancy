//! Scheduled deletion: remove a tenant after a grace period, so a cancelled account can still be
//! restored for a while.
//!
//! [`schedule`] records that a tenant is to be deleted after `grace`, in the central
//! `tenant_deletions` table that [`migrations`] creates. Until then nothing changes: the tenant is
//! served as before, and [`cancel`] forgets the deletion. Once the time has passed,
//! `tenants:delete-due` (or [`delete_due`]), run from the scheduler, deletes each due tenant:
//!
//! 1. it claims the deletion, so two runs never delete one tenant at once and a [`cancel`] after
//!    the claim is refused with [`TenancyError::DeletionInProgress`];
//! 2. in database-per-tenant mode, it deprovisions the tenant as
//!    [`Tenants::deprovision`](crate::Tenants::deprovision) does: the stored identity is cleared,
//!    so every process refuses the tenant from its next request, then the database is dropped;
//! 3. it calls the application's [`TenantDeletions`] handler, which deletes the tenant's row and
//!    anything else the application keeps for it (its single-database rows, settings, synced
//!    copies' records, files);
//! 4. it forgets the deletion.
//!
//! **A deletion is of one tenant's database, not of a key.** Where tenants store their database's
//! identity, [`schedule`] records it, and a tenant whose stored identity has changed by the time
//! it's due (its database was removed, or it was provisioned again under the same key) isn't
//! deleted: the schedule is withdrawn instead, and the run says so.
//!
//! [`delete_now`], or `tenants:delete --tenant KEY --force`, does all of this for one tenant at
//! once, and [`resume`] (`--resume`) goes on with a deletion that stopped part-way without
//! waiting for the next run.
//!
//! A run renews its claim while it works, and stops once another has taken the deletion over. A
//! step that fails leaves the deletion claimed; the next run after [`CLAIM_TIMEOUT`] tries it
//! again from the start, so the handler must be safe to run twice. Nothing here deletes a tenant
//! that isn't due, and every function refuses to run inside a tenant scope
//! ([`TenancyError::DeletionInTenantScope`]): tenant code can't schedule, cancel or carry out
//! another tenant's deletion, or its own.
//!
//! ```no_run
//! use std::time::Duration;
//! use laravel_rust_tenancy::{Tenants, deletion};
//!
//! # async fn example(tenants: &Tenants) -> laravel::Result<()> {
//! // Central code, such as the handler of an account's "close my account" form:
//! let scheduled = deletion::schedule(tenants, "acme", Duration::from_hours(30 * 24)).await?;
//! println!("acme will be deleted after {}", scheduled.delete_after);
//!
//! // Changed their mind:
//! deletion::cancel("acme").await?;
//! # Ok(()) }
//! ```
//!
//! Register the handler and run the sweep from the scheduler:
//!
//! ```no_run
//! use laravel_rust_tenancy::TenantKey;
//! use laravel_rust_tenancy::deletion::TenantDeletions;
//!
//! # fn example(app: &mut laravel::container::Registrar) {
//! app.instance(TenantDeletions::new(|key: TenantKey| async move {
//!     // Delete the tenant's row, as the application stores it.
//!     let _ = key;
//!     Ok(())
//! }));
//! # }
//! // In `configure()`:
//! // .with_schedule(|schedule, _config| {
//! //     schedule.command("tenants:delete-due").hourly().on_one_runner();
//! // })
//! ```

use std::collections::BTreeSet;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use futures_util::FutureExt as _;
use futures_util::future::Either;
use laravel::console::{Console, clap, command};
use laravel::container::Inject;
use laravel::model::model;
use laravel::time::{SignedDuration, Timestamp};

use crate::{Mode, StoredIdentity, TenancyError, TenantKey, Tenants, tenancy};

/// How long a claimed deletion that didn't finish waits before another run tries it again.
pub const CLAIM_TIMEOUT: std::time::Duration = std::time::Duration::from_mins(15);

/// How many milliseconds pass between two renewals of a claim. For this crate's tests, which don't
/// wait for minutes.
#[doc(hidden)]
pub static __RENEW_EVERY_MS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(3 * 60 * 1000);

/// The migration that creates the central `tenant_deletions` table. Register it with
/// `Application::configure().with_migrations(..)` and run `migrate`.
#[must_use]
pub fn migrations() -> laravel::db::Migrations {
    deletion_table_migrations()
}

laravel::db::migrations!(fn deletion_table_migrations = "src/deletion/migrations");

/// A row of the central `tenant_deletions` table: one scheduled deletion.
#[model(table = "tenant_deletions")]
pub struct TenantDeletion {
    /// The row's id.
    pub id: i64,
    /// The tenant to delete.
    pub tenant_key: String,
    /// When the tenant becomes due for deletion.
    pub delete_after: Timestamp,
    /// When a run claimed the deletion, if one has.
    pub started_at: Option<Timestamp>,
    /// The identity of the tenant's database when its deletion was scheduled, if it stored one.
    pub database_identity: Option<String>,
    /// When the deletion was scheduled.
    pub created_at: Option<Timestamp>,
    /// When the row was last updated.
    pub updated_at: Option<Timestamp>,
}

/// A scheduled deletion, as [`schedule`], [`scheduled`] and [`all`] return it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledDeletion {
    /// The tenant to delete.
    pub key: TenantKey,
    /// When the tenant becomes due for deletion.
    pub delete_after: Timestamp,
    /// When a run claimed the deletion, if one has. It can't be cancelled then.
    pub started_at: Option<Timestamp>,
}

impl TryFrom<TenantDeletion> for ScheduledDeletion {
    type Error = laravel::Error;

    fn try_from(row: TenantDeletion) -> laravel::Result<Self> {
        Ok(Self {
            key: TenantKey::parse(&row.tenant_key)?,
            delete_after: row.delete_after,
            started_at: row.started_at,
        })
    }
}

/// Refuse to run inside a tenant scope.
fn central_only() -> laravel::Result<()> {
    match tenancy::current_key() {
        Some(scope) => Err(TenancyError::DeletionInTenantScope { scope }.into_error()),
        None => Ok(()),
    }
}

/// The application's clock, as a timestamp.
fn now() -> Timestamp {
    laravel::now().timestamp()
}

/// The deletion row of `key`, if there is one.
async fn row_of(key: &TenantKey) -> laravel::Result<Option<TenantDeletion>> {
    let key = key.to_string();
    Box::pin(tenancy::central(async move {
        TenantDeletion::query()
            .filter(TenantDeletion::tenant_key.eq(key))
            .first()
            .await
    }))
    .await
}

/// Schedule the tenant `key` for deletion after `grace` from now. Scheduling a tenant already
/// scheduled moves its time to the new one; `grace` of zero makes it due at once.
///
/// # Errors
///
/// [`TenancyError::DeletionInTenantScope`] inside a tenant scope, [`TenancyError::InvalidKey`]
/// for an invalid key, [`TenancyError::NoSuchTenant`] when the directory doesn't know the tenant,
/// [`TenancyError::DeletionInProgress`] when a run has already claimed its deletion, or the
/// query's error, such as a missing table.
pub async fn schedule(
    tenants: &Tenants,
    key: &str,
    grace: std::time::Duration,
) -> laravel::Result<ScheduledDeletion> {
    central_only()?;
    let key = TenantKey::parse(key)?;
    let Some(entry) = tenants.find(&key).await? else {
        return Err(TenancyError::NoSuchTenant {
            key: key.to_string(),
        }
        .into_error());
    };
    let identity = match entry.database_identity() {
        StoredIdentity::Stored(identity) => Some(identity.clone()),
        _ => None,
    };
    let grace = SignedDuration::try_from(grace)
        .map_err(|_| laravel::Error::msg("the grace period is too long"))?;
    let delete_after = now()
        .checked_add(grace)
        .map_err(|_| laravel::Error::msg("the grace period is too long"))?;

    if row_of(&key).await?.is_some() {
        return reschedule(&key, delete_after, identity).await;
    }
    let (stored, recorded) = (key.to_string(), identity.clone());
    let created = Box::pin(tenancy::central(async move {
        TenantDeletion::create()
            .tenant_key(stored)
            .delete_after(delete_after)
            .started_at(None::<Timestamp>)
            .database_identity(recorded)
            .await
    }))
    .await;
    match created {
        Ok(row) => ScheduledDeletion::try_from(row),
        // Scheduled at the same time by another process: the unique index kept one.
        Err(error) => {
            if row_of(&key).await?.is_some() {
                reschedule(&key, delete_after, identity).await
            } else {
                Err(error)
            }
        }
    }
}

/// Move an unclaimed deletion of `key` to `delete_after`.
async fn reschedule(
    key: &TenantKey,
    delete_after: Timestamp,
    identity: Option<String>,
) -> laravel::Result<ScheduledDeletion> {
    let stored = key.to_string();
    let changed = Box::pin(tenancy::central(async move {
        TenantDeletion::query()
            .filter(TenantDeletion::tenant_key.eq(stored))
            .filter(TenantDeletion::started_at.is_null())
            .update()
            .delete_after(delete_after)
            .database_identity(identity)
            .await
    }))
    .await?;
    if changed == 0 {
        return Err(in_progress_or_gone(key).await);
    }
    Ok(ScheduledDeletion {
        key: key.clone(),
        delete_after,
        started_at: None,
    })
}

/// The error for a deletion that couldn't be changed: claimed, or gone since it was read.
async fn in_progress_or_gone(key: &TenantKey) -> laravel::Error {
    match row_of(key).await {
        Ok(Some(_)) => TenancyError::DeletionInProgress {
            key: key.to_string(),
        }
        .into_error(),
        Ok(None) => laravel::Error::msg(format!(
            "tenant `{key}`'s scheduled deletion changed while it was being rescheduled; try again"
        )),
        Err(error) => error,
    }
}

/// Cancel the tenant `key`'s scheduled deletion. Returns whether one was scheduled.
///
/// # Errors
///
/// [`TenancyError::DeletionInTenantScope`] inside a tenant scope, [`TenancyError::InvalidKey`]
/// for an invalid key, [`TenancyError::DeletionInProgress`] when a run has already claimed the
/// deletion, or the query's error.
pub async fn cancel(key: &str) -> laravel::Result<bool> {
    central_only()?;
    let key = TenantKey::parse(key)?;
    let stored = key.to_string();
    let deleted = Box::pin(tenancy::central(async move {
        TenantDeletion::query()
            .filter(TenantDeletion::tenant_key.eq(stored))
            .filter(TenantDeletion::started_at.is_null())
            .delete()
            .await
    }))
    .await?;
    if deleted > 0 {
        return Ok(true);
    }
    match row_of(&key).await? {
        Some(_) => Err(TenancyError::DeletionInProgress {
            key: key.to_string(),
        }
        .into_error()),
        None => Ok(false),
    }
}

/// The tenant `key`'s scheduled deletion, if it has one.
///
/// # Errors
///
/// [`TenancyError::DeletionInTenantScope`] inside a tenant scope, [`TenancyError::InvalidKey`]
/// for an invalid key, or the query's error.
pub async fn scheduled(key: &str) -> laravel::Result<Option<ScheduledDeletion>> {
    central_only()?;
    let key = TenantKey::parse(key)?;
    row_of(&key)
        .await?
        .map(ScheduledDeletion::try_from)
        .transpose()
}

/// Every scheduled deletion, soonest first.
///
/// # Errors
///
/// [`TenancyError::DeletionInTenantScope`] inside a tenant scope, or the query's error.
pub async fn all() -> laravel::Result<Vec<ScheduledDeletion>> {
    central_only()?;
    let rows = Box::pin(tenancy::central(async {
        TenantDeletion::query()
            .order_by(TenantDeletion::delete_after)
            .order_by(TenantDeletion::tenant_key)
            .get()
            .await
    }))
    .await?;
    rows.into_iter().map(ScheduledDeletion::try_from).collect()
}

/// What the application does to delete a tenant once its database is gone: delete its row and
/// anything else it keeps for the tenant. Register one as a service for `tenants:delete-due`.
///
/// The handler runs centrally, outside any tenant scope. It may run more than once for one
/// tenant (a run that fails after it is retried from the start), so deleting what's already gone
/// must succeed.
#[derive(Clone)]
pub struct TenantDeletions {
    handler: Arc<dyn Fn(TenantKey) -> BoxFuture<laravel::Result<()>> + Send + Sync>,
}

/// A boxed future.
type BoxFuture<T> = std::pin::Pin<Box<dyn Future<Output = T> + Send>>;

impl std::fmt::Debug for TenantDeletions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TenantDeletions")
    }
}

impl TenantDeletions {
    /// Delete each tenant with `handler`.
    pub fn new<F, Fut>(handler: F) -> Self
    where
        F: Fn(TenantKey) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = laravel::Result<()>> + Send + 'static,
    {
        Self {
            handler: Arc::new(move |key| Box::pin(handler(key))),
        }
    }
}

/// What [`delete_due`] did.
#[derive(Debug, Default)]
pub struct DeletionReport {
    /// The tenants deleted.
    pub deleted: Vec<TenantKey>,
    /// The tenants whose deletion failed, with why. Each stays claimed, and the next run after
    /// [`CLAIM_TIMEOUT`] tries it again.
    pub failed: Vec<(TenantKey, laravel::Error)>,
    /// The tenants whose deletion was withdrawn: their database isn't the one it was scheduled
    /// for. Nothing of theirs was touched. Schedule them again if they're to go too.
    pub withdrawn: Vec<TenantKey>,
}

/// What became of one claimed deletion.
enum Outcome {
    Deleted,
    Withdrawn,
}

/// Delete every tenant whose deletion is due, one at a time, as the module documentation
/// describes. A deletion cancelled, rescheduled or claimed by another run since it was read is
/// left alone.
///
/// # Errors
///
/// [`TenancyError::DeletionInTenantScope`] inside a tenant scope, or the error of reading the due
/// deletions. A failure deleting one tenant is in the report, not an error.
pub async fn delete_due(
    tenants: &Tenants,
    deletions: &TenantDeletions,
) -> laravel::Result<DeletionReport> {
    central_only()?;
    let mut report = DeletionReport::default();
    for row in due().await? {
        let key = TenantKey::parse(&row.tenant_key)?;
        // One tenant's failure, a panic in the application's code included, leaves the others to
        // be deleted: it would stop every later run at the same tenant.
        let deleting = AssertUnwindSafe(async {
            let Some(claimed) = claim(&row).await? else {
                return Ok(None);
            };
            delete_one(tenants, deletions, &key, &row, claimed)
                .await
                .map(Some)
        });
        let outcome = Box::pin(deleting.catch_unwind()).await;
        match outcome.unwrap_or_else(|_| Err(laravel::Error::msg("the deletion panicked"))) {
            Ok(None) => {}
            Ok(Some(Outcome::Deleted)) => report.deleted.push(key),
            Ok(Some(Outcome::Withdrawn)) => report.withdrawn.push(key),
            Err(error) => report.failed.push((key, error)),
        }
    }
    Ok(report)
}

/// Delete the tenant `key` now, as [`delete_due`] does one that's due, whatever it was scheduled
/// for. A failure leaves the deletion claimed, and the next run tries it again, or [`resume`]
/// does.
///
/// # Errors
///
/// What [`schedule`] returns, [`TenancyError::DeletionInProgress`] when a run has claimed the
/// deletion already, and the error that stopped this one.
pub async fn delete_now(
    tenants: &Tenants,
    deletions: &TenantDeletions,
    key: &str,
) -> laravel::Result<()> {
    let scheduled = schedule(tenants, key, std::time::Duration::ZERO).await?;
    let key = scheduled.key;
    if let Some(row) = row_of(&key).await?
        && let Some(claimed) = claim(&row).await?
    {
        return finish(tenants, deletions, &key, &row, claimed).await;
    }
    Err(TenancyError::DeletionInProgress {
        key: key.to_string(),
    }
    .into_error())
}

/// Go on with the tenant `key`'s deletion, which a run claimed and didn't finish, without waiting
/// for [`CLAIM_TIMEOUT`]. **Make sure no run is still at it**: two at once would both call the
/// handler. It starts again from the first step, as every retry does.
///
/// # Errors
///
/// [`TenancyError::DeletionInTenantScope`] inside a tenant scope, [`TenancyError::InvalidKey`]
/// for an invalid key, an error when no run has claimed a deletion of `key`, and the error that
/// stopped this one.
pub async fn resume(
    tenants: &Tenants,
    deletions: &TenantDeletions,
    key: &str,
) -> laravel::Result<()> {
    central_only()?;
    let key = TenantKey::parse(key)?;
    let Some(row) = row_of(&key).await?.filter(|row| row.started_at.is_some()) else {
        return Err(laravel::Error::msg(format!(
            "no deletion of tenant `{key}` has started, so there's none to go on with"
        )));
    };
    // Claimed afresh, so a scheduled run leaves it alone meanwhile.
    let (id, previous, now) = (row.id, row.started_at, now());
    let claimed = Box::pin(tenancy::central(async move {
        TenantDeletion::query()
            .filter(TenantDeletion::id.eq(id))
            .filter(TenantDeletion::started_at.eq(previous))
            .update()
            .started_at(Some(now))
            .await
    }))
    .await?;
    if claimed != 1 {
        return Err(TenancyError::DeletionInProgress {
            key: key.to_string(),
        }
        .into_error());
    }
    finish(tenants, deletions, &key, &row, now).await
}

/// [`delete_one`] for a deletion asked for by name, where a withdrawn one is an error.
async fn finish(
    tenants: &Tenants,
    deletions: &TenantDeletions,
    key: &TenantKey,
    row: &TenantDeletion,
    claimed: Timestamp,
) -> laravel::Result<()> {
    match delete_one(tenants, deletions, key, row, claimed).await? {
        Outcome::Deleted => Ok(()),
        Outcome::Withdrawn => Err(laravel::Error::msg(format!(
            "tenant `{key}` was removed, or provisioned again, after its deletion was scheduled, \
             so it wasn't deleted, and the schedule was withdrawn"
        ))),
    }
}

/// Whether `stored`, what the tenant's row holds now, is still the database `row` was scheduled
/// for. A deletion that had started may have cleared it already. Cleared by something else, the row
/// may be a new tenant's that isn't provisioned yet.
fn same_database(row: &TenantDeletion, stored: &StoredIdentity) -> bool {
    match (&row.database_identity, stored) {
        (None, _) | (_, StoredIdentity::Untracked) => true,
        (Some(scheduled), StoredIdentity::Stored(stored)) => scheduled == stored,
        (Some(_), StoredIdentity::NotStored) => row.started_at.is_some(),
    }
}

/// The deletions due now and not held by a live claim, soonest first.
///
/// # Errors
///
/// [`TenancyError::DeletionInTenantScope`] inside a tenant scope, or the query's error.
pub async fn due_now() -> laravel::Result<Vec<ScheduledDeletion>> {
    central_only()?;
    due()
        .await?
        .into_iter()
        .map(ScheduledDeletion::try_from)
        .collect()
}

async fn due() -> laravel::Result<Vec<TenantDeletion>> {
    let (now, stale) = claim_window()?;
    Box::pin(tenancy::central(async move {
        TenantDeletion::query()
            .filter(TenantDeletion::delete_after.le(now))
            .filter(TenantDeletion::started_at.is_null() | TenantDeletion::started_at.lt(stale))
            .order_by(TenantDeletion::delete_after)
            .order_by(TenantDeletion::tenant_key)
            .get()
            .await
    }))
    .await
}

/// Now, and the time before which a claim is stale.
fn claim_window() -> laravel::Result<(Timestamp, Timestamp)> {
    let now = now();
    let timeout = SignedDuration::try_from(CLAIM_TIMEOUT)
        .map_err(|error| laravel::Error::msg(error.to_string()))?;
    let stale = now
        .checked_sub(timeout)
        .map_err(|error| laravel::Error::msg(error.to_string()))?;
    Ok((now, stale))
}

/// Claim `row`'s deletion if it's still due and unclaimed (or its claim is stale): a
/// compare-and-set on the row, so of two runs only one claims it. Returns when it was claimed.
async fn claim(row: &TenantDeletion) -> laravel::Result<Option<Timestamp>> {
    let (now, stale) = claim_window()?;
    let (id, previous) = (row.id, row.started_at);
    let claimed = Box::pin(tenancy::central(async move {
        let unchanged = match previous {
            None => TenantDeletion::started_at.is_null(),
            Some(at) => TenantDeletion::started_at.eq(at) & TenantDeletion::started_at.lt(stale),
        };
        TenantDeletion::query()
            .filter(TenantDeletion::id.eq(id))
            .filter(TenantDeletion::delete_after.le(now))
            .filter(unchanged)
            .update()
            .started_at(Some(now))
            .await
    }))
    .await?;
    Ok((claimed == 1).then_some(now))
}

/// A claimed deletion, held by this run for as long as its row carries the time it was claimed.
struct Claim {
    id: i64,
    /// As the column holds it, which may be less precise than the clock. Locked for the whole of a
    /// renewal, so one beside another doesn't take its time for another run's.
    since: futures_util::lock::Mutex<Timestamp>,
}

impl Claim {
    /// The claim made on the deletion `id` at `claimed`, or `None` when it's another run's by now.
    async fn of(id: i64, claimed: Timestamp) -> laravel::Result<Option<Self>> {
        // The column may hold whole seconds.
        let ours =
            |at: &Timestamp| at.duration_since(claimed).abs() <= SignedDuration::from_secs(1);
        Ok(Self::stored(id).await?.filter(ours).map(|since| Self {
            id,
            since: futures_util::lock::Mutex::new(since),
        }))
    }

    async fn stored(id: i64) -> laravel::Result<Option<Timestamp>> {
        let row = Box::pin(tenancy::central(async move {
            TenantDeletion::query()
                .filter(TenantDeletion::id.eq(id))
                .use_write_connection()
                .first()
                .await
        }))
        .await?;
        Ok(row.and_then(|row| row.started_at))
    }

    /// Claim the deletion again from now. Returns `false` when another run has taken it over, or
    /// finished it: the key may be a new tenant's since.
    async fn renew(&self) -> laravel::Result<bool> {
        let mut since = self.since.lock().await;
        let (id, previous, now) = (self.id, *since, now());
        let renewed = Box::pin(tenancy::central(async move {
            TenantDeletion::query()
                .filter(TenantDeletion::id.eq(id))
                .filter(TenantDeletion::started_at.eq(previous))
                .update()
                .started_at(Some(now))
                .await
        }))
        .await?;
        let Some(stored) = Self::stored(id).await? else {
            return Ok(false);
        };
        if renewed != 1 {
            // MySQL counts the rows that changed, and the time may be the one that was there.
            return Ok(stored == previous);
        }
        *since = stored;
        Ok(true)
    }

    /// Fail unless the deletion is still this run's, and claim it again from now.
    async fn check(&self, key: &TenantKey) -> laravel::Result<()> {
        if self.renew().await? {
            Ok(())
        } else {
            Err(taken_over(key))
        }
    }

    /// Run `work`, claiming the deletion again every so often, and stop it once another run has
    /// taken the deletion over.
    async fn while_held<T>(
        &self,
        key: &TenantKey,
        work: impl Future<Output = laravel::Result<T>> + Send,
    ) -> laravel::Result<T> {
        let lost = Box::pin(async {
            loop {
                let every = __RENEW_EVERY_MS.load(std::sync::atomic::Ordering::Relaxed);
                tokio::time::sleep(std::time::Duration::from_millis(every)).await;
                // An error says nothing about the claim: the next round tries again.
                if let Ok(false) = self.renew().await {
                    return;
                }
            }
        });
        // Both are polled: `work` may hold the connection that renewing waits for.
        match futures_util::future::select(Box::pin(work), lost).await {
            Either::Left((done, _)) => done,
            Either::Right(((), _)) => Err(taken_over(key)),
        }
    }

    /// Delete the deletion's row, if it's still this run's.
    async fn forget(&self) -> laravel::Result<()> {
        let (id, since) = (self.id, *self.since.lock().await);
        Box::pin(tenancy::central(async move {
            TenantDeletion::query()
                .filter(TenantDeletion::id.eq(id))
                .filter(TenantDeletion::started_at.eq(since))
                .delete()
                .await
        }))
        .await
        .map(drop)
    }
}

fn taken_over(key: &TenantKey) -> laravel::Error {
    laravel::Error::msg(format!(
        "another run took over the deletion of tenant `{key}`, so this one stopped"
    ))
}

/// Carry out the deletion `row`, as it was before it was claimed, at `claimed`.
async fn delete_one(
    tenants: &Tenants,
    deletions: &TenantDeletions,
    key: &TenantKey,
    row: &TenantDeletion,
    claimed: Timestamp,
) -> laravel::Result<Outcome> {
    let Some(claim) = Claim::of(row.id, claimed).await? else {
        return Err(taken_over(key));
    };
    let steps = delete_claimed(tenants, deletions, key, row, &claim);
    let outcome = claim.while_held(key, steps).await?;
    claim.forget().await?;
    Ok(outcome)
}

async fn delete_claimed(
    tenants: &Tenants,
    deletions: &TenantDeletions,
    key: &TenantKey,
    row: &TenantDeletion,
    claim: &Claim,
) -> laravel::Result<Outcome> {
    let mode = crate::config::with_config(|config| config.mode)?;
    #[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
    if mode == Mode::Database
        && let Some(entry) = tenants.find(key).await?
    {
        if !same_database(row, entry.database_identity()) {
            return Ok(Outcome::Withdrawn);
        }
        // After the tenant was read: once another run is done, it may be a new one.
        claim.check(key).await?;
        // On the tenant's server: the default one, or the registered server it names.
        let report = Box::pin(crate::provisioning::deprovision(
            key,
            entry.placement(),
            entry.connection_name(),
            "tenants:delete-due",
            Some(tenants),
        ))
        .await?;
        // The database is gone but an account isn't: not deleted yet. The next run deprovisions
        // again, which drops what's left, before the handler deletes the row.
        if let Some(why) = report.mysql_user_left {
            return Err(laravel::Error::msg(format!(
                "tenant `{key}`'s database was dropped, but its database account wasn't: {why}"
            )));
        }
    }
    #[cfg(not(any(feature = "postgres", feature = "mysql", feature = "sqlite")))]
    let _ = (
        mode,
        tenants,
        same_database(row, &StoredIdentity::Untracked),
    );
    claim.check(key).await?;
    // In database-per-tenant mode the deprovision above already did this; in single-database
    // mode it's the only place.
    Box::pin(crate::workflows::forget_tenant(
        key,
        &format!("the tenant `{key}` was deleted"),
    ))
    .await?;
    claim.check(key).await?;
    let handled = (deletions.handler)(key.clone()).await;
    // This process's requests load the tenant again, and find none.
    crate::resolvers::forget(key);
    handled?;
    // Once the tenant is gone: `syncing::attach` may record a copy until then.
    crate::syncing::forget_gone(key).await?;
    Ok(Outcome::Deleted)
}

/// The rows [`delete_rows`] deleted from one table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeletedRows {
    /// The table.
    pub table: &'static str,
    /// How many of the tenant's rows were deleted from it.
    pub rows: u64,
}

/// In single-database mode, delete the tenant `key`'s rows from every table declared with
/// [`belongs_to_tenant!`](crate::belongs_to_tenant), in one transaction: all of them go, or none
/// does. Call it from the [`TenantDeletions`] handler, before deleting the tenant's own row.
///
/// Tables are emptied in an order their foreign keys allow, whatever order they were declared
/// in. A table another one still refers to is tried again once the others are done. MySQL checks a
/// table that refers to itself row by row, so its references are set to `NULL` first, and it can't be
/// emptied where they can't be. Returns each
/// table with how many rows were deleted, by table name. Deleting a tenant that has no rows left
/// succeeds.
///
/// It deletes with SQL, so no model hook runs. **It doesn't reach**:
///
/// - tables without a tenant column, such as a [`tenant_child!`](crate::tenant_child)'s. Give
///   their foreign key `ON DELETE CASCADE`: without it, a child still there makes this fail, and
///   without a foreign key at all its rows are left behind;
/// - tables with a tenant column that no model declares;
/// - rows written after it: stop the tenant's requests and jobs first. A foreign key from the
///   tenant column to the tenants' table makes the database refuse such a row once the tenant's
///   is gone.
///
/// ```no_run
/// use laravel_rust_tenancy::TenantKey;
/// use laravel_rust_tenancy::deletion::{TenantDeletions, delete_rows};
///
/// # fn example(app: &mut laravel::container::Registrar) {
/// app.instance(TenantDeletions::new(|key: TenantKey| async move {
///     delete_rows(key.as_str()).await?;
///     // Then the tenant's own row.
///     Ok(())
/// }));
/// # }
/// ```
///
/// # Errors
///
/// [`TenancyError::DeletionInTenantScope`] inside a tenant scope, [`TenancyError::InvalidKey`]
/// for an invalid key, an error in database-per-tenant mode, and the query's error, such as a
/// foreign key of a table this doesn't empty.
pub async fn delete_rows(key: &str) -> laravel::Result<Vec<DeletedRows>> {
    central_only()?;
    let key = TenantKey::parse(key)?;
    if crate::config::with_config(|config| config.mode)? != Mode::SingleDatabase {
        return Err(laravel::Error::msg(
            "`deletion::delete_rows` is for single-database mode; with a database per tenant, \
             `Tenants::deprovision` drops the tenant's database",
        ));
    }
    let tables: BTreeSet<(&'static str, &'static str)> =
        inventory::iter::<crate::models::__TenantTable>
            .into_iter()
            .filter_map(|table| Some((table.table, table.column?)))
            .collect();
    Box::pin(tenancy::central(async move {
        // With row-level security, only the tenant's own connection sees its rows.
        Box::pin(crate::rls::on_rows_of(&key, async {
            laravel::db::transaction(async |_| empty(&key, tables.into_iter().collect()).await)
                .await
        }))
        .await
    }))
    .await
}

/// The condition for `key`'s rows of `table`.
fn theirs(
    key: &TenantKey,
    table: &'static str,
    column: &'static str,
) -> laravel::Result<laravel::db::Condition> {
    Ok(
        match crate::models::scoped_predicate(table, column, key.as_str())? {
            Some(literal) => literal.into(),
            None => laravel::db::col(column).eq(key.to_string()),
        },
    )
}

/// On MySQL, set the columns in which `key`'s rows of `table` refer to others of the table to
/// `NULL`, where they can be.
async fn unlink(key: &TenantKey, table: &'static str, column: &'static str) -> laravel::Result<()> {
    let connection = laravel::db::default_connection()?;
    if connection.driver() != laravel::db::Driver::MySql {
        return Ok(());
    }
    let rows = connection
        .query(
            "SELECT DISTINCT k.COLUMN_NAME FROM information_schema.KEY_COLUMN_USAGE k \
             JOIN information_schema.COLUMNS c ON c.TABLE_SCHEMA = k.TABLE_SCHEMA \
             AND c.TABLE_NAME = k.TABLE_NAME AND c.COLUMN_NAME = k.COLUMN_NAME \
             WHERE k.TABLE_SCHEMA = DATABASE() AND k.TABLE_NAME = ? \
             AND k.REFERENCED_TABLE_SCHEMA = k.TABLE_SCHEMA \
             AND k.REFERENCED_TABLE_NAME = k.TABLE_NAME AND c.IS_NULLABLE = 'YES' \
             AND c.EXTRA NOT LIKE '%GENERATED%' AND k.COLUMN_NAME <> ?",
        )
        .bind(table)
        .bind(column)
        .select()
        .await?;
    for row in &rows {
        let name = row.try_get::<String>(0)?;
        laravel::db::table(table)
            .filter(theirs(key, table, column)?)
            .update(laravel::db::Values::new().set(name, None::<String>))
            .await?;
    }
    Ok(())
}

/// Delete `key`'s rows from each of `tables`, going around again for those a foreign key held
/// back, until none is left or a round empties none.
async fn empty(
    key: &TenantKey,
    mut tables: Vec<(&'static str, &'static str)>,
) -> laravel::Result<Vec<DeletedRows>> {
    for (table, column) in &tables {
        unlink(key, table, column).await?;
    }
    let mut deleted = Vec::new();
    while !tables.is_empty() {
        let mut held = Vec::new();
        let mut why = None;
        let count = tables.len();
        for (table, column) in tables {
            // In a savepoint: PostgreSQL refuses everything after an error in a transaction.
            let result = laravel::db::transaction(async |_| {
                let theirs = theirs(key, table, column)?;
                laravel::db::table(table).filter(theirs).delete().await
            })
            .await;
            match result {
                Ok(rows) => deleted.push(DeletedRows { table, rows }),
                Err(error) if laravel::db::is_foreign_key_violation(&error) => {
                    held.push((table, column));
                    why = Some(error);
                }
                Err(error) => {
                    return Err(error.context(format!("deleting tenant `{key}`'s `{table}` rows")));
                }
            }
        }
        if held.len() == count
            && let Some(error) = why
        {
            let names: Vec<&str> = held.iter().map(|(table, _)| *table).collect();
            return Err(error.context(format!(
                "tenant `{key}`'s rows are still referred to in: {}. Nothing was deleted",
                names.join(", ")
            )));
        }
        tables = held;
    }
    deleted.sort_by_key(|deleted| deleted.table);
    Ok(deleted)
}

// ---------------------------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------------------------

/// Schedule a tenant's deletion after a grace period.
#[derive(Debug, clap::Parser)]
#[command(name = "tenants:schedule-deletion")]
pub struct ScheduleDeletion {
    /// The tenant's key.
    #[arg(long = "tenant", value_name = "KEY")]
    tenant: String,
    /// Days of grace before it's due. Added to `--hours`; both zero makes it due at once.
    #[arg(long, default_value_t = 0)]
    days: u32,
    /// Hours of grace before it's due.
    #[arg(long, default_value_t = 0)]
    hours: u32,
}

#[command]
impl ScheduleDeletion {
    async fn handle(self, tenants: Inject<Tenants>, console: &mut Console) -> laravel::Result<u8> {
        let grace =
            std::time::Duration::from_hours(u64::from(self.days) * 24 + u64::from(self.hours));
        let scheduled = schedule(&tenants, &self.tenant, grace).await?;
        console.info(format!(
            "Tenant `{}` will be deleted after {} (run `tenants:delete-due` from the scheduler).",
            scheduled.key, scheduled.delete_after
        ));
        Ok(0)
    }
}

/// Cancel a tenant's scheduled deletion.
#[derive(Debug, clap::Parser)]
#[command(name = "tenants:cancel-deletion")]
pub struct CancelDeletion {
    /// The tenant's key.
    #[arg(long = "tenant", value_name = "KEY")]
    tenant: String,
}

#[command]
impl CancelDeletion {
    async fn handle(self, console: &mut Console) -> laravel::Result<u8> {
        if cancel(&self.tenant).await? {
            console.info(format!("Tenant `{}`'s deletion is cancelled.", self.tenant));
        } else {
            console.info(format!(
                "Tenant `{}` had no scheduled deletion.",
                self.tenant
            ));
        }
        Ok(0)
    }
}

/// Delete every tenant whose scheduled deletion is due.
///
/// Run it from the scheduler.
#[derive(Debug, clap::Parser)]
#[command(name = "tenants:delete-due")]
pub struct DeleteDueTenants {
    /// List the due tenants without deleting anything.
    #[arg(long)]
    dry_run: bool,
}

#[command]
impl DeleteDueTenants {
    async fn handle(self, tenants: Inject<Tenants>, console: &mut Console) -> laravel::Result<u8> {
        if self.dry_run {
            let due = due_now().await?;
            if due.is_empty() {
                console.info("No tenant is due for deletion.");
            }
            for deletion in due {
                console.line(format!(
                    "{} (due since {})",
                    deletion.key, deletion.delete_after
                ));
            }
            return Ok(0);
        }
        let Ok(deletions) = laravel::resolve::<TenantDeletions>().await else {
            console.error(
                "No `TenantDeletions` handler is registered: register one that deletes a tenant's row. Nothing was deleted.",
            );
            return Ok(1);
        };
        let report = delete_due(&tenants, &deletions).await?;
        for key in &report.deleted {
            console.line(format!("Deleted tenant `{key}`."));
        }
        for (key, error) in &report.failed {
            console.error(format!(
                "Tenant `{key}` wasn't fully deleted, and will be tried again: {error}"
            ));
        }
        for key in &report.withdrawn {
            console.line(format!(
                "Tenant `{key}` was removed, or provisioned again, after its deletion was scheduled: it wasn't deleted, and the schedule was withdrawn."
            ));
        }
        if report.deleted.is_empty() && report.failed.is_empty() && report.withdrawn.is_empty() {
            console.info("No tenant is due for deletion.");
        }
        Ok(u8::from(!report.failed.is_empty()))
    }
}

/// Delete one tenant now, without waiting for its scheduled time.
///
/// It does what `tenants:delete-due` does for a tenant that's due: drops its database and
/// account, then calls the application's `TenantDeletions` handler.
#[derive(Debug, clap::Parser)]
#[command(name = "tenants:delete")]
pub struct DeleteTenant {
    /// The tenant's key.
    #[arg(long = "tenant", value_name = "KEY")]
    tenant: String,
    /// Confirm deleting the tenant. Nothing is deleted without it.
    #[arg(long)]
    force: bool,
    /// Go on with a deletion that started and stopped. Make sure no other run is still at it.
    #[arg(long)]
    resume: bool,
}

#[command]
impl DeleteTenant {
    async fn handle(self, tenants: Inject<Tenants>, console: &mut Console) -> laravel::Result<u8> {
        if !self.force {
            console.error(format!(
                "Refusing to delete tenant `{}` without --force.",
                self.tenant
            ));
            return Ok(1);
        }
        let Ok(deletions) = laravel::resolve::<TenantDeletions>().await else {
            console.error(
                "No `TenantDeletions` handler is registered: register one that deletes a tenant's row. Nothing was deleted.",
            );
            return Ok(1);
        };
        if self.resume {
            resume(&tenants, &deletions, &self.tenant).await?;
        } else {
            delete_now(&tenants, &deletions, &self.tenant).await?;
        }
        console.line(format!("Deleted tenant `{}`.", self.tenant));
        Ok(0)
    }
}
