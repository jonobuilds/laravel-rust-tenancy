//! HTTP middleware that sets the tenant for a request, or keeps routes central.
//!
//! Laravel attaches middleware by value:
//!
//! ```no_run
//! use laravel::routing::Router;
//! use laravel_rust_tenancy::middleware::{EnsureCentral, InitializeTenancy};
//! use laravel_rust_tenancy::resolvers::{SubdomainResolver, find_with};
//! use laravel_rust_tenancy::{Tenant, TenantKey, tenancy};
//!
//! #[derive(Clone)]
//! struct Team(String);
//!
//! impl Tenant for Team {
//!     fn tenant_key(&self) -> String { self.0.clone() }
//! }
//!
//! fn routes(route: &mut Router) {
//!     let teams = find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) });
//!
//!     route.middleware(InitializeTenancy::new(SubdomainResolver::new(), teams)).group(|route| {
//!         route.get("/dashboard", || async { tenancy::require_key() });
//!     });
//!
//!     route.middleware(EnsureCentral).group(|route| {
//!         route.get("/signup", || async { "Sign up" });
//!     });
//! }
//! ```

use laravel::http::{Middleware, Next, Request, Response};

use crate::config::with_config;
use crate::resolvers::{HostLookup, TenantFinder, TenantResolver};
use crate::{TenancyError, TenantKey, Unresolved, tenancy};

/// Resolves the request's tenant and runs the rest of the stack as that tenant.
///
/// The resolver reads a key, and the finder loads the tenant. An invalid key, or one the finder
/// doesn't know, leaves the request unresolved, which responds `404 Not Found` by default. See
/// [`TenancyConfig::unresolved`](crate::TenancyConfig::unresolved) and
/// [`unresolved`](Self::unresolved).
///
/// In database-per-tenant mode, a tenant that isn't ready gets
/// [`TenancyError::TenantNotReady`], and one in [maintenance](crate::maintenance) gets
/// [`TenancyError::TenantInMaintenance`], both `503` and both before the rest of the stack runs.
///
/// ```
/// use laravel_rust_tenancy::middleware::InitializeTenancy;
/// use laravel_rust_tenancy::resolvers::{HeaderResolver, find_with};
/// use laravel_rust_tenancy::{Tenant, TenantKey, Unresolved};
///
/// #[derive(Clone)]
/// struct Team(String);
///
/// impl Tenant for Team {
///     fn tenant_key(&self) -> String { self.0.clone() }
/// }
///
/// let middleware = InitializeTenancy::new(
///     HeaderResolver::new(),
///     find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) }),
/// )
/// .unresolved(Unresolved::Central);
/// ```
#[derive(Debug, Clone)]
pub struct InitializeTenancy<R, F> {
    resolver: R,
    finder: F,
    unresolved: Option<Unresolved>,
}

impl<R: TenantResolver, F: TenantFinder> InitializeTenancy<R, F> {
    /// Resolve keys with `resolver` and load tenants with `finder`.
    pub const fn new(resolver: R, finder: F) -> Self {
        Self {
            resolver,
            finder,
            unresolved: None,
        }
    }

    /// What an unresolved request gets on these routes, instead of
    /// [`TenancyConfig::unresolved`](crate::TenancyConfig::unresolved).
    #[must_use]
    pub const fn unresolved(mut self, unresolved: Unresolved) -> Self {
        self.unresolved = Some(unresolved);
        self
    }

    async fn find(&self, request: &Request) -> laravel::Result<Option<F::Tenant>> {
        let Some(key) = self.resolver.resolve(request).await? else {
            return Ok(None);
        };
        let Ok(key) = TenantKey::parse(key) else {
            return Ok(None);
        };

        crate::resolvers::find_exact(&self.finder, &key).await
    }
}

impl<R: TenantResolver, F: TenantFinder> Middleware for InitializeTenancy<R, F> {
    async fn handle(&self, request: Request, next: Next) -> laravel::Result<Response> {
        if let Some(tenant) = self.find(&request).await? {
            // A tenant in maintenance is refused inside its scope, before the rest of the stack.
            return tenancy::run(&tenant, async {
                crate::maintenance::refuse_if_down().await?;
                Ok(next.run(request).await)
            })
            .await?;
        }

        let unresolved = match self.unresolved {
            Some(unresolved) => unresolved,
            None => with_config(|config| config.unresolved)?,
        };
        match unresolved {
            Unresolved::Central => Ok(tenancy::central(next.run(request)).await),
            _ => Err(TenancyError::TenantNotFound.into_error()),
        }
    }
}

/// Identifies the tenant from the request's **`Origin`** header, for APIs called from a tenant's
/// own frontend, and runs the rest of the stack as that tenant. Attach it to the route groups
/// that need it: nothing else reads `Origin`.
///
/// **`Origin` identifies; it never authorises.** Browsers set it and page scripts can't change
/// it, but any other client (`curl`, a server, a script outside a browser) sends whatever it
/// likes. A request that says `Origin: https://acme.example.com` may come from anyone. Every
/// route behind this middleware must authenticate the caller and check they may act for the
/// tenant (a session bound with [`BindSessionToTenant`], an API token scoped to the tenant,
/// [`EnsureUserBelongsToTenant`](crate::auth::EnsureUserBelongsToTenant)), exactly as
/// with [`HeaderResolver`](crate::resolvers::HeaderResolver).
///
/// The `Origin` host goes through the same checks as a `Host`: [`normalize_host`](crate::resolvers::normalize_host),
/// the [central domains](crate::TenancyConfig::central_domains) (a central origin names no
/// tenant), the `lookup` (a [`SubdomainResolver`](crate::resolvers::SubdomainResolver) or
/// [`DomainResolver`](crate::resolvers::DomainResolver)), and key validation with reserved keys.
///
/// - **Never central.** A request with no `Origin`, `Origin: null`, a malformed one, a central
///   origin or an unknown tenant responds `404` ([`TenancyError::TenantNotFound`]), whatever
///   [`TenancyConfig::unresolved`](crate::TenancyConfig::unresolved) says.
/// - **`Origin` and `Host` must agree.** When the request's `Host` (read as
///   [`request_host`](crate::resolvers::request_host) reads it) names a tenant through the same
///   lookup, and it isn't the one `Origin` names, the request is refused with
///   [`TenancyError::OriginHostMismatch`] (`403`). A `Host` that names no tenant (an API host
///   such as `api.example.com`) is fine. Call
///   [`allow_host_tenant_mismatch`](Self::allow_host_tenant_mismatch) to let `Origin` win.
/// - More than one `Origin` header is `400` ([`TenancyError::AmbiguousHost`]).
/// - The response gets `Vary: Origin`, so a cache never serves one tenant's answer to another's
///   page.
///
/// A tenant that isn't ready or is in maintenance is refused as with [`InitializeTenancy`].
///
/// ```
/// use laravel::routing::Router;
/// use laravel_rust_tenancy::middleware::InitializeTenancyFromOrigin;
/// use laravel_rust_tenancy::resolvers::{SubdomainResolver, find_with};
/// use laravel_rust_tenancy::{Tenant, TenantKey, tenancy};
///
/// #[derive(Clone)]
/// struct Team(String);
///
/// impl Tenant for Team {
///     fn tenant_key(&self) -> String { self.0.clone() }
/// }
///
/// fn routes(route: &mut Router) {
///     let teams = find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) });
///     // `api.example.com`, called from pages on `acme.example.com`: the tenant is `acme`.
///     route
///         .middleware(InitializeTenancyFromOrigin::new(SubdomainResolver::new(), teams))
///         .group(|route| {
///             route.get("/api/whoami", || async { tenancy::require_key() });
///         });
/// }
/// ```
#[derive(Debug, Clone)]
pub struct InitializeTenancyFromOrigin<H, F> {
    hosts: H,
    finder: F,
    allow_host_mismatch: bool,
}

impl<H: HostLookup, F: TenantFinder> InitializeTenancyFromOrigin<H, F> {
    /// Identify tenants from `Origin` with `hosts`, and load them with `finder`.
    pub const fn new(hosts: H, finder: F) -> Self {
        Self {
            hosts,
            finder,
            allow_host_mismatch: false,
        }
    }

    /// Serve the tenant `Origin` names even when the `Host` names another. Only for an
    /// application whose tenants' pages call other tenants' hosts on purpose.
    #[must_use]
    pub const fn allow_host_tenant_mismatch(mut self) -> Self {
        self.allow_host_mismatch = true;
        self
    }

    /// The key `host` names through the lookup, or `None`: a central domain, an unknown host, or
    /// a key that fails validation (reserved ones included).
    async fn key_for(&self, host: &str) -> laravel::Result<Option<TenantKey>> {
        if host.is_empty() || with_config(|config| config.is_central_domain(host))? {
            return Ok(None);
        }
        Ok(self
            .hosts
            .key_for(host)
            .await?
            .and_then(|key| TenantKey::parse(key).ok()))
    }
}

impl<H: HostLookup, F: TenantFinder> Middleware for InitializeTenancyFromOrigin<H, F> {
    async fn handle(&self, request: Request, next: Next) -> laravel::Result<Response> {
        let origin = crate::resolvers::origin_host(&request)?;
        let key = match origin {
            Some(host) => self.key_for(&host).await?,
            None => None,
        };
        let Some(key) = key else {
            return Err(TenancyError::TenantNotFound.into_error());
        };
        if !self.allow_host_mismatch {
            let host = crate::resolvers::request_host(&request)?;
            if let Some(named) = self.key_for(&host).await?
                && named.as_str() != key.as_str()
            {
                return Err(TenancyError::OriginHostMismatch {
                    origin: key.to_string(),
                    host: named.to_string(),
                }
                .into_error());
            }
        }
        let Some(tenant) = crate::resolvers::find_exact(&self.finder, &key).await? else {
            return Err(TenancyError::TenantNotFound.into_error());
        };
        let mut response = tenancy::run(&tenant, async {
            crate::maintenance::refuse_if_down().await?;
            Ok::<_, laravel::Error>(next.run(request).await)
        })
        .await??;
        response.headers_mut().append(
            laravel::http::header::VARY,
            laravel::http::HeaderValue::from_static("origin"),
        );
        Ok(response)
    }
}

/// Responds `404 Not Found` to requests for a central domain, for routes that only tenants
/// may reach.
///
/// The central domains are
/// [`TenancyConfig::central_domains`](crate::TenancyConfig::central_domains).
///
/// ```
/// use laravel::routing::Router;
/// use laravel_rust_tenancy::middleware::PreventAccessFromCentralDomains;
///
/// fn routes(route: &mut Router) {
///     route.middleware(PreventAccessFromCentralDomains).group(|route| {
///         route.get("/app", || async { "Tenant app" });
///     });
/// }
/// ```
#[derive(Debug, Clone, Copy, Default)]
pub struct PreventAccessFromCentralDomains;

impl Middleware for PreventAccessFromCentralDomains {
    async fn handle(&self, request: Request, next: Next) -> laravel::Result<Response> {
        let host = crate::resolvers::request_host(&request)?;
        if with_config(|config| config.is_central_domain(&host))? {
            return Err(TenancyError::WrongDomain.into_error());
        }

        Ok(next.run(request).await)
    }
}

/// Keeps routes central: responds `404 Not Found` to requests for any host that isn't a central
/// domain, and runs the rest of the stack with tenancy suspended.
///
/// Fails closed: with no central domains configured, it responds `500` with
/// [`TenancyError::NoCentralDomains`].
///
/// ```
/// use laravel::routing::Router;
/// use laravel_rust_tenancy::middleware::EnsureCentral;
///
/// fn routes(route: &mut Router) {
///     route.middleware(EnsureCentral).group(|route| {
///         route.get("/signup", || async { "Sign up" });
///     });
/// }
/// ```
#[derive(Debug, Clone, Copy, Default)]
pub struct EnsureCentral;

impl Middleware for EnsureCentral {
    async fn handle(&self, request: Request, next: Next) -> laravel::Result<Response> {
        let host = crate::resolvers::request_host(&request)?;
        let (configured, central) = with_config(|config| {
            (
                !config.central_domains.is_empty(),
                config.is_central_domain(&host),
            )
        })?;
        if !configured {
            return Err(TenancyError::NoCentralDomains.into_error());
        }
        if !central {
            return Err(TenancyError::WrongDomain.into_error());
        }

        Ok(tenancy::central(next.run(request)).await)
    }
}

/// Binds the session to the tenant it was first used with, and rejects it anywhere else.
///
/// Without this, a session started on one tenant's host is accepted on every other tenant's
/// host. Laravel's session middleware runs outside `InitializeTenancy`, and one session store
/// (or, with the default `cookie` driver, one `APP_KEY`) serves every tenant. A user signed in to
/// tenant A could replay their session cookie on tenant B and be treated as signed in there, as
/// the user with the same ID in database-per-tenant mode.
///
/// On a session's first request, the middleware records the current tenant's key in the session,
/// or `null` for a central request. On every later request it compares. On a mismatch it
/// **invalidates the session** (clearing its data and giving it a new ID) and responds `403`
/// with [`TenancyError::SessionTenantMismatch`].
///
/// # Order
///
/// It reads the session and the tenant scope, so it must run **after** Laravel's `StartSession`
/// (in the `web` group) and **after** [`InitializeTenancy`] or [`EnsureCentral`], and **before**
/// anything that reads the signed-in user:
///
/// ```text
/// web group (StartSession) → InitializeTenancy → BindSessionToTenant → auth → handler
/// ```
///
/// Add it to central routes too, so that a tenant's session isn't accepted centrally. It fails
/// with a `500` rather than pass the request through unchecked when there's no session, such as on
/// a route outside the `web` group, and when neither [`InitializeTenancy`] nor [`EnsureCentral`]
/// ran before it ([`TenancyError::NoTenancyDecision`]).
///
/// ```no_run
/// use laravel::routing::Router;
/// use laravel_rust_tenancy::middleware::{BindSessionToTenant, InitializeTenancy};
/// use laravel_rust_tenancy::resolvers::{SubdomainResolver, find_with};
/// use laravel_rust_tenancy::{Tenant, TenantKey};
///
/// #[derive(Clone)]
/// struct Team(String);
///
/// impl Tenant for Team {
///     fn tenant_key(&self) -> String { self.0.clone() }
/// }
///
/// fn routes(route: &mut Router) {
///     let teams = find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) });
///
///     route
///         .middleware(InitializeTenancy::new(SubdomainResolver::new(), teams))
///         .middleware(BindSessionToTenant)
///         .group(|route| {
///             route.get("/dashboard", || async { "Dashboard" });
///         });
/// }
/// ```
#[derive(Debug, Clone, Copy, Default)]
pub struct BindSessionToTenant;

impl BindSessionToTenant {
    /// The session key that holds the tenant the session is bound to.
    pub const SESSION_KEY: &'static str = "_tenancy_tenant";
}

impl Middleware for BindSessionToTenant {
    async fn handle(&self, request: Request, next: Next) -> laravel::Result<Response> {
        // Without InitializeTenancy or EnsureCentral before it, every request looks central and
        // the binding would pass everything. Fail loudly instead.
        if !tenancy::scope_decided() {
            return Err(TenancyError::NoTenancyDecision.into_error());
        }
        let session = request.session()?.clone();
        let current = tenancy::current_key();

        if session.exists(Self::SESSION_KEY) {
            let bound = session.get::<Option<String>>(Self::SESSION_KEY).flatten();
            if bound != current {
                session.invalidate()?;
                return Err(TenancyError::SessionTenantMismatch.into_error());
            }
        } else {
            session.put(Self::SESSION_KEY, &current);
        }

        Ok(next.run(request).await)
    }
}
