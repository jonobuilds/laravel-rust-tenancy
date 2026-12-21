//! A Redis cache store for [`TenantStore`](super::TenantStore), behind the `redis` feature.
//!
//! Laravel Rust 0.2.0 doesn't let a package construct its built-in `redis` store, so this is a
//! small store of the package's own on the framework's Redis connections. It differs from the
//! built-in store in one way that matters for tenancy: every key carries the store's prefix, and
//! [`flush`](Store::flush) deletes only keys with that prefix instead of the whole Redis
//! database.

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use laravel::cache::Store;
use laravel::redis::client::{self, ExistenceCheck, Script, SetExpiry, SetOptions};
use laravel::redis::{Commands, Connection, RedisManager};

/// `lifetime` in whole milliseconds, at least 1, as Redis expiries need, and at most
/// `i64::MAX / 2`, as the framework's own Redis store caps it: Redis refuses an expiry that
/// overflows a signed 64-bit time once added to now. `#[job(unique)]` takes its lock for
/// `Duration::MAX`, which Redis refused before the cap.
fn milliseconds(lifetime: Duration) -> u64 {
    const LONGEST: u64 = i64::MAX.unsigned_abs() / 2;
    u64::try_from(lifetime.as_millis())
        .unwrap_or(u64::MAX)
        .clamp(1, LONGEST)
}

use crate::TenancyError;

/// Where a `tenancy-redis` store keeps its values. Give it to the store with
/// [`CustomStore::settings`](laravel::config::cache::CustomStore::settings). Without settings,
/// the store uses the `cache` connection for values, the `default` connection for locks, and the
/// application's cache prefix.
///
/// ```
/// use laravel::config::cache::{Cache, StoreConfig};
/// use laravel_rust_tenancy::cache::{REDIS_DRIVER, RedisStoreSettings};
///
/// let mut cache = Cache::default();
/// cache.add_store(
///     "tenant",
///     StoreConfig::custom(REDIS_DRIVER).settings(RedisStoreSettings {
///         prefix: "my_app_tenancy:".into(),
///         ..RedisStoreSettings::default()
///     }),
/// );
/// cache.default = "tenant".into();
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedisStoreSettings {
    /// The Redis connection for values. The default is `cache`.
    pub connection: String,
    /// The Redis connection for locks. The default is `default`.
    pub lock_connection: String,
    /// The prefix of every key the store writes. `flush` deletes only keys with this prefix, so
    /// it must not be empty. Empty means the application's cache prefix.
    pub prefix: String,
}

impl Default for RedisStoreSettings {
    fn default() -> Self {
        Self {
            connection: "cache".into(),
            lock_connection: "default".into(),
            prefix: String::new(),
        }
    }
}

/// A Redis cache store whose keys all start with its prefix. Wrap it in
/// [`TenantStore`](super::TenantStore); the package's `tenancy-redis` driver does.
pub struct RedisStore {
    redis: Arc<RedisManager>,
    connection: String,
    lock_connection: String,
    prefix: String,
}

impl std::fmt::Debug for RedisStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RedisStore")
            .field("connection", &self.connection)
            .field("lock_connection", &self.lock_connection)
            .field("prefix", &self.prefix)
            .finish_non_exhaustive()
    }
}

static INCREMENT: LazyLock<Script> = LazyLock::new(|| {
    Script::new(
        r"if redis.call('exists', KEYS[1]) == 1 then return redis.call('incrby', KEYS[1], ARGV[1]) end
        return false",
    )
});

static INCREMENT_OR_ADD: LazyLock<Script> = LazyLock::new(|| {
    Script::new(
        r"redis.call('set', KEYS[1], 0, 'NX', 'PX', ARGV[2])
        return redis.call('incrby', KEYS[1], ARGV[1])",
    )
});

static COMPARE_AND_SWAP: LazyLock<Script> = LazyLock::new(|| {
    Script::new(
        r"local current = redis.call('get', KEYS[1])
        if (ARGV[1] == '1' and current == ARGV[2]) or (ARGV[1] == '0' and not current) then
            redis.call('set', KEYS[1], ARGV[3], 'PX', ARGV[4])
            return 1
        end
        return 0",
    )
});

static RELEASE_LOCK: LazyLock<Script> = LazyLock::new(|| {
    Script::new(
        r"if redis.call('get', KEYS[1]) == ARGV[1] then return redis.call('del', KEYS[1]) end
        return 0",
    )
});

static REFRESH_LOCK: LazyLock<Script> = LazyLock::new(|| {
    Script::new(
        r"if redis.call('get', KEYS[1]) == ARGV[1] then return redis.call('pexpire', KEYS[1], ARGV[2]) end
        return 0",
    )
});

impl RedisStore {
    /// A store on `redis` with `settings`.
    ///
    /// # Errors
    ///
    /// Fails with [`TenancyError::EmptyCachePrefix`] when the prefix is empty.
    pub fn new(
        redis: Arc<RedisManager>,
        store: &str,
        settings: &RedisStoreSettings,
    ) -> laravel::Result<Self> {
        if settings.prefix.is_empty() {
            return Err(TenancyError::EmptyCachePrefix {
                store: store.to_owned(),
            }
            .into_error());
        }
        Ok(Self {
            redis,
            connection: settings.connection.clone(),
            lock_connection: settings.lock_connection.clone(),
            prefix: settings.prefix.clone(),
        })
    }

    fn key(&self, key: &str) -> String {
        format!("{}{key}", self.prefix)
    }

    fn connection(&self) -> laravel::Result<Connection> {
        self.redis.connection(&self.connection)
    }

    fn lock_connection(&self) -> laravel::Result<Connection> {
        self.redis.connection(&self.lock_connection)
    }

    /// Delete every key with the store's prefix on `connection`.
    async fn delete_prefixed(&self, mut connection: Connection) -> laravel::Result<()> {
        let pattern = format!("{}*", glob_escape(&self.prefix));
        let mut cursor: u64 = 0;
        loop {
            let (next, keys): (u64, Vec<String>) = client::cmd("SCAN")
                .arg(cursor)
                .arg("MATCH")
                .arg(&pattern)
                .arg("COUNT")
                .arg(500)
                .query_async(&mut connection)
                .await
                .map_err(failed)?;
            if !keys.is_empty() {
                connection.del(&keys).await.map_err(failed)?;
            }
            if next == 0 {
                return Ok(());
            }
            cursor = next;
        }
    }
}

/// `text` with Redis glob metacharacters escaped.
fn glob_escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        if matches!(character, '*' | '?' | '[' | ']' | '\\' | '^' | '-') {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

fn failed(error: client::RedisError) -> laravel::Error {
    laravel::Error::from(error).context("a `tenancy-redis` cache operation failed")
}

fn counter_failed(key: &str, error: client::RedisError) -> laravel::Error {
    laravel::Error::from(error).context(format!(
        "incrementing the cache value `{key}` failed: is it an integer?"
    ))
}

fn only_new(ttl: Duration) -> SetOptions {
    SetOptions::default()
        .conditional_set(ExistenceCheck::NX)
        .with_expiration(SetExpiry::PX(milliseconds(ttl)))
}

impl Store for RedisStore {
    async fn get(&self, key: &str) -> laravel::Result<Option<String>> {
        self.connection()?.get(self.key(key)).await.map_err(failed)
    }

    async fn put(&self, key: &str, value: String, ttl: Duration) -> laravel::Result<()> {
        self.connection()?
            .pset_ex(self.key(key), value, milliseconds(ttl))
            .await
            .map_err(failed)
    }

    async fn add(&self, key: &str, value: String, ttl: Duration) -> laravel::Result<bool> {
        let stored = self
            .connection()?
            .set_options(self.key(key), value, only_new(ttl))
            .await
            .map_err(failed)?;
        Ok(stored.is_some())
    }

    async fn increment(&self, key: &str, by: i64) -> laravel::Result<Option<i64>> {
        INCREMENT
            .key(self.key(key))
            .arg(by)
            .invoke_async(&mut self.connection()?)
            .await
            .map_err(|error| counter_failed(key, error))
    }

    async fn forget(&self, key: &str) -> laravel::Result<bool> {
        Ok(self
            .connection()?
            .del(self.key(key))
            .await
            .map_err(failed)?
            > 0)
    }

    async fn flush(&self) -> laravel::Result<()> {
        self.delete_prefixed(self.connection()?).await?;
        if self.lock_connection != self.connection {
            self.delete_prefixed(self.lock_connection()?).await?;
        }
        Ok(())
    }

    async fn increment_or_add(&self, key: &str, by: i64, ttl: Duration) -> laravel::Result<i64> {
        INCREMENT_OR_ADD
            .key(self.key(key))
            .arg(by)
            .arg(milliseconds(ttl))
            .invoke_async(&mut self.connection()?)
            .await
            .map_err(|error| counter_failed(key, error))
    }

    async fn compare_and_swap(
        &self,
        key: &str,
        current: Option<&str>,
        new: String,
        ttl: Duration,
    ) -> laravel::Result<bool> {
        let swapped: i64 = COMPARE_AND_SWAP
            .key(self.key(key))
            .arg(u8::from(current.is_some()))
            .arg(current.unwrap_or_default())
            .arg(new)
            .arg(milliseconds(ttl))
            .invoke_async(&mut self.connection()?)
            .await
            .map_err(failed)?;
        Ok(swapped == 1)
    }

    async fn touch(&self, key: &str, ttl: Duration) -> laravel::Result<bool> {
        let ttl = i64::try_from(milliseconds(ttl)).unwrap_or(i64::MAX);
        self.connection()?
            .pexpire(self.key(key), ttl)
            .await
            .map_err(failed)
    }

    async fn many(&self, keys: &[String]) -> laravel::Result<Vec<Option<String>>> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let keys: Vec<String> = keys.iter().map(|key| self.key(key)).collect();
        self.connection()?.mget(&keys).await.map_err(failed)
    }

    async fn acquire_lock(&self, name: &str, owner: &str, ttl: Duration) -> laravel::Result<bool> {
        let acquired = self
            .lock_connection()?
            .set_options(self.key(name), owner, only_new(ttl))
            .await
            .map_err(failed)?;
        Ok(acquired.is_some())
    }

    async fn release_lock(&self, name: &str, owner: &str) -> laravel::Result<bool> {
        RELEASE_LOCK
            .key(self.key(name))
            .arg(owner)
            .invoke_async(&mut self.lock_connection()?)
            .await
            .map_err(failed)
    }

    async fn force_release_lock(&self, name: &str) -> laravel::Result<()> {
        self.lock_connection()?
            .del(self.key(name))
            .await
            .map_err(failed)?;
        Ok(())
    }

    async fn refresh_lock(&self, name: &str, owner: &str, ttl: Duration) -> laravel::Result<bool> {
        REFRESH_LOCK
            .key(self.key(name))
            .arg(owner)
            .arg(milliseconds(ttl))
            .invoke_async(&mut self.lock_connection()?)
            .await
            .map_err(failed)
    }

    async fn lock_owner(&self, name: &str) -> laravel::Result<Option<String>> {
        self.lock_connection()?
            .get(self.key(name))
            .await
            .map_err(failed)
    }
}

#[cfg(test)]
mod tests {
    use super::{Duration, glob_escape, milliseconds};

    #[test]
    fn caps_lifetimes_redis_would_refuse() {
        assert_eq!(milliseconds(Duration::ZERO), 1);
        assert_eq!(milliseconds(Duration::from_secs(2)), 2000);
        assert_eq!(milliseconds(Duration::MAX), i64::MAX.unsigned_abs() / 2);
    }

    #[test]
    fn escapes_glob_metacharacters() {
        assert_eq!(glob_escape("app_cache_"), "app_cache_");
        assert_eq!(glob_escape("a*b?[c]\\"), "a\\*b\\?\\[c\\]\\\\");
    }
}
