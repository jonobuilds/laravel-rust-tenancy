//! Keys of the current tenant's own, for code that talks to Redis directly.
//!
//! The package's cache store already keeps each tenant's cached values, locks and rate limits
//! apart. A direct Redis command (`laravel::redis::incr("visits")`) has one key for every tenant.
//! Name it with [`key`], and each tenant gets its own:
//!
//! ```no_run
//! use laravel_rust_tenancy::redis::key;
//!
//! # async fn example() -> laravel::Result<()> {
//! // Inside acme's scope, `tenant_redis:acme:visits`.
//! let visits = laravel::redis::incr(key("visits")?, 1).await?;
//! # Ok(()) }
//! ```
//!
//! [`key`] names channels too: pass it to `publish` and `subscribe`.

use laravel::redis::Connection;

use crate::{TenancyError, TenantKey, tenancy};

/// `name`, as a key or a channel of the current tenant's own. A tenant's key holds no colon and no
/// pattern character, so no two tenants' names meet and a pattern such as `key("orders:*")` matches
/// the current tenant's only.
///
/// # Errors
///
/// [`TenancyError::NoTenant`] outside a tenant scope.
pub fn key(name: &str) -> laravel::Result<String> {
    let tenant =
        tenancy::current_tenant_key()?.ok_or_else(|| TenancyError::NoTenant.into_error())?;
    Ok(format!("{}{name}", prefix(&tenant)))
}

/// Not the cache's `tenant:{key}:`, so that no cached value has the name.
fn prefix(tenant: &TenantKey) -> String {
    format!("tenant_redis:{tenant}:")
}

/// Delete every key that [`key`] named for `tenant` on `connection`, for a tenant being deleted.
/// It reads the server's keys a batch at a time, so it doesn't block other clients. Cached values
/// have other names and stay.
///
/// # Errors
///
/// Fails inside another tenant's scope, and with Redis's error.
pub async fn forget_all(connection: &Connection, tenant: &TenantKey) -> laravel::Result<()> {
    if let Some(scope) = tenancy::current_tenant_key()?
        && scope != *tenant
    {
        return Err(laravel::Error::msg(format!(
            "`redis::forget_all` was asked for tenant `{tenant}` inside tenant `{scope}`'s scope"
        )));
    }
    crate::cache::redis::delete_prefixed(connection.clone(), &prefix(tenant)).await
}
