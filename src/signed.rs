//! Signed URLs that belong to one tenant.
//!
//! Laravel's signature covers a URL's scheme, host, path and query. That binds a signed URL to its
//! tenant when the tenant is in the host, path or query (
//! [`QueryResolver`](crate::resolvers::QueryResolver)), but not when it comes from a header
//! ([`HeaderResolver`](crate::resolvers::HeaderResolver)) or anywhere else outside the URL: a URL
//! signed for one tenant would open the same route as another.
//!
//! [`signed_route`] and [`temporary_signed_route`] sign the current tenant's key into the URL as
//! a `_tenant` query parameter, and [`ValidateTenantSignature`] rejects a request whose signature
//! is invalid, or whose `_tenant` isn't the resolved tenant.
//!
//! ```no_run
//! # mod invoices { pub async fn download() {} }
//! use laravel::routing::Router;
//! use laravel_rust_tenancy::signed::{self, ValidateTenantSignature};
//!
//! # fn routes(route: &mut Router) {
//! // After InitializeTenancy:
//! route.middleware(ValidateTenantSignature).group(|route| {
//!     route.get("/invoices/{invoice}", invoices::download);
//! });
//! # }
//! # fn handler() -> laravel::Result<()> {
//! // Inside a tenant scope:
//! let url = signed::signed_route(invoices::download, [("invoice", "42")])?;
//! # Ok(())
//! # }
//! ```

use laravel::http::{Middleware, Next, Request, Response};
use laravel::routing::RouteHandler;
use laravel::time::Moment;
use laravel::url::RouteParam;

use crate::{TenancyError, tenancy};

/// The query parameter that carries the tenant key in a tenant-signed URL.
pub const TENANT_PARAMETER: &str = "_tenant";

/// The named parameters with the current tenant's key added.
fn with_tenant<K, V>(
    parameters: impl IntoIterator<Item = (K, V)>,
) -> laravel::Result<Vec<(String, String)>>
where
    K: AsRef<str>,
    V: RouteParam,
{
    let key = tenancy::require_key()?;
    let mut named = Vec::new();
    for (name, value) in parameters {
        let name = name.as_ref();
        if name == TENANT_PARAMETER {
            return Err(TenancyError::SignedUrlParameterReserved.into_error());
        }
        named.push((name.to_owned(), value.to_route_param()));
    }
    named.push((TENANT_PARAMETER.to_owned(), key));
    Ok(named)
}

/// A signed URL to `handler`'s route that only the current tenant can use. Parameters are named;
/// those the route doesn't use become query parameters. Each value is written as
/// [`RouteParam::to_route_param`] gives it.
///
/// Protect the route with [`ValidateTenantSignature`].
///
/// # Errors
///
/// Fails with [`TenancyError::NoTenant`] outside a tenant scope, with
/// [`TenancyError::SignedUrlParameterReserved`] when a parameter is named `_tenant`, and as
/// [`laravel::url::signed_route`] does.
#[track_caller]
pub fn signed_route<H, T, K, V>(
    handler: H,
    parameters: impl IntoIterator<Item = (K, V)>,
) -> laravel::Result<String>
where
    H: RouteHandler<T>,
    K: AsRef<str>,
    V: RouteParam,
{
    laravel::url::signed_route(handler, with_tenant(parameters)?)
}

/// [`signed_route`] that stops working at `expiration`.
///
/// # Errors
///
/// Fails as [`signed_route`] does.
#[track_caller]
pub fn temporary_signed_route<H, T, K, V>(
    handler: H,
    expiration: impl Into<Moment>,
    parameters: impl IntoIterator<Item = (K, V)>,
) -> laravel::Result<String>
where
    H: RouteHandler<T>,
    K: AsRef<str>,
    V: RouteParam,
{
    laravel::url::temporary_signed_route(handler, expiration, with_tenant(parameters)?)
}

/// Rejects a request unless its URL was signed by [`signed_route`] or [`temporary_signed_route`]
/// for the tenant the request resolved to. Put it after
/// [`InitializeTenancy`](crate::middleware::InitializeTenancy). It checks the signature itself,
/// so it doesn't need [`ValidateSignature`](laravel::http::middleware::ValidateSignature) too.
///
/// - An invalid or expired signature: [`TenancyError::InvalidSignature`], `403`.
/// - No `_tenant`, a `_tenant` that isn't the resolved tenant, or a request with no tenant:
///   [`TenancyError::SignedUrlTenantMismatch`], `403`.
/// - `_tenant` listed in the application's `signed_url_ignore`, which would let a client change
///   it: [`TenancyError::SignedUrlTenantIgnored`], `500`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ValidateTenantSignature;

impl Middleware for ValidateTenantSignature {
    async fn handle(&self, request: Request, next: Next) -> laravel::Result<Response> {
        let ignored = laravel::config()
            .app
            .signed_url_ignore
            .iter()
            .any(|name| name == TENANT_PARAMETER);
        if ignored {
            return Err(TenancyError::SignedUrlTenantIgnored.into_error());
        }
        if !request.has_valid_signature() {
            return Err(TenancyError::InvalidSignature.into_error());
        }

        let signed: Vec<&str> = request
            .uri()
            .query()
            .unwrap_or_default()
            .split('&')
            .filter_map(|pair| {
                let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
                (name == TENANT_PARAMETER).then_some(value)
            })
            .collect();
        let current = tenancy::checked_key()?;
        match (signed.as_slice(), current) {
            ([signed], Some(current)) if *signed == current => Ok(next.run(request).await),
            _ => Err(TenancyError::SignedUrlTenantMismatch.into_error()),
        }
    }
}
