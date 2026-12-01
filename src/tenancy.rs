//! The current tenant, and running work as a tenant or centrally.
//!
//! The current tenant is a scope on the running async task, entered with [`run`] and suspended
//! with [`central`]. It is the only source of truth: tenant-scoped helpers read it, and fail with
//! [`TenancyError::NoTenant`] when it is absent.
//!
//! # The `tenant` context value is a log label only
//!
//! Inside a Laravel application, the scope also copies the tenant key into the context value
//! `tenant`, so log lines are labelled with it. **That value is a log label and nothing else.**
//! Laravel shares one context between every task of a request, so when a request runs scopes for
//! several tenants concurrently, the value shows whichever scope wrote last. Never read the tenant
//! from `laravel::context::get("tenant")`, and never use it to decide what data to touch. Use
//! [`current_key`], [`require_key`] or [`current`]. Queued jobs carry their tenant in their own
//! data, not in this value.
//!
//! # Spawned tasks
//!
//! Raw `tokio::spawn` **and** `laravel::task::spawn` start a task without the tenant scope.
//! Use [`spawn`] instead.

use std::any::{Any, type_name};
use std::future::Future;
use std::sync::Arc;

use laravel::context::{self, Context};
use tokio::task::JoinHandle;

use crate::{TenancyError, Tenant, TenantKey};

/// The context key that mirrors the current tenant.
const CONTEXT_KEY: &str = "tenant";

tokio::task_local! {
    static SCOPE: Scope;
}

/// What a task is running as.
#[derive(Clone)]
enum Scope {
    Tenant(Arc<Current>),
    Central,
}

/// The tenant a [`Scope::Tenant`] runs as.
struct Current {
    key: TenantKey,
    tenant: Arc<dyn Any + Send + Sync>,
}

/// The current tenant's key, or `None` when no tenant is set.
///
/// ```
/// use laravel_tenancy::tenancy;
///
/// assert_eq!(tenancy::current_key(), None);
/// ```
#[must_use]
pub fn current_key() -> Option<String> {
    current_scope().map(|current| current.key.as_str().to_owned())
}

/// The current tenant's key.
///
/// # Errors
///
/// Returns [`TenancyError::NoTenant`] when no tenant is set, including inside [`central`].
///
/// ```
/// use laravel_tenancy::{TenancyError, tenancy};
///
/// let error = tenancy::require_key().unwrap_err();
/// assert!(matches!(error.downcast_ref(), Some(TenancyError::NoTenant)));
/// ```
#[track_caller]
pub fn require_key() -> laravel::Result<String> {
    current_key().ok_or_else(|| TenancyError::NoTenant.into_error())
}

/// The current tenant, as passed to [`run`].
///
/// # Errors
///
/// Returns [`TenancyError::NoTenant`] when no tenant is set, and
/// [`TenancyError::WrongTenantType`] when the tenant isn't a `T`.
///
/// ```
/// use laravel_tenancy::{Tenant, tenancy};
///
/// #[derive(Clone, Debug, PartialEq)]
/// struct Team(String);
///
/// impl Tenant for Team {
///     fn tenant_key(&self) -> String { self.0.clone() }
/// }
///
/// # tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(async {
/// let acme = Team("acme".into());
/// let current = tenancy::run(&acme, async { tenancy::current::<Team>() }).await??;
///
/// assert_eq!(current, acme);
/// # Ok::<_, laravel::Error>(())
/// # }).unwrap();
/// ```
#[track_caller]
pub fn current<T: Tenant>() -> laravel::Result<T> {
    let current = current_scope().ok_or_else(|| TenancyError::NoTenant.into_error())?;

    current.tenant.downcast_ref::<T>().cloned().ok_or_else(|| {
        TenancyError::WrongTenantType {
            expected: type_name::<T>(),
        }
        .into_error()
    })
}

/// Run `future` as `tenant`.
///
/// The tenant stays current until `future` finishes, panics or is dropped, and the previous
/// scope applies again afterwards. Scopes nest, so a `run` inside another `run` switches tenant
/// for its own future only.
///
/// # Errors
///
/// Returns [`TenancyError::InvalidKey`] without running `future` when the tenant's key isn't
/// valid. See [`TenantKey`].
///
/// ```
/// use laravel_tenancy::{Tenant, tenancy};
///
/// #[derive(Clone)]
/// struct Team(&'static str);
///
/// impl Tenant for Team {
///     fn tenant_key(&self) -> String { self.0.into() }
/// }
///
/// # tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(async {
/// let key = tenancy::run(&Team("acme"), async { tenancy::current_key() }).await?;
/// assert_eq!(key.as_deref(), Some("acme"));
///
/// assert!(tenancy::run(&Team("not valid!"), async {}).await.is_err());
/// # Ok::<_, laravel::Error>(())
/// # }).unwrap();
/// ```
pub async fn run<T: Tenant, F: Future>(tenant: &T, future: F) -> laravel::Result<F::Output> {
    let key = TenantKey::parse(tenant.tenant_key())?;
    let _mirror = Mirror::set(Some(key.as_str()));
    let scope = Scope::Tenant(Arc::new(Current {
        key,
        tenant: Arc::new(tenant.clone()),
    }));

    Ok(SCOPE.scope(scope, future).await)
}

/// Run `future` with tenancy suspended, as the central application.
///
/// Inside `future`, [`current_key`] is `None` and tenant-scoped helpers fail. The surrounding
/// tenant applies again when `future` finishes, panics or is dropped.
///
/// ```
/// use laravel_tenancy::{Tenant, tenancy};
///
/// #[derive(Clone)]
/// struct Team(&'static str);
///
/// impl Tenant for Team {
///     fn tenant_key(&self) -> String { self.0.into() }
/// }
///
/// # tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(async {
/// tenancy::run(&Team("acme"), async {
///     assert_eq!(tenancy::central(async { tenancy::current_key() }).await, None);
///     assert_eq!(tenancy::current_key().as_deref(), Some("acme"));
/// })
/// .await?;
/// # Ok::<_, laravel::Error>(())
/// # }).unwrap();
/// ```
pub async fn central<F: Future>(future: F) -> F::Output {
    let _mirror = Mirror::set(None);

    SCOPE.scope(Scope::Central, future).await
}

/// Spawn a task that keeps the caller's tenant scope, with the caller's Laravel context.
///
/// This is [`laravel::task::spawn`] plus the tenant. Neither `laravel::task::spawn` nor
/// `tokio::spawn` carries the tenant on its own.
///
/// # Panics
///
/// Panics outside a Laravel application context, as `laravel::task::spawn` does.
///
/// ```no_run
/// use laravel_tenancy::tenancy;
///
/// # async fn example() -> laravel::Result<()> {
/// let key = tenancy::spawn(async { tenancy::require_key() }).await??;
/// # Ok(()) }
/// ```
#[track_caller]
pub fn spawn<F>(future: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    match SCOPE.try_with(Clone::clone) {
        Ok(scope) => laravel::task::spawn(SCOPE.scope(scope, future)),
        Err(_) => laravel::task::spawn(future),
    }
}

/// The tenant of the current scope, if a tenant scope is current.
fn current_scope() -> Option<Arc<Current>> {
    SCOPE
        .try_with(|scope| match scope {
            Scope::Tenant(current) => Some(Arc::clone(current)),
            Scope::Central => None,
        })
        .ok()
        .flatten()
}

/// Mirrors a scope's tenant into the Laravel context, and restores the previous value when
/// dropped. Outside a Laravel application it does nothing.
struct Mirror {
    previous: Option<String>,
}

impl Mirror {
    fn set(key: Option<&str>) -> Option<Self> {
        Context::current()?;
        let previous = context::get::<String>(CONTEXT_KEY);
        write_context(key);

        Some(Self { previous })
    }
}

impl Drop for Mirror {
    fn drop(&mut self) {
        // A future dropped outside its context, such as when its runtime shuts down, has no
        // context left to restore.
        if Context::current().is_some() {
            write_context(self.previous.as_deref());
        }
    }
}

fn write_context(key: Option<&str>) {
    match key {
        Some(key) => context::add(CONTEXT_KEY, key),
        None => context::forget(CONTEXT_KEY),
    }
}
