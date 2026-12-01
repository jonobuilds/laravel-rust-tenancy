//! A cache that keeps each tenant's keys apart.
//!
//! Laravel's cache prefix is fixed when the application is configured, so the package doesn't
//! try to change it. [`TenantCache`] wraps a store and prefixes every key, lock name and rate
//! limit key with `tenant:{key}:`, and fails with [`TenancyError::NoTenant`](crate::TenancyError)
//! outside a tenant scope.
//!
//! Laravel's own rate limiter (`laravel::rate_limit`) and the HTTP `Throttle` middleware don't
//! know about tenants. Use the rate limit methods here for tenant limits. For `Throttle`, count
//! by a tenant-qualified key with `Throttle::per_minute(n).by(..)`, because in
//! database-per-tenant mode user IDs repeat across tenants.

use laravel::cache::{Lock, Repository};
use laravel::rate_limit::{Limit, Quota, TooManyAttempts};
use serde::Serialize;
use serde::de::DeserializeOwned;

use laravel::time::ZonedDateTimeArithmetic;

use crate::tenancy;

/// A cache store whose keys, locks and rate limits belong to the current tenant.
///
/// ```no_run
/// use laravel::time::ToSpan;
/// use laravel_tenancy::cache::TenantCache;
///
/// # async fn example() -> laravel::Result<()> {
/// // Inside a tenant scope:
/// let cache = TenantCache::default_store()?;
/// cache.put("report", "ready", 10.minutes()).await?; // stores `tenant:acme:report`
///
/// let lock = cache.lock("import", 30.seconds())?;      // lock `tenant:acme:import`
/// if lock.acquire().await? {
///     lock.release().await?;
/// }
/// # Ok(()) }
/// ```
#[derive(Clone)]
pub struct TenantCache {
    store: Repository,
}

impl std::fmt::Debug for TenantCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenantCache")
            .field("store", &self.store.name())
            .finish()
    }
}

/// `key` prefixed with the current tenant.
fn tenant_key(key: &str) -> laravel::Result<String> {
    Ok(format!("tenant:{}:{key}", tenancy::require_key()?))
}

impl TenantCache {
    /// Wrap the store named `name`.
    ///
    /// # Errors
    ///
    /// Returns an error when the store isn't defined.
    pub fn store(name: &str) -> laravel::Result<Self> {
        Ok(Self {
            store: laravel::cache::store(name)?,
        })
    }

    /// Wrap the application's default store.
    ///
    /// # Errors
    ///
    /// Returns an error when the default store isn't defined.
    pub fn default_store() -> laravel::Result<Self> {
        Ok(Self {
            store: laravel::cache::manager().default_store()?,
        })
    }

    /// Wrap `store`.
    #[must_use]
    pub const fn wrap(store: Repository) -> Self {
        Self { store }
    }

    /// The tenant-prefixed form of `key`, as this cache stores it.
    ///
    /// # Errors
    ///
    /// Returns [`TenancyError::NoTenant`](crate::TenancyError::NoTenant) outside a tenant scope.
    pub fn key(key: &str) -> laravel::Result<String> {
        tenant_key(key)
    }

    /// The current tenant's value for `key`.
    ///
    /// # Errors
    ///
    /// Fails outside a tenant scope, or when the store can't be read.
    pub async fn get<T: DeserializeOwned>(&self, key: &str) -> laravel::Result<Option<T>> {
        self.store.get(&tenant_key(key)?).await
    }

    /// Whether the current tenant has a value for `key`.
    ///
    /// # Errors
    ///
    /// Fails outside a tenant scope, or when the store can't be read.
    pub async fn has(&self, key: &str) -> laravel::Result<bool> {
        self.store.has(&tenant_key(key)?).await
    }

    /// Store `value` under `key` for the current tenant.
    ///
    /// # Errors
    ///
    /// Fails outside a tenant scope, or when the store can't be written.
    pub async fn put(
        &self,
        key: &str,
        value: impl Serialize,
        ttl: impl Into<ZonedDateTimeArithmetic>,
    ) -> laravel::Result<()> {
        self.store.put(&tenant_key(key)?, value, ttl).await
    }

    /// Store `value` under `key` unless the current tenant has one, and return whether it did.
    ///
    /// # Errors
    ///
    /// Fails outside a tenant scope, or when the store can't be written.
    pub async fn add(
        &self,
        key: &str,
        value: impl Serialize,
        ttl: impl Into<ZonedDateTimeArithmetic>,
    ) -> laravel::Result<bool> {
        self.store.add(&tenant_key(key)?, value, ttl).await
    }

    /// Remove and return the current tenant's value for `key`.
    ///
    /// # Errors
    ///
    /// Fails outside a tenant scope, or when the store can't be written.
    pub async fn pull<T: DeserializeOwned>(&self, key: &str) -> laravel::Result<Option<T>> {
        self.store.pull(&tenant_key(key)?).await
    }

    /// Remove the current tenant's value for `key`.
    ///
    /// # Errors
    ///
    /// Fails outside a tenant scope, or when the store can't be written.
    pub async fn forget(&self, key: &str) -> laravel::Result<bool> {
        self.store.forget(&tenant_key(key)?).await
    }

    /// Increment the current tenant's integer under `key`.
    ///
    /// # Errors
    ///
    /// Fails outside a tenant scope, or when the store can't be written.
    pub async fn increment(&self, key: &str, by: i64) -> laravel::Result<Option<i64>> {
        self.store.increment(&tenant_key(key)?, by).await
    }

    /// The current tenant's value for `key`, or `callback`'s value, which it stores.
    ///
    /// # Errors
    ///
    /// Fails outside a tenant scope, when the store fails, or with the callback's error.
    pub async fn remember<T, F, Fut>(
        &self,
        key: &str,
        ttl: impl Into<ZonedDateTimeArithmetic>,
        callback: F,
    ) -> laravel::Result<T>
    where
        T: Serialize + DeserializeOwned,
        F: FnOnce() -> Fut,
        Fut: Future<Output = laravel::Result<T>>,
    {
        self.store.remember(&tenant_key(key)?, ttl, callback).await
    }

    /// The current tenant's lock named `name`. Two tenants' locks of the same name are
    /// independent.
    ///
    /// # Errors
    ///
    /// Fails outside a tenant scope.
    pub fn lock(
        &self,
        name: &str,
        ttl: impl Into<ZonedDateTimeArithmetic>,
    ) -> laravel::Result<Lock> {
        Ok(self.store.lock(&tenant_key(name)?, ttl))
    }

    /// The current tenant's lock named `name` that `owner` holds. See `Repository::restore_lock`.
    ///
    /// # Errors
    ///
    /// Fails outside a tenant scope.
    pub fn restore_lock(&self, name: &str, owner: &str) -> laravel::Result<Lock> {
        Ok(self.store.restore_lock(&tenant_key(name)?, owner))
    }

    /// Record an attempt against the current tenant's rate limit `key`, as
    /// `laravel::rate_limit::attempt` does.
    ///
    /// # Errors
    ///
    /// Fails outside a tenant scope, or when the limiter's store fails.
    pub async fn attempt(
        key: &str,
        limit: Limit,
    ) -> laravel::Result<Result<Quota, TooManyAttempts>> {
        laravel::rate_limit::attempt(&tenant_key(key)?, limit).await
    }

    /// Check the current tenant's rate limit `key` without recording an attempt.
    ///
    /// # Errors
    ///
    /// Fails outside a tenant scope, or when the limiter's store fails.
    pub async fn check(key: &str, limit: Limit) -> laravel::Result<Result<Quota, TooManyAttempts>> {
        laravel::rate_limit::check(&tenant_key(key)?, limit).await
    }

    /// Record a hit against the current tenant's rate limit `key`.
    ///
    /// # Errors
    ///
    /// Fails outside a tenant scope, or when the limiter's store fails.
    pub async fn hit(key: &str, limit: Limit) -> laravel::Result<()> {
        laravel::rate_limit::hit(&tenant_key(key)?, limit).await
    }

    /// Clear the current tenant's rate limit `key`.
    ///
    /// # Errors
    ///
    /// Fails outside a tenant scope, or when the limiter's store fails.
    pub async fn clear(key: &str) -> laravel::Result<()> {
        laravel::rate_limit::clear(&tenant_key(key)?).await
    }
}
