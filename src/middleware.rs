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
        let Some(key) = tenancy::looking_up(self.resolver.resolve(request)).await? else {
            return Ok(None);
        };
        let Ok(key) = TenantKey::parse(key) else {
            return Ok(None);
        };

        crate::resolvers::find_for_request(&self.finder, &key).await
    }
}

impl<R: TenantResolver, F: TenantFinder> Middleware for InitializeTenancy<R, F> {
    async fn handle(&self, request: Request, next: Next) -> laravel::Result<Response> {
        crate::login::remember_session_of(&request);
        if let Some(tenant) = self.find(&request).await? {
            refuse_earlier_session(&request, &crate::Tenant::tenant_key(&tenant))?;
            // A tenant in maintenance is refused inside its scope, before the rest of the stack.
            let rest = tenancy::carrying_language(async {
                crate::maintenance::refuse_if_down().await?;
                Ok(next.run(request).await)
            });
            return entered(&tenant, tenancy::run(&tenant, rest).await)?;
        }

        let unresolved = match self.unresolved {
            Some(unresolved) => unresolved,
            None => with_config(|config| config.unresolved)?,
        };
        match unresolved {
            Unresolved::Central => {
                let rest = tenancy::carrying_language(next.run(request));
                Ok(tenancy::central(rest).await)
            }
            _ => Err(TenancyError::TenantNotFound.into_error()),
        }
    }
}

/// With tenants' sessions in their own databases, refuse a session that started before the tenant
/// `key` was known: it's from another database, and would be written back there.
fn refuse_earlier_session(request: &Request, key: &str) -> laravel::Result<()> {
    if with_config(|config| config.sessions_in_tenant_database)?
        && request.session().is_ok()
        && tenancy::current_key().as_deref() != Some(key)
    {
        return Err(TenancyError::SessionStartedBeforeTenancy.into_error());
    }
    Ok(())
}

/// What entering `tenant`'s scope gave. A tenant that was refused is forgotten by the finders
/// that [remember](crate::resolvers::remember) it: its row may have changed since it was loaded,
/// and the next request loads it again.
fn entered<T: crate::Tenant, R>(tenant: &T, entered: laravel::Result<R>) -> laravel::Result<R> {
    if entered.is_err()
        && let Ok(key) = TenantKey::parse(tenant.tenant_key())
    {
        crate::resolvers::forget(&key);
    }
    entered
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
        Ok(tenancy::looking_up(self.hosts.key_for(host))
            .await?
            .and_then(|key| TenantKey::parse(key).ok()))
    }
}

impl<H: HostLookup, F: TenantFinder> Middleware for InitializeTenancyFromOrigin<H, F> {
    async fn handle(&self, request: Request, next: Next) -> laravel::Result<Response> {
        crate::login::remember_session_of(&request);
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
        let Some(tenant) = crate::resolvers::find_for_request(&self.finder, &key).await? else {
            return Err(TenancyError::TenantNotFound.into_error());
        };
        refuse_earlier_session(&request, key.as_str())?;
        let rest = tenancy::carrying_language(async {
            crate::maintenance::refuse_if_down().await?;
            Ok::<_, laravel::Error>(next.run(request).await)
        });
        let mut response = entered(&tenant, tenancy::run(&tenant, rest).await)??;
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

        crate::login::remember_session_of(&request);
        let rest = tenancy::carrying_language(next.run(request));
        Ok(tenancy::central(rest).await)
    }
}

/// The framework's remember-me cookie. Private there: `tests/api_auth.rs` checks it's this one.
const REMEMBER_COOKIE: &str = "remember_web";

/// The rest of a request that has no session, such as one with a bearer token on a route with
/// `stateful_api()`, without the cookies that would sign a browser in. If a `StartSession` still
/// comes, it finds a guest: the request fails, since that session would never be bound.
async fn without_session(request: Request, next: Next) -> laravel::Result<Response> {
    let names = [
        laravel::config().session.cookie.clone(),
        REMEMBER_COOKIE.to_owned(),
    ];
    let mut http = request.into_http();
    rewrite_request_cookies(http.headers_mut(), |name| {
        if names.iter().any(|dropped| dropped == name) {
            CookieFate::Drop
        } else {
            CookieFate::Keep
        }
    });
    let response = next.run(Request::from_http(http)).await;
    if response
        .extensions()
        .get::<laravel::session::Session>()
        .is_some()
    {
        return Err(TenancyError::SessionStartedAfterBinding.into_error());
    }
    Ok(response)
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
/// with a `500` rather than pass the request through unchecked when neither [`InitializeTenancy`]
/// nor [`EnsureCentral`] ran before it ([`TenancyError::NoTenancyDecision`]), and when a session
/// starts after it ([`TenancyError::SessionStartedAfterBinding`]).
///
/// # API routes
///
/// With Laravel's `stateful_api()`, routes in the `api` group sign a browser in with its session,
/// so they need this middleware as well. The application refuses to boot without it
/// ([`TenancyError::UnboundStatefulApi`]). A request without a session, such as one with a bearer
/// token, passes through: there's nothing to bind.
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
        let Ok(session) = request.session().cloned() else {
            return without_session(request, next).await;
        };
        crate::login::remember_session(&session);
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

/// Gives each tenant its own session cookie, so one browser keeps a separate session for each
/// tenant instead of one session that [`BindSessionToTenant`] refuses on every other tenant.
///
/// The framework's session cookie has one name for every request, set in the configuration.
/// Under one host or a shared `SESSION_DOMAIN`, as with path, header or query tenancy, or
/// subdomains with a cookie domain covering them all, every tenant then reads and overwrites the
/// same cookie. This middleware renames it per tenant on the way in and out: tenant `acme`'s
/// browser holds `{cookie}_acme`, which the rest of the stack sees under the configured name. It
/// does the same for `XSRF-TOKEN`, and for any cookie added with [`also`](Self::also).
///
/// Add it to the start of the `web` group, so it runs before `EncryptCookies` and `StartSession`,
/// with the resolver and finder your tenant routes use:
///
/// ```no_run
/// use laravel::Application;
/// use laravel_rust_tenancy::middleware::ScopeSessionCookies;
/// use laravel_rust_tenancy::resolvers::{PathResolver, find_with};
/// use laravel_rust_tenancy::{Tenant, TenantKey};
///
/// #[derive(Clone)]
/// struct Team(String);
///
/// impl Tenant for Team {
///     fn tenant_key(&self) -> String { self.0.clone() }
/// }
///
/// let teams = find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) });
///
/// Application::configure().with_middleware(move |middleware, _config| {
///     middleware.web(|web| {
///         web.prepend(ScopeSessionCookies::new(PathResolver, teams));
///     });
/// });
/// ```
///
/// - On a request the resolver gives the key of a tenant the finder knows, `{cookie}_{key}` is passed on as
///   `{cookie}`, and a `{cookie}` the browser sent unscoped is dropped, so a central session
///   never reaches a tenant's routes. The response's `{cookie}` is sent back as `{cookie}_{key}`.
/// - On a request with no tenant key, an invalid one, or one no tenant has, nothing is renamed:
///   central routes keep the configured names, and never see a tenant's cookies. With
///   [`PathResolver`](crate::resolvers::PathResolver), central paths such as `/login` read as
///   keys, and the finder is what keeps them central.
/// - The cookies stay encrypted under the configured name, so the framework is unchanged. It
///   **doesn't replace [`BindSessionToTenant`]**: a browser could send one tenant's cookie under
///   another's name, and the binding still refuses it.
///
/// The resolver and finder run again here, before the session starts, as well as in
/// [`InitializeTenancy`]. A resolver or finder that fails fails the request.
#[derive(Debug, Clone)]
pub struct ScopeSessionCookies<R, F> {
    resolver: R,
    finder: F,
    names: Vec<String>,
}

impl<R: TenantResolver, F: TenantFinder> ScopeSessionCookies<R, F> {
    /// Scope the session cookie and `XSRF-TOKEN` by the key `resolver` gives, for tenants
    /// `finder` knows.
    pub fn new(resolver: R, finder: F) -> Self {
        Self {
            resolver,
            finder,
            names: vec!["XSRF-TOKEN".to_owned()],
        }
    }

    /// Scope the cookie `name` too.
    #[must_use]
    pub fn also(mut self, name: impl Into<String>) -> Self {
        self.names.push(name.into());
        self
    }
}

impl<R: TenantResolver, F: TenantFinder> Middleware for ScopeSessionCookies<R, F> {
    async fn handle(&self, request: Request, next: Next) -> laravel::Result<Response> {
        let key = tenancy::looking_up(self.resolver.resolve(&request))
            .await?
            .and_then(|key| TenantKey::parse(key).ok());
        let known = match &key {
            Some(key) => crate::resolvers::find_for_request(&self.finder, key)
                .await?
                .is_some(),
            None => false,
        };
        let (Some(key), true) = (key, known) else {
            return Ok(next.run(request).await);
        };
        let mut names = vec![laravel::config().session.cookie.clone()];
        names.extend(self.names.iter().cloned());

        let mut http = request.into_http();
        scope_request_cookies(http.headers_mut(), &names, key.as_str());
        let mut response = next.run(Request::from_http(http)).await;
        scope_response_cookies(response.headers_mut(), &names, key.as_str());
        Ok(response)
    }
}

/// `{name}_{key}`: a scoped cookie's name.
fn scoped(name: &str, key: &str) -> String {
    format!("{name}_{key}")
}

/// Pass each `{name}_{key}` cookie on as `{name}`, and drop each unscoped `{name}`.
fn scope_request_cookies(
    headers: &mut laravel::http::header::HeaderMap,
    names: &[String],
    key: &str,
) {
    rewrite_request_cookies(headers, |name| {
        if names.iter().any(|scoped_name| scoped_name == name) {
            return CookieFate::Drop;
        }
        match names.iter().find(|base| scoped(base, key) == name) {
            Some(base) => CookieFate::Rename(base),
            None => CookieFate::Keep,
        }
    });
}

/// What [`rewrite_request_cookies`] does with a cookie.
enum CookieFate<'a> {
    Keep,
    Drop,
    Rename(&'a str),
}

/// Pass on the request's cookies as `fate` says, by their names as the framework reads them: it
/// trims a name and decodes its `%XX`, so `laravel%5Fsession` is the session cookie too.
fn rewrite_request_cookies<'a>(
    headers: &mut laravel::http::header::HeaderMap,
    fate: impl Fn(&str) -> CookieFate<'a>,
) {
    let mut kept = Vec::new();
    for value in headers.get_all(laravel::http::header::COOKIE) {
        let Ok(value) = value.to_str() else {
            continue;
        };
        for pair in value.split(';') {
            let pair = pair.trim();
            if pair.is_empty() {
                continue;
            }
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            // A name that doesn't decode isn't one the framework would read as another.
            let read = crate::connections::percent_decode(name.trim());
            match fate(read.as_deref().unwrap_or(name)) {
                CookieFate::Keep => kept.push(pair.to_owned()),
                CookieFate::Drop => {}
                CookieFate::Rename(to) => kept.push(format!("{to}={value}")),
            }
        }
    }
    headers.remove(laravel::http::header::COOKIE);
    if !kept.is_empty()
        && let Ok(value) = laravel::http::header::HeaderValue::try_from(kept.join("; "))
    {
        headers.insert(laravel::http::header::COOKIE, value);
    }
}

/// Send each `Set-Cookie` for `{name}` as `{name}_{key}`.
fn scope_response_cookies(
    headers: &mut laravel::http::header::HeaderMap,
    names: &[String],
    key: &str,
) {
    let cookies: Vec<laravel::http::header::HeaderValue> = headers
        .get_all(laravel::http::header::SET_COOKIE)
        .iter()
        .cloned()
        .collect();
    if cookies.is_empty() {
        return;
    }
    headers.remove(laravel::http::header::SET_COOKIE);
    for cookie in cookies {
        let renamed = cookie.to_str().ok().and_then(|text| {
            let (name, rest) = text.split_once('=')?;
            let name = name.trim();
            let read = crate::connections::percent_decode(name);
            let read = read.as_deref().unwrap_or(name);
            names
                .iter()
                .any(|base| base == read)
                .then(|| format!("{}={rest}", scoped(name, key)))
        });
        let value = renamed
            .and_then(|text| laravel::http::header::HeaderValue::try_from(text).ok())
            .unwrap_or(cookie);
        headers.append(laravel::http::header::SET_COOKIE, value);
    }
}

/// Redirects a tenant's requests to its [primary domain](crate::Tenant::primary_domain), so
/// every page of the tenant is served from one host.
///
/// Add it among the tenant routes, after [`InitializeTenancy`], naming the application's tenant
/// type:
///
#[cfg_attr(feature = "default-tenant", doc = "```no_run")]
#[cfg_attr(not(feature = "default-tenant"), doc = "```ignore")]
/// use laravel::routing::Router;
/// use laravel_rust_tenancy::default_tenant::{TenantRecord, TenantRecords};
/// use laravel_rust_tenancy::middleware::{InitializeTenancy, RedirectToPrimaryDomain};
/// use laravel_rust_tenancy::resolvers::{DomainResolver, SubdomainResolver};
///
/// fn routes(route: &mut Router) {
///     route
///         .middleware(InitializeTenancy::new(SubdomainResolver::new(), TenantRecords))
///         .middleware(RedirectToPrimaryDomain::<TenantRecord>::new().except("/.well-known/"))
///         .group(|route| {
///             route.get("/dashboard", || async { "Dashboard" });
///         });
/// }
/// ```
///
/// - **A tenant without a primary domain**, and a request already on it, pass through.
/// - **A `GET` or `HEAD` request on any other host** is redirected to the same path and query on
///   the primary domain, with `302 Found`, or `301 Moved Permanently` after
///   [`permanent`](Self::permanent). Browsers keep a `301` even after the primary domain
///   changes, so use it only for a domain that won't.
/// - **Other methods pass through**, so a form's body is never lost to a redirect.
/// - Paths starting with an [`except`](Self::except) prefix pass through.
///
/// The target is the tenant's [`urls::origin`](crate::urls::origin), which refuses a primary
/// domain that is a central domain or another tenant's subdomain. When it refuses, the request
/// passes through on the host that resolved the tenant, and a warning is logged: a primary
/// domain that can't be used never redirects anywhere else.
///
/// Outside a tenant scope it fails with [`TenancyError::NoTenant`], and with a tenant of another
/// type with [`TenancyError::WrongTenantType`].
#[derive(Debug, Clone)]
pub struct RedirectToPrimaryDomain<T> {
    permanent: bool,
    except: Vec<String>,
    tenant: std::marker::PhantomData<fn() -> T>,
}

impl<T: crate::Tenant> RedirectToPrimaryDomain<T> {
    /// Redirect with `302 Found`.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            permanent: false,
            except: Vec::new(),
            tenant: std::marker::PhantomData,
        }
    }

    /// Redirect with `301 Moved Permanently` instead.
    #[must_use]
    pub const fn permanent(mut self) -> Self {
        self.permanent = true;
        self
    }

    /// Never redirect a path starting with `prefix`, such as `/.well-known/` for certificate
    /// challenges on every domain. Repeat it for several.
    #[must_use]
    pub fn except(mut self, prefix: impl Into<String>) -> Self {
        self.except.push(prefix.into());
        self
    }

    /// Where `request` should go instead, if anywhere.
    fn target(&self, request: &Request, tenant: &T) -> laravel::Result<Option<String>> {
        let Some(primary) = tenant.primary_domain() else {
            return Ok(None);
        };
        let method = request.method();
        if method != laravel::http::Method::GET && method != laravel::http::Method::HEAD {
            return Ok(None);
        }
        let path = request
            .uri()
            .path_and_query()
            .map_or("/", |path| path.as_str());
        if self
            .except
            .iter()
            .any(|prefix| path.starts_with(prefix.as_str()))
        {
            return Ok(None);
        }
        let host = crate::resolvers::request_host(request)?;
        if crate::resolvers::normalize_host(&host) == crate::resolvers::normalize_host(&primary) {
            return Ok(None);
        }
        match crate::urls::origin(tenant) {
            Ok(origin) => Ok(Some(format!("{origin}{path}"))),
            Err(error) => {
                tracing::warn!(
                    target: "laravel_rust_tenancy",
                    %error,
                    "the tenant's primary domain can't be used; not redirecting"
                );
                Ok(None)
            }
        }
    }
}

impl<T: crate::Tenant> Default for RedirectToPrimaryDomain<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: crate::Tenant + Clone + Send + Sync + 'static> Middleware for RedirectToPrimaryDomain<T> {
    async fn handle(&self, request: Request, next: Next) -> laravel::Result<Response> {
        let tenant = tenancy::current::<T>()?;
        let Some(target) = self.target(&request, &tenant)? else {
            return Ok(next.run(request).await);
        };
        let redirect = laravel::http::Redirect::to(target);
        let redirect = if self.permanent {
            redirect.permanent()
        } else {
            redirect
        };
        Ok(laravel::http::IntoResponse::into_response(redirect))
    }
}
