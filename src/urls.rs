//! URLs on a tenant's own host, from anywhere: a queued job, a console command, central code.
//!
//! Inside a request, the framework builds URLs on the request's host; outside one, on `APP_URL`.
//! Neither is the tenant's host when a job emails a tenant's user a link, or an admin panel on the
//! central domain links to a tenant. These helpers put a path or a route on the tenant's host:
//!
//! - the tenant's [primary domain](crate::Tenant::primary_domain), when it has one;
//! - otherwise its subdomain of [`TenancyConfig::tenant_url_domain`], or of `APP_URL`'s host
//!   (with its port) when that's unset: `acme.example.com`;
//!
//! with [`TenancyConfig::tenant_url_scheme`], or `APP_URL`'s scheme when that's unset.
//!
//! ```no_run
//! use laravel_rust_tenancy::{Tenant, urls};
//! # mod projects { pub async fn show() {} }
//!
//! # fn example(team: &impl Tenant) -> laravel::Result<()> {
//! let home = urls::to(team, "/dashboard")?;          // https://acme.example.com/dashboard
//! let project = urls::route(team, projects::show, [("project", "42")])?;
//! # Ok(()) }
//! ```
//!
//! [`signed_route`] signs a URL for the tenant with the package's
//! [tenant-signed URLs](crate::signed). The framework signs a URL for the origin it builds it
//! on, and has no way to sign one for another host, so it works where the framework builds the
//! tenant's host itself: in a request on that tenant's host, or for a route in a domain group
//! (`route.domain("{tenant}.example.com")`) given its domain parameter. Anywhere else it refuses
//! with [`TenancyError::TenantUrlNotSignable`] rather than return a URL that wouldn't verify.
//!
//! [`TenancyConfig::tenant_url_domain`]: crate::TenancyConfig::tenant_url_domain
//! [`TenancyConfig::tenant_url_scheme`]: crate::TenancyConfig::tenant_url_scheme

use laravel::routing::RouteHandler;
use laravel::url::RouteParam;

use crate::config::with_config;
use crate::{TenancyError, Tenant, TenantKey};

/// The tenant's origin: `scheme://host[:port]`, with no trailing slash.
///
/// # Errors
///
/// [`TenancyError::InvalidKey`] for an invalid key, and [`TenancyError::TenantUrlUnavailable`]
/// when the tenant's primary domain is empty or a central domain, or no domain can be worked
/// out.
pub fn origin(tenant: &impl Tenant) -> laravel::Result<String> {
    let key = TenantKey::parse(tenant.tenant_key())?;
    let app_url = laravel::config().app.url.clone();
    let parsed = url::Url::parse(&app_url).ok();
    let (scheme, domain) = with_config(|config| {
        (
            config.tenant_url_scheme.clone(),
            config.tenant_url_domain.clone(),
        )
    })?;
    let scheme = scheme
        .or_else(|| parsed.as_ref().map(|url| url.scheme().to_owned()))
        .unwrap_or_else(|| "https".to_owned());
    if scheme != "http" && scheme != "https" {
        return Err(unavailable(&key, "the scheme isn't http or https"));
    }
    let host = if let Some(domain) = tenant.primary_domain() {
        primary_host(&key, &domain)?
    } else {
        let base = domain
            .or_else(|| {
                parsed.as_ref().and_then(|url| {
                    let host = url.host_str()?;
                    Some(match url.port() {
                        Some(port) => format!("{host}:{port}"),
                        None => host.to_owned(),
                    })
                })
            })
            .ok_or_else(|| unavailable(&key, "no tenant URL domain is configured"))?;
        let base = base.trim_matches('.').to_ascii_lowercase();
        if base.is_empty() {
            return Err(unavailable(&key, "the tenant URL domain is empty"));
        }
        format!("{key}.{base}")
    };
    Ok(format!("{scheme}://{host}"))
}

/// A primary domain, normalised, if it's a host name and not a central domain.
fn primary_host(key: &TenantKey, domain: &str) -> laravel::Result<String> {
    let domain = crate::resolvers::normalize_host(domain);
    if domain.is_empty() {
        return Err(unavailable(key, "its primary domain is empty"));
    }
    if with_config(|config| config.is_central_domain(&domain))? {
        return Err(unavailable(key, "its primary domain is a central domain"));
    }
    if !domain
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
    {
        return Err(unavailable(key, "its primary domain isn't a host name"));
    }
    Ok(domain)
}

/// `path` on the tenant's host. `path` must start with one `/`, with no scheme, host, backslash
/// or control character; it may carry a query.
///
/// # Errors
///
/// As [`origin`], and [`TenancyError::InvalidRedirectPath`] for another path.
pub fn to(tenant: &impl Tenant, path: &str) -> laravel::Result<String> {
    #[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
    crate::impersonation::check_redirect(path)?;
    #[cfg(not(any(feature = "postgres", feature = "mysql", feature = "sqlite")))]
    if !path.starts_with('/') || path.starts_with("//") {
        return Err(TenancyError::InvalidRedirectPath {
            path: path.chars().take(200).collect(),
        }
        .into_error());
    }
    Ok(format!("{}{path}", origin(tenant)?))
}

/// The URL of `handler`'s route on the tenant's host. Parameters are named, as
/// [`laravel::url::route`] takes them; those the route doesn't use become query parameters.
///
/// # Errors
///
/// As [`origin`], and as [`laravel::url::route`] does.
#[track_caller]
pub fn route<H, T, K, V>(
    tenant: &impl Tenant,
    handler: H,
    parameters: impl IntoIterator<Item = (K, V)>,
) -> laravel::Result<String>
where
    H: RouteHandler<T>,
    K: AsRef<str>,
    V: RouteParam,
{
    let named: Vec<(String, String)> = parameters
        .into_iter()
        .map(|(name, value)| (name.as_ref().to_owned(), value.to_route_param()))
        .collect();
    let built = laravel::url::route(handler, named)?;
    Ok(format!("{}{}", origin(tenant)?, path_and_query(&built)?))
}

/// A [tenant-signed](crate::signed) URL to `handler`'s route for `tenant`: it carries the
/// tenant's key as `_tenant`, and [`ValidateTenantSignature`](crate::signed::ValidateTenantSignature)
/// accepts it only on that tenant. See [the module](self) for where the framework can sign it.
///
/// # Errors
///
/// As [`origin`]; [`TenancyError::SignedUrlParameterReserved`] for a parameter named `_tenant`;
/// [`TenancyError::TenantUrlNotSignable`] when the framework built the URL on another host; and
/// as [`laravel::url::signed_route`] does.
#[track_caller]
pub fn signed_route<H, T, K, V>(
    tenant: &impl Tenant,
    handler: H,
    parameters: impl IntoIterator<Item = (K, V)>,
) -> laravel::Result<String>
where
    H: RouteHandler<T>,
    K: AsRef<str>,
    V: RouteParam,
{
    let key = TenantKey::parse(tenant.tenant_key())?;
    let mut named = Vec::new();
    for (name, value) in parameters {
        let name = name.as_ref();
        if name == crate::signed::TENANT_PARAMETER {
            return Err(TenancyError::SignedUrlParameterReserved.into_error());
        }
        named.push((name.to_owned(), value.to_route_param()));
    }
    named.push((crate::signed::TENANT_PARAMETER.to_owned(), key.to_string()));
    let url = laravel::url::signed_route(handler, named)?;
    let origin = origin(tenant)?;
    let on_tenant = url
        .strip_prefix(&origin)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/') || rest.starts_with('?'));
    if on_tenant {
        Ok(url)
    } else {
        Err(TenancyError::TenantUrlNotSignable {
            key: key.to_string(),
        }
        .into_error())
    }
}

/// The path and query of an absolute URL the framework built.
fn path_and_query(built: &str) -> laravel::Result<String> {
    let url = url::Url::parse(built)
        .map_err(|error| laravel::Error::msg(format!("the framework built `{built}`: {error}")))?;
    Ok(match url.query() {
        Some(query) => format!("{}?{query}", url.path()),
        None => url.path().to_owned(),
    })
}

fn unavailable(key: &TenantKey, reason: &'static str) -> laravel::Error {
    TenancyError::TenantUrlUnavailable {
        key: key.to_string(),
        reason,
    }
    .into_error()
}
