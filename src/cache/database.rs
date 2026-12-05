//! A database cache store on the central connection, for [`TenantStore`](super::TenantStore).
//!
//! Laravel Rust's own `database` store isn't public, so a package can't wrap it (see
//! `UPSTREAM_ISSUE.md`, issue 3). This is the same store, on the same `cache` and `cache_locks`
//! tables that `laravel::cache::tables!()` creates, written against the public query builder. It
//! always names its connection, so inside a tenant scope, where the default connection is the
//! tenant's, it still reads and writes the central tables.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use laravel::cache::Store;
use laravel::db::{AnyConnection, Builder, DatabaseManager, Driver, Values, col, values};
use laravel::time::Timestamp;

/// The settings of a `tenancy-database` store, given to
/// [`StoreConfig::custom(..).settings(..)`](laravel::config::cache::StoreConfig).
///
/// ```
/// use laravel::config::cache::{Cache, StoreConfig};
/// use laravel_rust_tenancy::cache::{DATABASE_DRIVER, DatabaseStoreSettings};
///
/// # let mut cache = Cache::default();
/// cache.add_store(
///     "tenant",
///     StoreConfig::custom(DATABASE_DRIVER).settings(DatabaseStoreSettings {
///         connection: "postgres".into(),
///         ..DatabaseStoreSettings::default()
///     }),
/// );
/// cache.default = "tenant".into();
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseStoreSettings {
    /// The connection holding both tables. Empty, the default, means the central connection
    /// (`TenancyConfig::central_connection`, or the configured default connection). It must be
    /// configured in `config.database.connections` and not be `TenancyConfig::template_connection`:
    /// the store refuses to start on a tenant's connection.
    pub connection: String,
    /// The values' table. The default is `cache`.
    pub table: String,
    /// The locks' table. The default is `cache_locks`.
    pub lock_table: String,
}

impl Default for DatabaseStoreSettings {
    fn default() -> Self {
        Self {
            connection: String::new(),
            table: "cache".into(),
            lock_table: "cache_locks".into(),
        }
    }
}

/// A database cache store on one named connection. Wrap it in
/// [`TenantStore`](super::TenantStore); the package's `tenancy-database` driver does.
pub struct DatabaseStore {
    database: Arc<DatabaseManager>,
    connection: String,
    table: String,
    lock_table: String,
}

impl std::fmt::Debug for DatabaseStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DatabaseStore")
            .field("connection", &self.connection)
            .field("table", &self.table)
            .field("lock_table", &self.lock_table)
            .finish_non_exhaustive()
    }
}

/// Whether `name` is letters, digits and `_`, optionally schema-qualified with one `.`.
fn is_table_name(name: &str) -> bool {
    let mut parts = name.split('.');
    let valid = |part: &str| {
        !part.is_empty()
            && !part.starts_with(|c: char| c.is_ascii_digit())
            && part.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    let first = parts.next().is_some_and(valid);
    let second = parts.next().is_none_or(valid);
    first && second && parts.next().is_none()
}

/// The longest key the framework's `cache` and `cache_locks` tables hold: `string("key")`, 255
/// characters. Keys are counted with the tenant's segment and the cache prefix.
pub const MAX_KEY_LENGTH: usize = 255;

/// `key`, unless it's longer than the key columns hold. MySQL without strict mode would cut it to
/// fit, so two long keys that share their first 255 characters would be one; PostgreSQL would
/// refuse the write with a database error. Refused before any query, on every driver.
fn checked(key: &str) -> laravel::Result<&str> {
    let length = key.chars().count();
    if length > MAX_KEY_LENGTH {
        return Err(laravel::Error::msg(format!(
            "the cache key `{}…` is {length} characters with its tenant segment and prefix; the tenancy-database store holds keys of up to {MAX_KEY_LENGTH}",
            key.chars().take(48).collect::<String>()
        )));
    }
    Ok(key)
}

impl DatabaseStore {
    /// A store on `connection` of `database`, with `settings`' tables.
    ///
    /// # Errors
    ///
    /// Fails when a table isn't a plain identifier, or the connection name is empty.
    pub fn new(
        database: Arc<DatabaseManager>,
        connection: &str,
        settings: &DatabaseStoreSettings,
    ) -> laravel::Result<Self> {
        if connection.is_empty() {
            return Err(laravel::Error::msg(
                "the tenancy-database cache store needs a connection",
            ));
        }
        for table in [&settings.table, &settings.lock_table] {
            if !is_table_name(table) {
                return Err(laravel::Error::msg(format!(
                    "the cache table `{table}` must be letters, digits and underscores, optionally schema-qualified"
                )));
            }
        }
        Ok(Self {
            database,
            connection: connection.to_owned(),
            table: settings.table.clone(),
            lock_table: settings.lock_table.clone(),
        })
    }

    fn connection(&self) -> laravel::Result<AnyConnection> {
        self.database.connection(&self.connection)
    }

    /// Locks stay outside any open transaction, so other connections see a lock while it's held.
    /// On SQLite, which allows one writer, a lock outside would wait for a transaction that has
    /// written, so it joins the transaction there, as the framework's store does.
    fn lock_connection(&self) -> laravel::Result<AnyConnection> {
        let connection = self.connection()?;
        Ok(match connection.driver() {
            Driver::Sqlite => connection,
            _ => connection.outside_transaction(),
        })
    }

    fn values(&self) -> laravel::Result<Builder> {
        Ok(self.connection()?.table(self.table.as_str()))
    }

    fn locks(&self) -> laravel::Result<Builder> {
        Ok(self.lock_connection()?.table(self.lock_table.as_str()))
    }

    fn value_expiration(&self, ttl: Duration) -> laravel::Result<Timestamp> {
        Ok(expiration(
            ttl,
            self.connection()?.configuration().time_precision,
        ))
    }

    fn lock_expiration(&self, ttl: Duration) -> laravel::Result<Timestamp> {
        Ok(expiration(
            ttl,
            self.lock_connection()?.configuration().time_precision,
        ))
    }
}

impl Store for DatabaseStore {
    async fn get(&self, key: &str) -> laravel::Result<Option<String>> {
        let key = checked(key)?;
        let values = self.values()?.filter(col("key").eq(key));
        let row = values
            .clone()
            .select(["value", "expiration"])
            .into_query()
            .retry_on_lost_connection()
            .select_one_as::<(String, Timestamp)>()
            .await?;
        let Some((value, expiration)) = row else {
            return Ok(None);
        };
        let now = now();
        if expiration <= now {
            values.filter(col("expiration").le(now)).delete().await?;
            return Ok(None);
        }
        Ok(Some(value))
    }

    async fn put(&self, key: &str, value: String, ttl: Duration) -> laravel::Result<()> {
        self.put_many(vec![(key.to_owned(), value)], ttl).await
    }

    async fn add(&self, key: &str, value: String, ttl: Duration) -> laravel::Result<bool> {
        let key = checked(key)?;
        let values = self.values()?;
        values
            .clone()
            .filter(col("key").eq(key) & col("expiration").le(now()))
            .delete()
            .await?;
        let inserted = values
            .insert_or_ignore(
                values! { key: key, value: value, expiration: self.value_expiration(ttl)? },
            )
            .await?;
        Ok(inserted > 0)
    }

    async fn increment(&self, key: &str, by: i64) -> laravel::Result<Option<i64>> {
        let key = checked(key)?;
        let values = self.values()?.filter(col("key").eq(key));
        loop {
            let row = values
                .clone()
                .select(["value", "expiration"])
                .lock_for_update()
                .first::<(String, Timestamp)>()
                .await?;
            let Some((current, expires)) = row else {
                return Ok(None);
            };
            if expires <= now() {
                return Ok(None);
            }
            let value = add_to_integer(key, &current, by)?;
            if by == 0 {
                return Ok(Some(value));
            }
            // Only if no one changed it since the read; otherwise read again.
            let updated = values
                .clone()
                .filter(col("value").eq(current))
                .update(values! { value: value.to_string() })
                .await?;
            if updated > 0 {
                return Ok(Some(value));
            }
        }
    }

    async fn forget(&self, key: &str) -> laravel::Result<bool> {
        let key = checked(key)?;
        let values = self.values()?.filter(col("key").eq(key));
        let now = now();
        let removed = values
            .clone()
            .filter(col("expiration").gt(now))
            .delete()
            .await?;
        if removed > 0 {
            return Ok(true);
        }
        values.filter(col("expiration").le(now)).delete().await?;
        Ok(false)
    }

    async fn flush(&self) -> laravel::Result<()> {
        self.values()?.delete().await?;
        Ok(())
    }

    async fn compare_and_swap(
        &self,
        key: &str,
        current: Option<&str>,
        new: String,
        ttl: Duration,
    ) -> laravel::Result<bool> {
        let key = checked(key)?;
        let Some(current) = current else {
            return self.add(key, new, ttl).await;
        };
        let swapped = self
            .values()?
            .filter(col("key").eq(key) & col("value").eq(current) & col("expiration").gt(now()))
            .update(values! { value: new, expiration: self.value_expiration(ttl)? })
            .await?;
        Ok(swapped > 0)
    }

    async fn touch(&self, key: &str, ttl: Duration) -> laravel::Result<bool> {
        let key = checked(key)?;
        let touched = self
            .values()?
            .filter(col("key").eq(key) & col("expiration").gt(now()))
            .update(values! { expiration: self.value_expiration(ttl)? })
            .await?;
        Ok(touched > 0)
    }

    async fn many(&self, keys: &[String]) -> laravel::Result<Vec<Option<String>>> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        for key in keys {
            checked(key)?;
        }
        let rows = self
            .values()?
            .select(["key", "value", "expiration"])
            .filter(col("key").is_in(keys))
            .into_query()
            .retry_on_lost_connection()
            .select_as::<(String, String, Timestamp)>()
            .await?;
        let now = now();
        let found: HashMap<String, String> = rows
            .into_iter()
            .filter(|(_, _, expiration)| *expiration > now)
            .map(|(key, value, _)| (key, value))
            .collect();
        Ok(keys.iter().map(|key| found.get(key).cloned()).collect())
    }

    async fn put_many(&self, values: Vec<(String, String)>, ttl: Duration) -> laravel::Result<()> {
        // One statement can't change a row twice, so a repeated key keeps its last value.
        let mut unique: Vec<(String, String)> = Vec::with_capacity(values.len());
        let mut positions = HashMap::new();
        for (key, value) in values {
            checked(&key)?;
            if let Some(&position) = positions.get(&key) {
                unique[position] = (key, value);
            } else {
                positions.insert(key.clone(), unique.len());
                unique.push((key, value));
            }
        }
        let expiration = self.value_expiration(ttl)?;
        let rows: Vec<Values> = unique
            .into_iter()
            .map(|(key, value)| values! { key: key, value: value, expiration: expiration })
            .collect();
        self.values()?
            .upsert(rows, ["key"], ["value", "expiration"])
            .await?;
        Ok(())
    }

    async fn prune(&self) -> laravel::Result<bool> {
        let now = now();
        for table in [self.values()?, self.locks()?] {
            table.filter(col("expiration").le(now)).delete().await?;
        }
        Ok(true)
    }

    async fn acquire_lock(&self, name: &str, owner: &str, ttl: Duration) -> laravel::Result<bool> {
        let name = checked(name)?;
        let locks = self.locks()?;
        let expiration = self.lock_expiration(ttl)?;
        let inserted = locks
            .insert_or_ignore(values! { key: name, owner: owner, expiration: expiration })
            .await?;
        Ok(inserted > 0
            || locks
                .filter(col("key").eq(name) & col("expiration").le(now()))
                .update(values! { owner: owner, expiration: expiration })
                .await?
                > 0)
    }

    async fn release_lock(&self, name: &str, owner: &str) -> laravel::Result<bool> {
        let name = checked(name)?;
        let released = self
            .locks()?
            .filter(col("key").eq(name) & col("owner").eq(owner) & col("expiration").gt(now()))
            .delete()
            .await?;
        Ok(released > 0)
    }

    async fn force_release_lock(&self, name: &str) -> laravel::Result<()> {
        let name = checked(name)?;
        self.locks()?.filter(col("key").eq(name)).delete().await?;
        Ok(())
    }

    async fn refresh_lock(&self, name: &str, owner: &str, ttl: Duration) -> laravel::Result<bool> {
        let name = checked(name)?;
        let refreshed = self
            .locks()?
            .filter(col("key").eq(name) & col("owner").eq(owner) & col("expiration").gt(now()))
            .update(values! { expiration: self.lock_expiration(ttl)? })
            .await?;
        Ok(refreshed > 0)
    }

    async fn lock_owner(&self, name: &str) -> laravel::Result<Option<String>> {
        let name = checked(name)?;
        self.locks()?
            .filter(col("key").eq(name) & col("expiration").gt(now()))
            .use_write_connection()
            .value("owner")
            .await
    }
}

/// `current`, a stored integer, plus `by`. Fails when it isn't an integer, or on overflow.
fn add_to_integer(key: &str, current: &str, by: i64) -> laravel::Result<i64> {
    let value: i64 = current.trim().parse().map_err(|_| {
        laravel::Error::msg(format!("the cached value of `{key}` isn't an integer"))
    })?;
    value.checked_add(by).ok_or_else(|| {
        laravel::Error::msg(format!(
            "incrementing the cached value of `{key}` overflowed"
        ))
    })
}

/// The system's time, as the framework's database store reads it (not the testing clock).
fn now() -> Timestamp {
    Timestamp::now()
}

/// When a value or lock with this lifetime expires, rounded up to the connection's `precision`
/// (the fractional digits of seconds it keeps), so truncation on write never expires it early.
fn expiration(ttl: Duration, precision: u8) -> Timestamp {
    let Ok(expires) = now().checked_add(ttl) else {
        return Timestamp::MAX;
    };
    let step = 10_i128.pow(9 - u32::from(precision.min(9)));
    let nanoseconds = expires.as_nanosecond();
    let rounded = nanoseconds + (step - nanoseconds.rem_euclid(step)) % step;
    Timestamp::from_nanosecond(rounded).unwrap_or(Timestamp::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expirations_round_up_to_the_connections_precision() {
        let now = now();
        let whole = expiration(Duration::from_millis(1500), 0);
        assert!(whole >= now + Duration::from_millis(1500) && whole.subsec_nanosecond() == 0);
        let micros = expiration(Duration::from_nanos(1), 6);
        assert!(micros > now && micros.subsec_nanosecond() % 1000 == 0);
        assert_eq!(expiration(Duration::MAX, 6), Timestamp::MAX);
    }

    #[test]
    fn integers_add_and_refuse_overflow() {
        assert_eq!(add_to_integer("k", "41", 1).unwrap(), 42);
        assert_eq!(add_to_integer("k", "-3", -2).unwrap(), -5);
        assert!(add_to_integer("k", "\"x\"", 1).is_err());
        assert!(add_to_integer("k", &i64::MAX.to_string(), 1).is_err());
    }

    #[test]
    fn table_names_are_plain_identifiers() {
        for good in ["cache", "cache_locks", "app.cache", "c2"] {
            assert!(is_table_name(good), "{good}");
        }
        for bad in ["", "2cache", "cache;", "a.b.c", "a.", "ca che", "\"cache\""] {
            assert!(!is_table_name(bad), "{bad}");
        }
    }
}
