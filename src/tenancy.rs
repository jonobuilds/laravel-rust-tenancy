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
//! Laravel shares one context between every task of a request, so it can't name every tenant
//! while scopes for several run at once. While the running scopes are nested in one chain, it's
//! the innermost one's key, or absent inside [`central`]. While two or more overlap, as a batch
//! run with `join_all` does, and once they've all ended, it's the value from before the first
//! started: it never names a scope that has ended, or one tenant while another runs beside it.
//! The [`tenant` span](self#the-tenant-span) names the right tenant throughout. Never read the tenant
//! from `laravel::context::get("tenant")`, and never use it to decide what data to touch. Use
//! [`current_key`], [`require_key`] or [`current`]. Queued jobs carry their tenant in their own
//! data, not in this value.
//!
//! # The `tenant` span
//!
//! Every tenant scope also runs in a `tracing` span named `tenant`, with the key in its `tenant`
//! field (target `laravel_rust_tenancy`, level `ERROR`, so a filter that keeps errors keeps it).
//! Unlike the context value, a span belongs to the work it wraps, so it stays right while several
//! tenants run at once: log lines, the errors Laravel reports at a handler's boundary, and
//! exported traces from a tenant's work carry its key. [`spawn`] and [`stream`] keep it.
//! [`central`] work inside a tenant scope keeps it too: it's done on that tenant's behalf. Errors
//! reported outside the scope, such as a middleware refusing to resolve a tenant, have none. A
//! reporter registered with `report_all` can also call [`current_key`]: reporters run in the
//! task that reports.
//!
//! # The language
//!
//! `laravel::lang::set_locale` changes the language of the whole request, command or job, which
//! would hand one tenant's language to the next. So every scope has a language of its own: it
//! starts in the language it's entered with, and a change made inside ends with the scope, also
//! when it ends with an error or a panic. Tenants running at once never share one. In a request,
//! the middleware that enters the scope carries the language the handler chose back to the
//! request, so its response, error page or streamed body is in that language.
//!
//! # Spawned tasks
//!
//! Raw `tokio::spawn` **and** `laravel::task::spawn` start a task without the tenant scope.
//! Use [`spawn`] instead.

#[cfg(feature = "ai")]
pub(crate) mod handover;

use std::any::{Any, type_name};
use std::future::Future;
use std::sync::Arc;

use laravel::context::{self, Context};
use laravel_workflow::context::Internals as _;
use tokio::task::JoinHandle;

use crate::config::with_config;
use crate::connections::{Lease, Purpose, TenantConnections};
use crate::single_guard::WriteKind;
use crate::{Mode, StoredIdentity, TenancyError, Tenant, TenantKey};

/// The context key that mirrors the current tenant.
const CONTEXT_KEY: &str = "tenant";

tokio::task_local! {
    static SCOPE: Scope;
}

/// What a task is running as.
#[derive(Clone)]
struct Scope {
    /// The tenant, or `None` for central work.
    tenant: Option<Arc<Current>>,
    /// The entry this scope holds in the context's [`Labels`], or `None` outside a Laravel
    /// application.
    label: Option<u64>,
}

/// The tenant a [`Scope`] runs as: one value for the key, the connection its queries must use,
/// and the mode it was entered in.
struct Current {
    key: TenantKey,
    tenant: Arc<dyn Any + Send + Sync>,
    /// Reads the tenant's [`Tenant::primary_domain`], whose type only the scope's maker knows.
    primary_domain: fn(&(dyn Any + Send + Sync)) -> Option<String>,
    /// The database identity the tenant value carried when the scope was entered.
    identity: StoredIdentity,
    /// In database-per-tenant mode, the tenant's connection, which must be the default
    /// connection whenever tenant-scoped code runs. `None` in single-database mode, or outside a
    /// Laravel application.
    connection: Option<String>,
    /// The mode the scope was entered in, or `None` outside a Laravel application.
    #[allow(dead_code)]
    mode: Option<Mode>,
    /// Keeps the tenant's connection registered for as long as anything holds this scope: the
    /// `run` itself, tasks from [`spawn`], and bodies from [`stream`].
    lease: Option<Lease>,
    /// Write tokens for the single-database write guard, at most one per task. A token
    /// authorises only the next statement its task runs, and only if that statement is the
    /// token's kind of write to the token's table. See [`authorise_write`].
    writes: std::sync::Mutex<Vec<WriteToken>>,
}

/// The current tenant's key and primary domain, for [`urls`](crate::urls).
pub(crate) fn current_host() -> laravel::Result<(TenantKey, Option<String>)> {
    let current = checked_scope()?.ok_or_else(|| TenancyError::NoTenant.into_error())?;
    Ok((
        current.key.clone(),
        (current.primary_domain)(&*current.tenant),
    ))
}

/// The current tenant's key, or `None` when no tenant is set.
///
/// ```
/// use laravel_rust_tenancy::tenancy;
///
/// assert_eq!(tenancy::current_key(), None);
/// ```
#[must_use]
pub fn current_key() -> Option<String> {
    current_scope().map(|current| current.key.as_str().to_owned())
}

/// The current tenant's key, **verified against the active connection**, or `None` for central
/// code.
///
/// Every tenant-scoped helper in the package goes through this check. [`current_key`] only
/// reads the scope; this also checks that the scope and the database connection agree:
///
/// - Inside a tenant scope in database-per-tenant mode, the default connection must be the
///   tenant's. The framework can reset the connection without the scope, for example when it runs
///   a job inline (`dispatch_sync`, the `sync` queue connection) or a queued listener in a fresh
///   context. Then this fails with [`TenancyError::ScopeConnectionMismatch`] instead of letting
///   tenant code read the central database.
/// - With no tenant in scope, the default connection must not be a tenant's. A task started
///   with `laravel::task::spawn` inside a tenant scope keeps the connection but loses the scope.
///   Then this fails with [`TenancyError::TenantConnectionWithoutTenant`] instead of treating
///   tenant work as central.
///
/// # Errors
///
/// As above.
///
/// ```
/// use laravel_rust_tenancy::tenancy;
///
/// assert_eq!(tenancy::checked_key()?, None);
/// # Ok::<_, laravel::Error>(())
/// ```
pub fn checked_key() -> laravel::Result<Option<String>> {
    Ok(checked_scope()?.map(|current| current.key.as_str().to_owned()))
}

/// The current tenant's key.
///
/// # Errors
///
/// Returns [`TenancyError::NoTenant`] when no tenant is set, including inside [`central`], and
/// the errors of [`checked_key`] when the scope and the active connection disagree.
///
/// ```
/// use laravel_rust_tenancy::{TenancyError, tenancy};
///
/// let error = tenancy::require_key().unwrap_err();
/// assert!(matches!(error.downcast_ref(), Some(TenancyError::NoTenant)));
/// ```
#[track_caller]
pub fn require_key() -> laravel::Result<String> {
    checked_key()?.ok_or_else(|| TenancyError::NoTenant.into_error())
}

/// The current tenant, as passed to [`run`].
///
/// # Errors
///
/// Returns [`TenancyError::NoTenant`] when no tenant is set,
/// [`TenancyError::WrongTenantType`] when the tenant isn't a `T`, and the errors of
/// [`checked_key`] when the scope and the active connection disagree.
///
/// ```
/// use laravel_rust_tenancy::{Tenant, tenancy};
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
    let current = checked_scope()?.ok_or_else(|| TenancyError::NoTenant.into_error())?;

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
/// valid. See [`TenantKey`]. In database-per-tenant mode, also returns an error without running
/// `future` when the tenant's connection can't be registered, for example when the template
/// connection is missing or [`Tenant::connection_name`] names a configured connection.
///
/// # Database per tenant
///
/// Inside a Laravel application in [`Mode::Database`], `run` registers the tenant's connection
/// on first use, copied from the template connection with the database name swapped, and runs
/// `future` with it as the default connection.
///
/// ```
/// use laravel_rust_tenancy::{Tenant, tenancy};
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
    run_as(tenant, Purpose::Request, future).await
}

/// [`run`] for `purpose`: provisioning may enter a tenant whose database isn't ready yet.
pub(crate) async fn run_as<T: Tenant, F: Future>(
    tenant: &T,
    purpose: Purpose,
    future: F,
) -> laravel::Result<F::Output> {
    // Boxed once here: below, the future is awaited in more than one branch and held across
    // the connection check, so inline it would be stored several times over, and scopes nested
    // inside each other would multiply that until a thread's stack overflows.
    let future = Box::pin(future);
    let key = TenantKey::parse(tenant.tenant_key())?;
    // In database-per-tenant mode, inside the tenant's server: the default one, or the
    // registered server `Tenant::database_server` names.
    let place = crate::placement::Placement::of(tenant, &key);
    // Also for a tenant with the default name on the default server, inside another tenant's.
    if (Context::current().is_some() && !place.is_standard())
        || crate::placement::is_set()
        || crate::servers::current().is_some()
    {
        return Box::pin(crate::placement::scoped(
            &place,
            Box::pin(run_in_server(tenant, key, purpose, future)),
        ))
        .await?;
    }
    run_in_server(tenant, key, purpose, future).await
}

/// [`run_as`] inside the tenant's server.
async fn run_in_server<T: Tenant, F: Future>(
    tenant: &T,
    key: TenantKey,
    purpose: Purpose,
    future: F,
) -> laravel::Result<F::Output> {
    let span = tenant_span(&key);
    let connection = match Context::current() {
        Some(_) => tenant_connection(tenant, &key, purpose).await?,
        None => None,
    };
    let mirror = Mirror::set(Some(key.as_str()));
    let mode = Context::current().and_then(|_| with_config(|config| config.mode).ok());
    let (name, lease) = connection.unzip();
    let scope = Scope {
        tenant: Some(Arc::new(Current {
            key,
            tenant: Arc::new(tenant.clone()),
            primary_domain: |tenant| tenant.downcast_ref::<T>().and_then(Tenant::primary_domain),
            identity: tenant.database_identity(),
            connection: name.clone(),
            mode,
            lease,
            writes: std::sync::Mutex::default(),
        })),
        label: mirror.as_ref().map(|mirror| mirror.entry),
    };
    let scoped = tracing::Instrument::instrument(SCOPE.scope(scope, future), span);

    Ok(in_own_language(async move {
        match name {
            Some(name) => laravel::db::using_connection(name, scoped).await,
            None => scoped.await,
        }
    })
    .await)
}

/// Run `future`, a scope's work, with a language of its own, which starts as the current one.
///
/// The language lives on the context, which every task of a request, command or job shares. So
/// the scope gets a copy of the context that differs only in where `set_locale` writes: the
/// caller's language is never touched, and there's nothing to restore, however `future` ends.
///
/// Entering a context also restores the default connection it was copied with, so the scope's
/// `using_connection` must be inside `future`.
async fn in_own_language<F: Future>(future: F) -> F::Output {
    match Context::current() {
        Some(context) => {
            let context = context.with_locale(Some(laravel::lang::locale()));
            #[cfg(feature = "ai")]
            let future = handover::without(future);
            context.scope(future).await
        }
        None => future.await,
    }
}

/// `future`, the rest of a request's stack, made to carry the language it ends in back to the
/// request. Call it outside the scope and await it inside.
///
/// A response is finished after the tenant's scope has ended: outer middleware, the error page
/// and a streamed body all run in the request's own context. A language the handler chose must
/// still apply to them, as it does without tenancy. It's carried when `future` is dropped, so
/// also after a panic or a timeout, and only if it changed.
pub(crate) fn carrying_language<F: Future>(future: F) -> impl Future<Output = F::Output> {
    let request = Context::current();
    async move {
        let _carried = request.zip(Context::current()).map(|(request, scope)| {
            let entered = scope.locale();
            CarryLanguage {
                request,
                scope,
                entered,
            }
        });
        future.await
    }
}

/// Sets the request's language to its scope's when dropped. See [`carrying_language`].
struct CarryLanguage {
    request: Context,
    scope: Context,
    entered: Option<String>,
}

impl Drop for CarryLanguage {
    fn drop(&mut self) {
        let left = self.scope.locale();
        if left != self.entered
            && let Some(left) = left
        {
            self.request.set_locale(left);
        }
    }
}

/// The span every tenant scope runs in: `tenant` with the key as its `tenant` field, so log
/// lines, reported errors and exported traces from the tenant's work carry the key, even while
/// several tenants run at once in one task.
///
/// It's an `ERROR`-level span so that a filter that lets errors through keeps it: an error
/// logged inside the scope is never left without its tenant.
fn tenant_span(key: &TenantKey) -> tracing::Span {
    tracing::error_span!(target: "laravel_rust_tenancy", "tenant", tenant = key.as_str())
}

/// In database-per-tenant mode, register the tenant's connection and lease it.
async fn tenant_connection<T: Tenant>(
    tenant: &T,
    key: &TenantKey,
    purpose: Purpose,
) -> laravel::Result<Option<(String, Lease)>> {
    let config = with_config(Clone::clone)?;
    if crate::rls::enabled(&config) {
        let connections: Arc<TenantConnections> =
            laravel::resolve::<TenantConnections>().await?.into();
        return Box::pin(connections.enter_rows(key, &config))
            .await
            .map(Some);
    }
    if config.mode != Mode::Database {
        return Ok(None);
    }

    let base = tenant.connection_name();
    let name = crate::connections::registered_name(&base, &config, purpose);
    for name in [&base, &name] {
        if laravel::config().database.connections.contains_key(name) {
            return Err(TenancyError::ConnectionNameTaken { name: name.clone() }.into_error());
        }
    }
    let connections: Arc<TenantConnections> = laravel::resolve::<TenantConnections>().await?.into();
    let stored = tenant.database_identity();
    crate::provisioning::require_identity(&config, key, &stored)?;
    // Boxed: first registration runs a query, and its future is large.
    let lease = Box::pin(connections.enter(&name, key, &config, purpose, &stored)).await?;

    Ok(Some((name, lease)))
}

/// The connection central work uses: the configured central connection, or the application's
/// configured default.
fn central_connection() -> Option<String> {
    Context::current()?;
    if with_config(crate::rls::enabled).ok()? {
        return Some(laravel::config().database.default.clone());
    }
    let configured = with_config(|config| (config.mode, config.central_connection.clone())).ok()?;
    match configured {
        (Mode::Database, Some(name)) => Some(name),
        (Mode::Database, None) => Some(laravel::config().database.default.clone()),
        _ => None,
    }
}

/// Run `future` with tenancy suspended, as the central application.
///
/// Inside `future`, [`current_key`] is `None` and tenant-scoped helpers fail. In
/// [`Mode::Database`], the default connection is the central connection again. The surrounding
/// tenant applies again when `future` finishes, panics or is dropped.
///
/// ```
/// use laravel_rust_tenancy::{Tenant, tenancy};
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
    // Boxed once, as in `run_as`: both branches below hold it.
    let future = Box::pin(future);
    let mirror = Mirror::set(None);
    let scoped = SCOPE.scope(
        Scope {
            tenant: None,
            label: mirror.as_ref().map(|mirror| mirror.entry),
        },
        future,
    );

    let connection = central_connection();
    in_own_language(async move {
        match connection {
            Some(name) => laravel::db::using_connection(name, scoped).await,
            None => scoped.await,
        }
    })
    .await
}

/// Run `lookup`, the application's code that finds the tenant, as central work when no scope is
/// entered yet and queries outside every scope are refused
/// ([`TenancyConfig::unscoped_connection`](crate::TenancyConfig::unscoped_connection)).
/// Otherwise it runs as it is.
pub(crate) async fn looking_up<F: Future>(lookup: F) -> F::Output {
    let refused = scope().is_none()
        && Context::current().is_some()
        && with_config(|config| config.unscoped_connection.is_some()).unwrap_or(false);
    if refused {
        central(lookup).await
    } else {
        lookup.await
    }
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
/// use laravel_rust_tenancy::tenancy;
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
    match scope() {
        Some(scope) => laravel::task::spawn(SCOPE.scope(scope, future)),
        None => laravel::task::spawn(future),
    }
}

/// The current tenant's key and stored database identity, checked as [`checked_key`] checks
/// them, for the crate's own use.
pub(crate) fn current_key_and_identity() -> laravel::Result<Option<(TenantKey, StoredIdentity)>> {
    Ok(checked_scope()?.map(|current| (current.key.clone(), current.identity.clone())))
}

/// The current tenant's validated key, for the crate's own use.
pub(crate) fn current_tenant_key() -> laravel::Result<Option<TenantKey>> {
    Ok(checked_scope()?.map(|current| current.key.clone()))
}

/// A write that a model hook or the package checked, waiting for its statement.
#[derive(Debug)]
pub(crate) struct WriteToken {
    id: u64,
    task: Option<tokio::task::Id>,
    table: String,
    kind: WriteKind,
}

static NEXT_WRITE_TOKEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Authorises one statement on one table for the single-database write guard, and removes the
/// authorisation when dropped if no statement used it.
///
/// [`authorise_write`] leaves a token for this task: the next statement the task runs consumes
/// it, whatever that statement is, and is allowed only if it's a write of the token's kind to the
/// token's table. A task holds at most one token, so authorising twice doesn't allow two
/// statements.
///
/// Dropping the guard removes every token this task was given while the guard was alive,
/// including tokens that model hooks left during the guarded operation, so nothing outlives an
/// operation that completed, failed or skipped its statement. A model hook returns before the
/// framework runs its statement, so it can't hold the guard: it calls
/// [`until_next_statement`](Self::until_next_statement) instead, and its token expires at the
/// task's next statement.
#[must_use = "dropping the guard removes the authorisation"]
pub(crate) struct WriteGuard {
    scope: Option<Arc<Current>>,
    task: Option<tokio::task::Id>,
    from: u64,
}

impl WriteGuard {
    /// Leave the token for the task's next statement, for a model hook that returns before the
    /// framework runs it.
    pub(crate) fn until_next_statement(mut self) {
        self.scope = None;
    }
}

impl Drop for WriteGuard {
    fn drop(&mut self) {
        if let Some(scope) = &self.scope {
            scope
                .writes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .retain(|token| token.task != self.task || token.id < self.from);
        }
    }
}

/// Authorise this task's next statement to be a write of `kind` to `table`, replacing any token
/// the task already holds. Outside a tenant scope there's nothing to authorise.
pub(crate) fn authorise_write(table: &str, kind: WriteKind) -> WriteGuard {
    let id = NEXT_WRITE_TOKEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let task = tokio::task::try_id();
    let scope = current_scope();
    if let Some(scope) = &scope {
        let mut writes = scope
            .writes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        writes.retain(|token| token.task != task);
        writes.push(WriteToken {
            id,
            task,
            table: table.to_ascii_lowercase(),
            kind,
        });
    }
    WriteGuard {
        scope,
        task,
        from: id,
    }
}

/// Take this task's token, if it holds one, for the statement about to run. Every statement the
/// guard sees calls this, so a token never outlives the statement after it.
pub(crate) fn take_write_token() -> Option<(String, WriteKind)> {
    let scope = current_scope()?;
    let task = tokio::task::try_id();
    let mut writes = scope
        .writes
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let index = writes.iter().position(|token| token.task == task)?;
    let token = writes.remove(index);
    Some((token.table, token.kind))
}

/// How many write tokens the current scope holds, on any task. For tests.
#[doc(hidden)]
#[must_use]
pub fn __write_tokens() -> usize {
    current_scope().map_or(0, |scope| {
        scope
            .writes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    })
}

/// Whether a tenant or central decision has been made for this task: [`run`] or [`central`]
/// is in effect.
pub(crate) fn scope_decided() -> bool {
    scope().is_some()
}

/// The current tenant scope's connection, checked as [`checked_key`] checks it: `None` outside a
/// tenant scope and in single-database mode.
pub(crate) fn current_connection() -> laravel::Result<Option<String>> {
    Ok(checked_scope()?.and_then(|current| current.connection.clone()))
}

/// Whether the tenant scope active on this task is the one whose connection is `connection`.
pub(crate) fn in_scope_of(connection: &str) -> bool {
    current_scope().is_some_and(|current| current.connection.as_deref() == Some(connection))
}

/// The registration the current tenant scope leased its connection from, on the registry's
/// clock: `None` outside a tenant scope and in single-database mode.
pub(crate) fn current_registration() -> Option<u64> {
    current_scope().and_then(|current| current.lease.as_ref().map(Lease::generation))
}

/// Whether a tenant scope is active on this task, whatever the connection.
pub(crate) fn in_tenant_scope() -> bool {
    current_scope().is_some()
}

/// The current tenant scope, checked against the active default connection. See
/// [`checked_key`].
fn checked_scope() -> laravel::Result<Option<Arc<Current>>> {
    let Some(current) = current_scope() else {
        if let Some(connection) = crate::connections::tenant_connection_in_use() {
            return Err(TenancyError::TenantConnectionWithoutTenant { connection }.into_error());
        }
        #[cfg(feature = "ai")]
        if handover::ended() {
            return Err(TenancyError::NoTenant.into_error());
        }
        return Ok(None);
    };

    if let Some(expected) = &current.connection
        && Context::current().is_some()
    {
        let actual = laravel::db::manager().default_connection_name();
        if actual != *expected {
            return Err(TenancyError::ScopeConnectionMismatch {
                key: current.key.to_string(),
                expected: expected.clone(),
                actual,
            }
            .into_error());
        }
    }
    Ok(Some(current))
}

/// Carry the current tenant scope into a streamed response body.
///
/// **A streamed body runs after the tenant scope has ended.** `InitializeTenancy` scopes the
/// handler, which only *builds* the response. Laravel polls a `Streamed`, `JsonStream`,
/// `EventStream` or `Download::stream` body later, after every middleware has returned, with no
/// tenant and the central connection. A plain model query inside an unwrapped stream reads the
/// **central** database and sends its rows to the tenant's client.
///
/// Wrap the stream in the handler, inside the scope:
///
/// ```no_run
/// use laravel::http::Streamed;
/// use laravel::stream::stream;
/// use laravel_rust_tenancy::tenancy;
///
/// async fn export() -> Streamed {
///     Streamed::new(tenancy::stream(stream! {
///         // Runs as the tenant, on its connection, on every poll.
///         yield "rows".to_owned();
///     }))
/// }
/// ```
///
/// The wrapper captures the tenant scope and the request's context (with its database
/// connection), and re-enters both around every poll. It also keeps the tenant's connection from
/// being evicted while the body streams. A cursor started in the handler (`Model::query().cursor()`)
/// already holds its connection, but wrapping it does no harm.
pub fn stream<S: laravel::stream::Stream>(stream: S) -> TenantStream<S> {
    TenantStream {
        inner: Box::pin(stream),
        scope: scope(),
        context: Context::current(),
        span: tracing::Span::current(),
    }
}

/// A stream that runs in the scope it was created in. See [`stream`].
#[must_use = "streams do nothing unless polled"]
pub struct TenantStream<S> {
    inner: std::pin::Pin<Box<S>>,
    scope: Option<Scope>,
    context: Option<Context>,
    /// The span the stream was created in: a tenant's, inside a tenant scope.
    span: tracing::Span,
}

impl<S> std::fmt::Debug for TenantStream<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenantStream").finish_non_exhaustive()
    }
}

impl<S: laravel::stream::Stream> laravel::stream::Stream for TenantStream<S> {
    type Item = S::Item;

    fn poll_next(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<S::Item>> {
        let this = self.get_mut();
        let _entered = this.span.enter();
        let inner = &mut this.inner;
        let next = std::future::poll_fn(|cx| inner.as_mut().poll_next(cx));

        match (this.scope.clone(), this.context.clone()) {
            (Some(scope), Some(context)) => {
                std::pin::pin!(context.scope(SCOPE.scope(scope, next))).poll(cx)
            }
            (Some(scope), None) => std::pin::pin!(SCOPE.scope(scope, next)).poll(cx),
            (None, Some(context)) => std::pin::pin!(context.scope(next)).poll(cx),
            (None, None) => std::pin::pin!(next).poll(cx),
        }
    }
}

/// The current scope: the task's own, or the one handed to it.
fn scope() -> Option<Scope> {
    let own = SCOPE.try_with(Clone::clone).ok();
    #[cfg(feature = "ai")]
    let own = own.or_else(handover::scope);
    own
}

/// The tenant of the current scope, if a tenant scope is current.
fn current_scope() -> Option<Arc<Current>> {
    scope()?.tenant
}

/// The entry the current scope holds in the context's [`Labels`], if any.
fn current_label_entry() -> Option<u64> {
    scope()?.label
}

/// The scopes running in one Laravel context, which decide its `tenant` log label.
///
/// Every task of a request or job shares one context, and so one label, while scopes entered
/// with [`run`] and [`central`] can overlap: a batch's tenants run at once with `join_all`, and
/// they end in any order. A scope that saved the label it found and put it back when it ended
/// would leave a finished tenant's key behind. So each scope holds an entry here, which records
/// the scope it was entered in, and the label is worked out again whenever one starts or ends:
///
/// - while the running scopes are nested in one chain, it's the innermost one's key (none for
///   central work);
/// - while two or more scopes overlap, and when none is left, it's the value from before the
///   first of them started.
///
/// So the label never names a scope that has ended, and never names one tenant while another
/// runs beside it.
#[derive(Default)]
struct Labels {
    /// The label before the first running scope started.
    base: Option<String>,
    /// Each running scope's entry: its ID, the entry of the scope it was entered in, and its key.
    /// IDs come from one counter for the whole process, so a parent inherited from another
    /// context's scope, such as a job run inline in a tenant's scope, never names one of these.
    entries: Vec<(u64, Option<u64>, Option<String>)>,
}

/// Numbers every scope's entry, across contexts.
static NEXT_ENTRY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl Labels {
    /// The label the running scopes call for.
    fn label(&self) -> Option<String> {
        let active = |id: u64| self.entries.iter().find(|(entry, _, _)| *entry == id);
        // The innermost of one chain: the entry with every other running entry among its
        // ancestors.
        let innermost = self.entries.iter().find(|(_, parent, _)| {
            let mut depth = 1;
            let mut next = *parent;
            // Bounded, so even a cycle among the entries can't spin.
            while let Some((_, parent, _)) = next.and_then(active) {
                if depth > self.entries.len() {
                    return false;
                }
                depth += 1;
                next = *parent;
            }
            depth == self.entries.len()
        });
        match innermost {
            Some((_, _, key)) => key.clone(),
            None => self.base.clone(),
        }
    }
}

/// Holds a scope's entry in the context's [`Labels`], and writes the label the running scopes
/// call for when the scope starts and when it ends. Outside a Laravel application it does
/// nothing.
struct Mirror {
    labels: Arc<RunningScopes>,
    entry: u64,
}

/// The context's [`Labels`], kept with the context, and shared by its clones, as one of its
/// locals.
#[derive(Default)]
struct RunningScopes(std::sync::Mutex<Labels>);

impl Mirror {
    fn set(key: Option<&str>) -> Option<Self> {
        // Synchronous, unlike `laravel::once`, so a scope's future doesn't grow: nested scopes
        // run deep in a task's stack.
        let labels = Context::current()?.local::<RunningScopes>();
        let parent = current_label_entry();
        let entry = {
            let mut running = labels
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if running.entries.is_empty() {
                running.base = context::get::<String>(CONTEXT_KEY);
            }
            let entry = NEXT_ENTRY.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            running
                .entries
                .push((entry, parent, key.map(str::to_owned)));
            write_context(running.label().as_deref());
            entry
        };

        Some(Self { labels, entry })
    }
}

impl Drop for Mirror {
    fn drop(&mut self) {
        let mut running = self
            .labels
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        running.entries.retain(|(entry, _, _)| *entry != self.entry);
        // A future dropped outside its context, such as when its runtime shuts down, has no
        // context left to write to.
        if Context::current().is_some() {
            write_context(running.label().as_deref());
        }
    }
}

fn write_context(key: Option<&str>) {
    match key {
        Some(key) => context::add(CONTEXT_KEY, key),
        None => context::forget(CONTEXT_KEY),
    }
}
