//! Lifecycle events: framework [events](laravel::event) the package dispatches when a tenant is
//! provisioned or deprovisioned, goes into or out of maintenance, or has its database account's
//! password rotated.
//! [`ImpersonationStarted`](crate::impersonation::ImpersonationStarted) and
//! [`ImpersonationEnded`](crate::impersonation::ImpersonationEnded) are lifecycle events too.
//!
//! Listen for them as for any event, with `#[listener]` or `events.listen(..)`:
//!
//! ```no_run
//! use laravel::event::{Event, listener};
//! use laravel_rust_tenancy::lifecycle::TenantProvisioned;
//!
//! #[listener]
//! pub async fn welcome(event: Event<TenantProvisioned>) -> laravel::Result<()> {
//!     tracing::info!(tenant = %event.tenant, database = %event.database, "tenant provisioned");
//!     Ok(())
//! }
//! ```
//!
//! # Listeners run centrally
//!
//! Every event is dispatched with tenancy suspended
//! ([`tenancy::central`]), whoever dispatched it: a listener's queries
//! go to the central database, and [`tenancy::current`] is `None`. A
//! listener that needs the tenant's own database opts in with [`as_tenant`], which loads the
//! tenant through the registered finder and enters its scope with every check a request gets
//! (identity, readiness), failing closed when it can't.
//!
//! # A failing listener never undoes the operation
//!
//! The events in this module are dispatched **after** the operation has finished: its locks
//! (the migration lock, and the tenant's own in the central `tenant_database_user_locks` table)
//! are released and its [database server](crate::servers) scope is left. So a listener can run
//! `tenants:db-users`, provision the tenant again or enter it without waiting on its own
//! operation's lock. A
//! listener's error is [reported](laravel::report) and logged, never returned: provisioning
//! still returns its report, `tenants:down` still succeeds. So a failing listener can't leave a
//! tenant half-provisioned or half-removed, and a caller never retries an operation that
//! already happened. A listener whose work must happen should be
//! [queued](laravel::event#queued-listeners) (the events derive `Queueable`) so the queue
//! retries it.
//!
//! (The impersonation events are different on purpose: an `ImpersonationStarted` listener that
//! fails **stops the sign-in**, so an audit trail that can't be written blocks impersonation.)
//!
//! # When each is dispatched
//!
//! | Event | Dispatched by |
//! |---|---|
//! | [`TenantProvisioned`] | `Tenants::provision`, `Tenants::provision_from_pending` (from the pool or not), `Tenants::resume_provisioning`, the `ProvisionTenant` job, `tenants:create-database --migrate` and `tenants:migrate`, when the run **made the tenant ready**: not for a tenant that was ready already, and not by `tenants:migrate-fresh` |
//! | [`TenantDeprovisioned`] | `Tenants::deprovision` and `tenants:drop-database`, after the identity is cleared and the database dropped (`dropped` is `false` when there was none) |
//! | [`TenantMaintenanceStarted`] | `maintenance::down` and `tenants:down`, also when a tenant already down gets a new message |
//! | [`TenantMaintenanceEnded`] | `maintenance::up` and `tenants:up`, only when the tenant was down |
//! | [`DatabaseAccountRotated`] | `tenants:db-users --rotate` (and `--repair`), after the new password is set, stored and logs in: a tenant's MySQL user, or its PostgreSQL login roles |
//!
//! Single-database mode has no provisioning or maintenance, so only the impersonation events
//! fire there.

use std::future::Future;
use std::sync::Arc;

use laravel::event::Event;
use laravel::queue::Queueable;

use crate::{StoredIdentity, TenancyError, TenantKey, Tenants, tenancy};

/// An event about one tenant, so a listener can [enter its scope](as_tenant).
pub trait TenantEvent: Send + Sync + 'static {
    /// The tenant's key, as the package validated it when it dispatched the event.
    fn tenant_key(&self) -> &str;

    /// The database identity the event was about, when it carries one: [`as_tenant`] refuses a
    /// tenant whose stored identity is no longer this one.
    fn database_identity(&self) -> Option<&str> {
        None
    }
}

/// A tenant's database was provisioned: created (or found), migrated and marked ready by this
/// run. See [the module](self) for when it's dispatched.
#[derive(Debug, Clone, Event, Queueable)]
#[non_exhaustive]
pub struct TenantProvisioned {
    /// The tenant's key.
    pub tenant: String,
    /// Its database's name.
    pub database: String,
    /// The [registered server](crate::servers) its database is on, `None` for the default.
    pub server: Option<String>,
    /// Whether this run created the database (`false` when it continued one that existed, or
    /// claimed one from the pool).
    pub created: bool,
    /// Whether the database came from the [pending pool](crate::pending).
    pub from_pool: bool,
    /// The tenant migrations this run ran, in order.
    pub migrated: Vec<String>,
    /// The identity its database's marker carries.
    pub identity: Option<String>,
}

/// A tenant was deprovisioned: its stored identity cleared and its database dropped.
#[derive(Debug, Clone, Event, Queueable)]
#[non_exhaustive]
pub struct TenantDeprovisioned {
    /// The tenant's key.
    pub tenant: String,
    /// Its database's name.
    pub database: String,
    /// The [registered server](crate::servers) its database was on, `None` for the default.
    pub server: Option<String>,
    /// Whether this run dropped the database: `false` when there was none.
    pub dropped: bool,
}

/// A tenant was put into maintenance, or its maintenance was updated.
#[derive(Debug, Clone, Event, Queueable)]
#[non_exhaustive]
pub struct TenantMaintenanceStarted {
    /// The tenant's key.
    pub tenant: String,
    /// The message shown while it's down.
    pub message: Option<String>,
    /// The `Retry-After` it sends, in seconds.
    pub retry_after: Option<u64>,
}

/// A tenant in maintenance was brought back up.
#[derive(Debug, Clone, Event, Queueable)]
#[non_exhaustive]
pub struct TenantMaintenanceEnded {
    /// The tenant's key.
    pub tenant: String,
}

/// A tenant's own database account was given a new password, which is stored and logs in: its
/// MySQL user, or on PostgreSQL the login role it now connects as. The password itself is never
/// in the event.
#[derive(Debug, Clone, Event, Queueable)]
#[non_exhaustive]
pub struct DatabaseAccountRotated {
    /// The tenant's key.
    pub tenant: String,
    /// The account the tenant now logs in as: the MySQL user's name, or the PostgreSQL login
    /// role's.
    pub account: String,
    /// The [registered server](crate::servers) the account is on, `None` for the default.
    pub server: Option<String>,
    /// Whether it was a repair (`--repair`, or a MySQL account that accepted an empty
    /// password): the previous password no longer logs in.
    pub repaired: bool,
}

macro_rules! tenant_events {
    ($($event:ty => $($field:ident).+;)*) => {$(
        impl TenantEvent for $event {
            fn tenant_key(&self) -> &str {
                &self.$($field).+
            }
        }
    )*};
}

impl TenantEvent for TenantProvisioned {
    fn tenant_key(&self) -> &str {
        &self.tenant
    }

    fn database_identity(&self) -> Option<&str> {
        self.identity.as_deref()
    }
}

tenant_events! {
    TenantDeprovisioned => tenant;
    TenantMaintenanceStarted => tenant;
    TenantMaintenanceEnded => tenant;
    DatabaseAccountRotated => tenant;
    crate::impersonation::ImpersonationStarted => impersonation.tenant;
    crate::impersonation::ImpersonationEnded => impersonation.tenant;
}

/// Run `work` as the event's tenant, for a listener that needs the tenant's own database. The
/// tenant is loaded through the registered finder, and the scope is entered as for a request:
/// its stored identity must match its database, and the database must be ready. When the event
/// carries a database identity ([`TenantProvisioned`]), the tenant's stored identity (when it
/// tracks one) and its database's marker must both still be exactly that one, so a queued
/// listener that runs after the tenant was deprovisioned and provisioned again under the same key
/// is refused, not run against the new database.
///
/// ```no_run
/// use laravel::event::{Event, listener};
/// use laravel_rust_tenancy::lifecycle::{self, TenantProvisioned};
///
/// #[listener]
/// pub async fn seed_settings(event: Event<TenantProvisioned>) -> laravel::Result<()> {
///     lifecycle::as_tenant(&*event, async {
///         // Queries here go to the tenant's database.
///         Ok(())
///     })
///     .await
/// }
/// ```
///
/// # Errors
///
/// [`TenancyError::TenantNotFound`] when the finder no longer knows the tenant, the errors of
/// entering its scope ([`TenancyError::TenantNotReady`] after
/// [`TenantDeprovisioned`], whose database is gone), [`TenancyError::StaleLifecycleEvent`] when
/// the stored identity is no longer the event's, and `work`'s error.
pub async fn as_tenant<E: TenantEvent + ?Sized>(
    event: &E,
    work: impl Future<Output = laravel::Result<()>> + Send + 'static,
) -> laravel::Result<()> {
    let key = TenantKey::parse(event.tenant_key())?;
    let tenants: Arc<Tenants> = laravel::resolve::<Tenants>().await?.into();
    let tenant = tenants
        .find(&key)
        .await?
        .ok_or_else(|| TenancyError::TenantNotFound.into_error())?;
    let stale = || {
        TenancyError::StaleLifecycleEvent {
            key: key.to_string(),
        }
        .into_error()
    };
    let expected = event.database_identity().map(str::to_owned);
    if let Some(expected) = &expected
        && tenant.database_identity().is_tracked()
        && !matches!(tenant.database_identity(), StoredIdentity::Stored(stored) if stored == expected)
    {
        return Err(stale());
    }
    let stale_inside = stale();
    tenant
        .run(async move {
            // Whether or not the tenant tracks its identity, the database it's on now must be
            // the event's: its marker carries the identity the event was dispatched with.
            if let Some(expected) = expected {
                let connection = laravel::db::default_connection()?.outside_transaction();
                let marker = crate::provisioning::marker(&connection).await?;
                if marker.identity.as_deref() != Some(expected.as_str()) {
                    return Err(stale_inside);
                }
            }
            work.await
        })
        .await
}

/// Dispatch a lifecycle event centrally, after its operation finished: a listener's error is
/// reported and logged, never returned.
pub(crate) async fn announce<E: Send + Sync + 'static>(event: E) {
    let name = std::any::type_name::<E>();
    if let Err(error) = Box::pin(tenancy::central(laravel::event::dispatch(event))).await {
        tracing::error!(
            target: "laravel_rust_tenancy",
            event = name,
            %error,
            "a tenant lifecycle listener failed; the operation itself completed"
        );
        laravel::report(error);
    }
}
