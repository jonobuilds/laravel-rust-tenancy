//! Queued jobs that run as the tenant they were dispatched for.
//!
//! The tenant travels in the job's **own data**, as a [`JobTenant`] field captured from the
//! dispatching scope. It does not travel in the job's context payload: Laravel shares one context
//! between every task of a request, so a request that dispatches jobs for several tenants at
//! once could stamp a job with another scope's tenant. The worker re-enters the tenant from the
//! field with the [`TenantAware`] job middleware.
//!
//! ```no_run
//! use laravel::queue::{Attempt, job};
//! use laravel_rust_tenancy::jobs::{JobTenant, TenantAware};
//! use laravel_rust_tenancy::resolvers::find_with;
//! use laravel_rust_tenancy::{Tenant, TenantKey, tenancy};
//!
//! #[derive(Clone)]
//! struct Team(String);
//!
//! impl Tenant for Team {
//!     fn tenant_key(&self) -> String { self.0.clone() }
//! }
//!
//! #[derive(laravel::queue::Queueable)]
//! pub struct SendInvoice {
//!     tenant: JobTenant,
//!     invoice_id: i64,
//! }
//!
//! #[job(name = "invoices.send", tries = 3)]
//! impl SendInvoice {
//!     fn middleware(&self) -> TenantAware<impl laravel_rust_tenancy::resolvers::TenantFinder> {
//!         TenantAware::new(&self.tenant, find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) }))
//!     }
//!
//!     async fn handle(self) -> laravel::Result<()> {
//!         // Runs as the dispatching tenant, on its database connection.
//!         let tenant = tenancy::require_key()?;
//!         Ok(())
//!     }
//! }
//!
//! # async fn dispatch() -> laravel::Result<()> {
//! // Inside a tenant scope, such as a request handled by `InitializeTenancy`:
//! SendInvoice { tenant: JobTenant::require()?, invoice_id: 7 }.dispatch().await?;
//! # Ok(()) }
//! ```
//!
//! # Model fields fail silently
//!
//! The worker reads a job's model fields from the database **before** any job middleware runs,
//! so on the central connection, outside the tenant scope. In database-per-tenant mode, a model
//! field silently loads the central row with the same key, if there is one, or the job is
//! silently deleted as "missing models". `TenantAware` can't detect model fields or prevent
//! either outcome. Store tenant models' **keys** in a tenant job, and load the rows in `handle`.

use std::future::Future;

use laravel::queue::{Attempt, Middleware, Next};
use serde::{Deserialize, Serialize};

use crate::resolvers::TenantFinder;
use crate::{TenancyError, TenantKey, tenancy};

/// The tenant a job was dispatched for, stored in the job's data.
///
/// Capture it when building the job with [`current`](Self::current) or
/// [`require`](Self::require), which read the package's own tenant scope, never the context.
/// It serialises as the tenant key, such as `"acme"`, or as `{"central":true}` for a central
/// job.
///
/// **A missing or `null` field fails to deserialise**, so the job fails rather than run
/// centrally. Laravel's `Queueable` derive decodes a missing field as `null`, which is why central
/// jobs aren't `null`: that way a payload that lost its tenant can't pass as central. A stored key
/// that fails [`TenantKey`] validation also fails.
///
/// ```
/// use laravel_rust_tenancy::jobs::JobTenant;
///
/// let central = JobTenant::current()?;
/// assert_eq!(central.key(), None);
/// assert_eq!(serde_json::to_string(&central).unwrap(), r#"{"central":true}"#);
///
/// let acme: JobTenant = serde_json::from_str("\"acme\"").unwrap();
/// assert_eq!(acme.key().map(|key| key.as_str()), Some("acme"));
///
/// assert!(serde_json::from_str::<JobTenant>("null").is_err());
/// assert!(serde_json::from_str::<JobTenant>("\"../etc\"").is_err());
/// assert!(serde_json::from_str::<JobTenant>(r#"{"central":false}"#).is_err());
/// # Ok::<_, laravel::Error>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Stored", into = "Stored")]
pub struct JobTenant(Option<TenantKey>);

/// How a [`JobTenant`] is stored.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Stored {
    Tenant(String),
    Central { central: bool },
}

impl JobTenant {
    /// The current tenant, or a central job when no tenant is set.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`tenancy::checked_key`]. In particular,
    /// [`TenancyError::TenantConnectionWithoutTenant`] when no tenant key is in scope but
    /// the default connection reaches a tenant's database. That happens in a task started with
    /// `laravel::task::spawn` inside a tenant scope, which keeps the tenant's connection but not
    /// the tenant. Recording a central job there would run tenant work centrally. Use
    /// [`tenancy::spawn`] instead.
    pub fn current() -> laravel::Result<Self> {
        Ok(Self(tenancy::current_tenant_key()?))
    }

    /// The current tenant, for jobs that must not run centrally.
    ///
    /// # Errors
    ///
    /// Returns [`TenancyError::NoTenant`] when no tenant is set.
    #[track_caller]
    pub fn require() -> laravel::Result<Self> {
        let tenant = Self::current()?;
        if tenant.0.is_none() {
            return Err(TenancyError::NoTenant.into_error());
        }
        Ok(tenant)
    }

    /// A job for the central application.
    #[must_use]
    pub const fn central() -> Self {
        Self(None)
    }

    /// The tenant key, or `None` for a central job.
    #[must_use]
    pub const fn key(&self) -> Option<&TenantKey> {
        self.0.as_ref()
    }

    /// Run `future` as this tenant, loading it with `finder`, or centrally for a central job.
    ///
    /// Use it where [`TenantAware`] can't reach: Laravel doesn't wrap a job's `failed` hook in
    /// job middleware, and batch and chain callbacks (`then`, `catch`, `finally`) have no
    /// middleware at all. Without it, they run with no tenant, on the central connection. Give
    /// callbacks a `JobTenant` field too.
    ///
    /// ```no_run
    /// use laravel::queue::{Batch, callback};
    /// use laravel_rust_tenancy::jobs::JobTenant;
    /// # use laravel_rust_tenancy::resolvers::TenantFinder;
    /// # fn teams() -> impl TenantFinder { laravel_rust_tenancy::resolvers::find_with(|_key| async { Ok(None::<Team>) }) }
    /// # #[derive(Clone)] struct Team;
    /// # impl laravel_rust_tenancy::Tenant for Team { fn tenant_key(&self) -> String { String::new() } }
    ///
    /// #[derive(laravel::queue::Queueable)]
    /// pub struct ImportFinished { tenant: JobTenant }
    ///
    /// #[callback(name = "imports.finished")]
    /// impl ImportFinished {
    ///     async fn then(self, _batch: &Batch) -> laravel::Result<()> {
    ///         self.tenant.scope(&teams(), async {
    ///             // Runs as the tenant, on its database.
    ///             Ok(())
    ///         })
    ///         .await?
    ///     }
    /// }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns the finder's error, [`TenancyError::TenantNotFound`] when the finder no longer
    /// knows the tenant, or an error from entering the tenant scope.
    pub async fn scope<F, Fut>(&self, finder: &F, future: Fut) -> laravel::Result<Fut::Output>
    where
        F: TenantFinder,
        Fut: Future,
    {
        let Some(key) = &self.0 else {
            return Ok(tenancy::central(future).await);
        };
        let tenant = crate::resolvers::find_exact(finder, key)
            .await?
            .ok_or_else(|| TenancyError::TenantNotFound.into_error())?;
        tenancy::run(&tenant, future).await
    }
}

impl TryFrom<Stored> for JobTenant {
    type Error = String;

    fn try_from(stored: Stored) -> Result<Self, Self::Error> {
        match stored {
            Stored::Tenant(key) => TenantKey::parse(&key)
                .map(|key| Self(Some(key)))
                .map_err(|error| error.to_string()),
            Stored::Central { central: true } => Ok(Self(None)),
            Stored::Central { central: false } => {
                Err("a central job is stored as {\"central\":true}".to_owned())
            }
        }
    }
}

impl From<JobTenant> for Stored {
    fn from(tenant: JobTenant) -> Self {
        match tenant.0 {
            Some(key) => Self::Tenant(key.into()),
            None => Self::Central { central: true },
        }
    }
}

/// Job middleware that runs the job as the tenant in its [`JobTenant`] field.
///
/// The finder loads the tenant by key in the worker, on the central connection. Then the rest of
/// the job runs inside [`tenancy::run`], with the tenant's database
/// connection in database-per-tenant mode. A central job runs inside
/// [`tenancy::central`]. The tenant is never read from the job's
/// context payload.
///
/// When the finder no longer knows the tenant, the job **fails for good** with
/// [`TenancyError::TenantNotFound`], without running and without retries. When the tenant is in
/// [maintenance](crate::maintenance), the job is **released** back onto its queue for the
/// maintenance's `retry_after` (60 seconds when unset), without running or failing; a release
/// counts as an attempt.
///
/// See the [module example](self).
pub struct TenantAware<F> {
    tenant: Option<TenantKey>,
    finder: F,
}

impl<F: TenantFinder> TenantAware<F> {
    /// Run the job as `tenant`, loading it with `finder`.
    pub fn new(tenant: &JobTenant, finder: F) -> Self {
        Self {
            tenant: tenant.0.clone(),
            finder,
        }
    }
}

impl<F> std::fmt::Debug for TenantAware<F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenantAware")
            .field("tenant", &self.tenant)
            .finish_non_exhaustive()
    }
}

impl<F: TenantFinder> Middleware for TenantAware<F> {
    async fn handle(self, attempt: &Attempt, next: Next) -> laravel::Result<()> {
        let Some(key) = self.tenant else {
            return tenancy::central(next.run()).await;
        };
        let Some(tenant) = crate::resolvers::find_exact(&self.finder, &key).await? else {
            attempt.fail(TenancyError::TenantNotFound.into_error());
            return Ok(());
        };

        tenancy::run(&tenant, async {
            // A tenant in maintenance: back onto the queue, neither run nor failed.
            if let Some(maintenance) = crate::maintenance::current().await? {
                let seconds = i64::try_from(maintenance.release_delay()).unwrap_or(60);
                attempt.release(laravel::time::ToSpan::seconds(seconds));
                return Ok(());
            }
            next.run().await
        })
        .await?
    }
}
