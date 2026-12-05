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

use std::time::Duration;

use laravel::cache::{Lock, Repository, Store};
use laravel::rate_limit::{Limit, Quota, TooManyAttempts};
use serde::Serialize;
use serde::de::DeserializeOwned;

use laravel::time::ZonedDateTimeArithmetic;

use crate::{TenancyError, tenancy};

mod database;
#[cfg(feature = "redis")]
mod redis;
pub use self::database::{DatabaseStore, DatabaseStoreSettings};
#[cfg(feature = "redis")]
pub use self::redis::{RedisStore, RedisStoreSettings};

/// The driver name the package registers for `TenantStore<MemoryStore>`.
pub const MEMORY_DRIVER: &str = "tenancy-memory";

/// The driver name the package registers for `TenantStore<DatabaseStore>`: the framework's
/// `cache` and `cache_locks` tables on the central connection, kept per tenant. Persistent and
/// shared by every server, so password reset tokens and rate limits survive a restart.
pub const DATABASE_DRIVER: &str = "tenancy-database";

/// The driver name the package registers, with the `redis` feature, for
/// `TenantStore<RedisStore>`.
pub const REDIS_DRIVER: &str = "tenancy-redis";

/// A cache store whose keys, locks and rate limits belong to the current tenant.
///
/// ```no_run
/// use laravel::time::ToSpan;
/// use laravel_rust_tenancy::cache::TenantCache;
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
    /// Returns [`TenancyError::NoTenant`] outside a tenant scope.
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

/// A cache store that keeps each tenant's entries apart, for use as the application's default
/// store.
///
/// It wraps another [`Store`] and, on every call, puts each key and lock name under a segment for
/// the current tenant, read from the package's own scope: `tenant:{key}:` inside a tenant, and
/// `central:` outside one. Because the segment is applied inside the store, **everything that uses
/// the store is isolated**, including Laravel's own features: password reset tokens, atomic locks,
/// the rate limiter and the HTTP `Throttle` middleware. Tenant keys can't contain `:`, so segments
/// can't collide.
///
/// Inside a tenant, `flush` is refused, because it would remove every tenant's entries. Flush from
/// central code.
///
/// The package registers it over Laravel's [`MemoryStore`](laravel::cache::MemoryStore) as the driver
/// [`MEMORY_DRIVER`](Self::MEMORY_DRIVER). To make that the default store:
///
/// ```no_run
/// use laravel::Application;
/// use laravel::cache::MemoryStore;
/// use laravel::config::cache::StoreConfig;
/// use laravel_rust_tenancy::TenancyServiceProvider;
/// use laravel_rust_tenancy::cache::TenantStore;
///
/// Application::configure()
///     .with_providers(|providers| {
///         providers.add(TenancyServiceProvider);
///     })
///     .with_config(|config, _env| {
///         config
///             .cache
///             .add_store("tenant", StoreConfig::custom(TenantStore::<MemoryStore>::MEMORY_DRIVER));
///         config.cache.default = "tenant".into();
///     })
///     .create();
/// ```
///
/// To wrap a store of your own, such as a Redis store, register a driver:
///
/// ```no_run
/// # use laravel::cache::MemoryStore as MyRedisStore;
/// use laravel_rust_tenancy::cache::TenantStore;
///
/// laravel::Application::configure().with_services(|app| {
///     app.cache().extend("tenant-redis", |_app, _definition| async {
///         Ok(TenantStore::new(MyRedisStore::default()))
///     });
/// });
/// ```
///
/// With the `redis` feature, the package registers a `tenancy-redis` driver: a
/// `TenantStore<RedisStore>` on the framework's Redis connections (see [`REDIS_DRIVER`]).
/// Laravel Rust 0.2.0 doesn't let a package construct its built-in `database` and `redis`
/// stores, so those can't be wrapped (see `UPSTREAM_ISSUE.md`). Use [`TenantCache`] with them.
#[derive(Debug, Clone, Default)]
pub struct TenantStore<S> {
    inner: S,
}

impl<S: Store> TenantStore<S> {
    /// The driver name the package registers for `TenantStore<MemoryStore>`.
    pub const MEMORY_DRIVER: &'static str = MEMORY_DRIVER;

    /// Wrap `inner`.
    pub const fn new(inner: S) -> Self {
        Self { inner }
    }
}

/// `key` under the current tenant's segment, or the central segment for central code. Fails
/// where the scope and the active connection disagree (see [`tenancy::checked_key`]) rather than
/// put tenant work in the central segment.
fn segment(key: &str) -> laravel::Result<String> {
    Ok(match tenancy::checked_key()? {
        Some(tenant) => format!("tenant:{tenant}:{key}"),
        None => format!("central:{key}"),
    })
}

impl<S: Store> Store for TenantStore<S> {
    fn get(&self, key: &str) -> impl Future<Output = laravel::Result<Option<String>>> + Send {
        let key = segment(key);
        async move {
            let key = key?;
            self.inner.get(&key).await
        }
    }

    fn put(
        &self,
        key: &str,
        value: String,
        ttl: Duration,
    ) -> impl Future<Output = laravel::Result<()>> + Send {
        let key = segment(key);
        async move {
            let key = key?;
            self.inner.put(&key, value, ttl).await
        }
    }

    fn add(
        &self,
        key: &str,
        value: String,
        ttl: Duration,
    ) -> impl Future<Output = laravel::Result<bool>> + Send {
        let key = segment(key);
        async move {
            let key = key?;
            self.inner.add(&key, value, ttl).await
        }
    }

    fn increment(
        &self,
        key: &str,
        by: i64,
    ) -> impl Future<Output = laravel::Result<Option<i64>>> + Send {
        let key = segment(key);
        async move {
            let key = key?;
            self.inner.increment(&key, by).await
        }
    }

    fn forget(&self, key: &str) -> impl Future<Output = laravel::Result<bool>> + Send {
        let key = segment(key);
        async move {
            let key = key?;
            self.inner.forget(&key).await
        }
    }

    fn flush(&self) -> impl Future<Output = laravel::Result<()>> + Send {
        let in_tenant = tenancy::checked_key().map(|key| key.is_some());
        async move {
            if in_tenant? {
                return Err(TenancyError::TenantFlush.into_error());
            }
            self.inner.flush().await
        }
    }

    fn increment_or_add(
        &self,
        key: &str,
        by: i64,
        ttl: Duration,
    ) -> impl Future<Output = laravel::Result<i64>> + Send {
        let key = segment(key);
        async move {
            let key = key?;
            self.inner.increment_or_add(&key, by, ttl).await
        }
    }

    fn compare_and_swap(
        &self,
        key: &str,
        current: Option<&str>,
        new: String,
        ttl: Duration,
    ) -> impl Future<Output = laravel::Result<bool>> + Send {
        let key = segment(key);
        let current = current.map(str::to_owned);
        async move {
            let key = key?;
            self.inner
                .compare_and_swap(&key, current.as_deref(), new, ttl)
                .await
        }
    }

    fn touch(
        &self,
        key: &str,
        ttl: Duration,
    ) -> impl Future<Output = laravel::Result<bool>> + Send {
        let key = segment(key);
        async move {
            let key = key?;
            self.inner.touch(&key, ttl).await
        }
    }

    fn many(
        &self,
        keys: &[String],
    ) -> impl Future<Output = laravel::Result<Vec<Option<String>>>> + Send {
        let keys: laravel::Result<Vec<String>> = keys.iter().map(|key| segment(key)).collect();
        async move { self.inner.many(&keys?).await }
    }

    fn put_many(
        &self,
        values: Vec<(String, String)>,
        ttl: Duration,
    ) -> impl Future<Output = laravel::Result<()>> + Send {
        let values: laravel::Result<Vec<(String, String)>> = values
            .into_iter()
            .map(|(key, value)| Ok((segment(&key)?, value)))
            .collect();
        async move { self.inner.put_many(values?, ttl).await }
    }

    fn prune(&self) -> impl Future<Output = laravel::Result<bool>> + Send {
        self.inner.prune()
    }

    fn acquire_lock(
        &self,
        name: &str,
        owner: &str,
        ttl: Duration,
    ) -> impl Future<Output = laravel::Result<bool>> + Send {
        let name = segment(name);
        let owner = owner.to_owned();
        async move {
            let name = name?;
            self.inner.acquire_lock(&name, &owner, ttl).await
        }
    }

    fn release_lock(
        &self,
        name: &str,
        owner: &str,
    ) -> impl Future<Output = laravel::Result<bool>> + Send {
        let name = segment(name);
        let owner = owner.to_owned();
        async move {
            let name = name?;
            self.inner.release_lock(&name, &owner).await
        }
    }

    fn force_release_lock(&self, name: &str) -> impl Future<Output = laravel::Result<()>> + Send {
        let name = segment(name);
        async move {
            let name = name?;
            self.inner.force_release_lock(&name).await
        }
    }

    fn refresh_lock(
        &self,
        name: &str,
        owner: &str,
        ttl: Duration,
    ) -> impl Future<Output = laravel::Result<bool>> + Send {
        let name = segment(name);
        let owner = owner.to_owned();
        async move {
            let name = name?;
            self.inner.refresh_lock(&name, &owner, ttl).await
        }
    }

    fn lock_owner(
        &self,
        name: &str,
    ) -> impl Future<Output = laravel::Result<Option<String>>> + Send {
        let name = segment(name);
        async move {
            let name = name?;
            self.inner.lock_owner(&name).await
        }
    }
}
