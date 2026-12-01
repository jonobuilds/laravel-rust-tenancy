//! HTTP middleware that sets the tenant for a request, or keeps routes central.
//!
//! Laravel attaches middleware by value:
//!
//! ```no_run
//! use laravel::routing::Router;
//! use laravel_tenancy::middleware::{EnsureCentral, InitializeTenancy};
//! use laravel_tenancy::resolvers::{SubdomainResolver, find_with};
//! use laravel_tenancy::{Tenant, TenantKey, tenancy};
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
use crate::resolvers::{TenantFinder, TenantResolver};
use crate::{TenancyError, TenantKey, Unresolved, tenancy};

/// Resolves the request's tenant and runs the rest of the stack as that tenant.
///
/// The resolver reads a key, and the finder loads the tenant. An invalid key, or one the finder
/// doesn't know, leaves the request unresolved, which responds `404 Not Found` by default. See
/// [`TenancyConfig::unresolved`](crate::TenancyConfig::unresolved) and
/// [`unresolved`](Self::unresolved).
///
/// ```
/// use laravel_tenancy::middleware::InitializeTenancy;
/// use laravel_tenancy::resolvers::{HeaderResolver, find_with};
/// use laravel_tenancy::{Tenant, TenantKey, Unresolved};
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

        self.finder.find(&key).await
    }
}

impl<R: TenantResolver, F: TenantFinder> Middleware for InitializeTenancy<R, F> {
    async fn handle(&self, request: Request, next: Next) -> laravel::Result<Response> {
        if let Some(tenant) = self.find(&request).await? {
            return tenancy::run(&tenant, next.run(request)).await;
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

/// Responds `404 Not Found` to requests for a central domain, for routes that only tenants
/// may reach.
///
/// The central domains are
/// [`TenancyConfig::central_domains`](crate::TenancyConfig::central_domains).
///
/// ```
/// use laravel::routing::Router;
/// use laravel_tenancy::middleware::PreventAccessFromCentralDomains;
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
        let host = request.host();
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
/// use laravel_tenancy::middleware::EnsureCentral;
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
        let host = request.host();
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
