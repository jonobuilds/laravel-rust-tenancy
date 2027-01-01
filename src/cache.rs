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
pub(crate) mod redis;
pub use self::database::{DatabaseStore, DatabaseStoreSettings, MAX_KEY_LENGTH};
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
///
/// A lock taken inside a tenant stays that tenant's when it's released or refreshed outside the
/// scope, in this process or another: when it's taken, the store records the tenant in the
/// wrapped store itself, beside the lock. The framework releases a unique job's lock on the
/// worker after the job finishes or fails for good, outside every job middleware, and a lock
/// whose `get` caller stops waiting (a request that times out) in a background task without the
/// package's scope. Both still free exactly that tenant's lock. A release from another tenant's
/// scope uses that tenant's segment, so it can't free the lock.
#[derive(Debug, Clone, Default)]
pub struct TenantStore<S> {
    inner: S,
}

/// The name of the record of which tenant `owner`'s lock `name` was taken under. It's a lock in
/// the wrapped store whose owner is the tenant's key, so it lives where the lock lives (the
/// `cache_locks` table, or the lock connection) and a `cache:clear` that keeps locks keeps it too.
/// Segments start with `tenant:` or `central:`, so no tenant or central key or lock name can
/// reach it.
///
/// One record per owner and lock name, so the same owner's other locks never touch it. The pair is
/// hashed to a fixed length: a long lock name would otherwise push the record past the database
/// store's 255-character keys.
fn lock_record(owner: &str, name: &str) -> String {
    use sha2::Digest as _;
    use std::fmt::Write as _;
    let mut hasher = sha2::Sha256::new();
    hasher.update(owner.len().to_le_bytes());
    hasher.update(owner.as_bytes());
    hasher.update(name.as_bytes());
    let digest = hasher.finalize();
    let mut record = String::from("lock-owner:");
    for byte in digest {
        let _ = write!(record, "{byte:02x}");
    }
    record
}

/// How much longer a lock's record lasts than the lock, so a lock never outlives its record.
const RECORD_MARGIN: Duration = Duration::from_secs(60);

impl<S: Store> TenantStore<S> {
    /// The driver name the package registers for `TenantStore<MemoryStore>`.
    pub const MEMORY_DRIVER: &'static str = MEMORY_DRIVER;

    /// Wrap `inner`.
    pub const fn new(inner: S) -> Self {
        Self { inner }
    }

    /// The segmented lock name for `owner`'s lock `name`, given the scope it's used in. Inside a
    /// tenant, that tenant's. Outside one, the segment recorded when the lock was taken in a
    /// tenant, if it's still held, and otherwise the central segment.
    ///
    /// The worker that releases a unique job's lock and the framework's background release run
    /// outside the package's scope, the second on the tenant's connection, which the scope check
    /// refuses. A record was checked when the lock was taken and names one tenant's lock for one
    /// owner, so it's used without the check.
    async fn lock_segment(
        &self,
        scope: laravel::Result<Option<String>>,
        name: &str,
        owner: &str,
    ) -> laravel::Result<String> {
        if let Ok(Some(tenant)) = &scope {
            return Ok(format!("tenant:{tenant}:{name}"));
        }
        // Only this store writes records, always a valid tenant key.
        let recorded = self.inner.lock_owner(&lock_record(owner, name)).await?;
        match recorded.filter(|tenant| crate::TenantKey::parse(tenant).is_ok()) {
            Some(tenant) => Ok(format!("tenant:{tenant}:{name}")),
            None => scope.map(|_| format!("central:{name}")),
        }
    }

    /// Record that `owner`'s lock `name` is `tenant`'s, for `ttl` and a margin. Returns whether
    /// this call made the record, rather than finding it already there (the same lock taken
    /// again, as `block` does).
    ///
    /// A record for another tenant is replaced only once that tenant no longer holds the lock: a
    /// release outside the scope must still find a held lock's tenant. While it's held, the take
    /// fails with an error, and the other tenant's record stays.
    async fn record(
        &self,
        owner: &str,
        name: &str,
        tenant: &str,
        ttl: Duration,
    ) -> laravel::Result<bool> {
        let record = lock_record(owner, name);
        let ttl = ttl.saturating_add(RECORD_MARGIN);
        if self.inner.acquire_lock(&record, tenant, ttl).await? {
            return Ok(true);
        }
        if self.inner.refresh_lock(&record, tenant, ttl).await? {
            return Ok(false);
        }
        self.forget_stale_record(owner, name).await?;
        if self.inner.acquire_lock(&record, tenant, ttl).await? {
            return Ok(true);
        }
        Err(TenancyError::LockOwnerInAnotherTenant {
            name: name.to_owned(),
        }
        .into())
    }

    /// Remove `owner`'s record for `name` if it names `tenant`.
    async fn forget_record_of(
        &self,
        owner: &str,
        name: &str,
        tenant: &str,
    ) -> laravel::Result<bool> {
        self.inner
            .release_lock(&lock_record(owner, name), tenant)
            .await
    }

    /// Remove `owner`'s record for `name` if the tenant it names no longer holds that lock for
    /// `owner`. Fails while it does: the record is still that tenant's.
    async fn forget_stale_record(&self, owner: &str, name: &str) -> laravel::Result<()> {
        let record = lock_record(owner, name);
        let Some(tenant) = self.inner.lock_owner(&record).await? else {
            return Ok(());
        };
        let held = crate::TenantKey::parse(&tenant).is_ok()
            && self
                .inner
                .lock_owner(&format!("tenant:{tenant}:{name}"))
                .await?
                .as_deref()
                == Some(owner);
        if held {
            return Err(TenancyError::LockOwnerInAnotherTenant {
                name: name.to_owned(),
            }
            .into());
        }
        self.inner.release_lock(&record, &tenant).await?;
        Ok(())
    }
}

/// The tenant whose segment `segmented` is in, or `None` for the central segment.
fn segment_tenant(segmented: &str) -> Option<&str> {
    segmented
        .strip_prefix("tenant:")
        .and_then(|rest| rest.split_once(':'))
        .map(|(tenant, _)| tenant)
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
        let scope = tenancy::checked_key();
        let (name, owner) = (name.to_owned(), owner.to_owned());
        async move {
            let Some(tenant) = scope? else {
                // Outside a scope, this owner's lock is the central one, unless a tenant still
                // holds it under this owner: then a release outside the scope would be ambiguous.
                self.forget_stale_record(&owner, &name).await?;
                return self
                    .inner
                    .acquire_lock(&format!("central:{name}"), &owner, ttl)
                    .await;
            };
            let segmented = format!("tenant:{tenant}:{name}");
            // Read first: a name the store refuses fails here, before anything is written, and a
            // lock another owner holds is answered without writing a record (`block` retries).
            if self
                .inner
                .lock_owner(&segmented)
                .await?
                .is_some_and(|holder| holder != owner)
            {
                return Ok(false);
            }
            // Recorded before the store answers: the framework releases a lock whose caller
            // stopped waiting during the acquire, or whose acquire failed, since the store may
            // have taken it.
            let made = self.record(&owner, &name, &tenant, ttl).await?;
            let taken = self.inner.acquire_lock(&segmented, &owner, ttl).await;
            if made && matches!(taken, Ok(false)) {
                // The store answered that this owner holds nothing there. After an error the
                // record stays: the lock may have been taken, and a record of a lock the owner
                // doesn't hold names only this owner's lock of this name, which no release can
                // misuse.
                let _ = self.forget_record_of(&owner, &name, &tenant).await;
            }
            taken
        }
    }

    fn release_lock(
        &self,
        name: &str,
        owner: &str,
    ) -> impl Future<Output = laravel::Result<bool>> + Send {
        let scope = tenancy::checked_key();
        let (name, owner) = (name.to_owned(), owner.to_owned());
        async move {
            let segmented = self.lock_segment(scope, &name, &owner).await?;
            let released = self.inner.release_lock(&segmented, &owner).await?;
            if let Some(tenant) = segment_tenant(&segmented) {
                // Frees the record only where it names this tenant, so not from another
                // tenant's scope.
                self.forget_record_of(&owner, &name, tenant).await?;
            }
            Ok(released)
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
        let scope = tenancy::checked_key();
        let (name, owner) = (name.to_owned(), owner.to_owned());
        async move {
            let segmented = self.lock_segment(scope, &name, &owner).await?;
            let refreshed = self.inner.refresh_lock(&segmented, &owner, ttl).await?;
            if refreshed && let Some(tenant) = segment_tenant(&segmented) {
                self.record(&owner, &name, tenant, ttl).await?;
            }
            Ok(refreshed)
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
