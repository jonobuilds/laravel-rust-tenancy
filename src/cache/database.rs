//! A database cache store on the central connection, for [`TenantStore`](super::TenantStore).
//!
//! Laravel Rust's own `database` store isn't public, so a package can't wrap it (see
//! `UPSTREAM_ISSUE.md`, issue 3). This is the same store, on the same `cache` and `cache_locks`
//! tables that `laravel::cache::tables!()` creates, written against the public query builder. It
//! always names its connection, so inside a tenant scope, where the default connection is the
//! tenant's, it still reads and writes the central tables.
//!
//! It differs from the framework's store where a write's row count is the answer: taking a lock,
//! adding a value, and counting. Laravel Rust sends a statement once more after a lost
//! connection, and if the first run had committed, the second changes nothing, so our own lock
//! would be reported as someone else's until it expired. Those writes run [`once`] instead.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use laravel::cache::Store;
use laravel::db::{Builder, Connection, DatabaseManager, Driver, Values, col, values};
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

/// The longest key stored as it is: the length of the framework's `cache` and `cache_locks`
/// tables' `string("key")`, 255 characters. Keys are counted with the tenant's segment and the
/// cache prefix. A longer one is stored as a hash.
pub const MAX_KEY_LENGTH: usize = 255;

/// What the key of a hashed key starts with.
const HASHED: &str = "sha256:";

/// What `key` is stored as: itself, or if it's longer than the key columns hold, a hash of all of
/// it, as the framework's own store does. MySQL without strict mode would cut it to fit, so two
/// long keys that share their first 255 characters would be one.
///
/// The hash covers the tenant's segment, which starts the key, so two tenants' long keys stay
/// apart. A short key that's spelled like a hash is hashed too, so it's never a long key's.
fn stored(key: &str) -> Cow<'_, str> {
    use sha2::Digest as _;
    use std::fmt::Write as _;
    let fits = key.len() <= MAX_KEY_LENGTH || key.chars().count() <= MAX_KEY_LENGTH;
    if fits && !key.starts_with(HASHED) {
        return Cow::Borrowed(key);
    }
    let mut hashed = String::from(HASHED);
    for byte in sha2::Sha256::digest(key.as_bytes()) {
        let _ = write!(hashed, "{byte:02x}");
    }
    Cow::Owned(hashed)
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

    fn connection(&self) -> laravel::Result<Connection> {
        self.database.connection(&self.connection)
    }

    /// Locks stay outside any open transaction, so other connections see a lock while it's held.
    /// On SQLite, which allows one writer, a lock outside would wait for a transaction that has
    /// written, so it joins the transaction there, as the framework's store does.
    fn lock_connection(&self) -> laravel::Result<Connection> {
        let connection = self.connection()?;
        Ok(match connection.driver() {
            Driver::Sqlite => connection,
            _ => connection.outside_transaction(),
        })
    }

    /// The lock table for a write [`once`] runs: on the plain connection, which joins the
    /// transaction `once` opens.
    fn locks_in_transaction(&self) -> laravel::Result<Builder> {
        Ok(self.connection()?.table(self.lock_table.as_str()))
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
        let stored = stored(key);
        let key = &*stored;
        let values = self.values()?.filter(col("key").eq(key));
        let row = values
            .clone()
            .select(["value", "expiration"])
            .first::<(String, Timestamp)>()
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
        let stored = stored(key);
        let key = &*stored;
        let values = self.values()?;
        values
            .clone()
            .filter(col("key").eq(key) & col("expiration").le(now()))
            .delete()
            .await?;
        let connection = self.connection()?;
        let precision = connection.configuration().time_precision;
        once(
            &connection,
            || expiration(ttl, precision),
            |expiration| {
                values.clone().insert_or_ignore(
                    values! { key: key, value: value.as_str(), expiration: expiration },
                )
            },
            |expiration| {
                let equal = values
                    .clone()
                    .filter(col("key").eq(key) & col("value").eq(value.as_str()))
                    .use_write_connection();
                async move {
                    Ok(
                        match is_the_one(equal.value("expiration").await?, expiration) {
                            // Only microseconds tell our value from an equal one another process
                            // added after ours was rolled back, and "for ever" is the same for all.
                            Some(true) if precision < 6 || expiration == for_ever() => None,
                            found => found,
                        },
                    )
                }
            },
        )
        .await
    }

    async fn increment(&self, key: &str, by: i64) -> laravel::Result<Option<i64>> {
        let values = self.values()?.filter(col("key").eq(&*stored(key)));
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
            let new = value.to_string();
            let updated = once(
                &self.connection()?,
                || (),
                |()| {
                    values
                        .clone()
                        .filter(col("value").eq(current.as_str()))
                        .update(values! { value: new.as_str() })
                },
                // Whatever the value is now, others may have counted to it, so it doesn't say
                // whether ours did.
                |()| async { Ok(None) },
            )
            .await?;
            if updated {
                return Ok(Some(value));
            }
        }
    }

    async fn forget(&self, key: &str) -> laravel::Result<bool> {
        let stored = stored(key);
        let key = &*stored;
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
        let Some(current) = current else {
            return self.add(key, new, ttl).await;
        };
        let stored = stored(key);
        let key = &*stored;
        // Not `once`: this runs for every rate-limited request, and its callers read the value and
        // try again when it's refused. After a lost reply the rate limiter counts an attempt
        // twice, so it can refuse early but never late.
        let swapped = self
            .values()?
            .filter(col("key").eq(key) & col("value").eq(current) & col("expiration").gt(now()))
            .update(values! { value: new, expiration: self.value_expiration(ttl)? })
            .await?;
        Ok(swapped > 0)
    }

    async fn touch(&self, key: &str, ttl: Duration) -> laravel::Result<bool> {
        let stored = stored(key);
        let key = &*stored;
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
        let keys: Vec<Cow<'_, str>> = keys.iter().map(|key| stored(key)).collect();
        let lookup: Vec<&str> = keys.iter().map(Cow::as_ref).collect();
        let rows = self
            .values()?
            .select(["key", "value", "expiration"])
            .filter(col("key").is_in(&lookup))
            .get::<(String, String, Timestamp)>()
            .await?;
        let now = now();
        let found: HashMap<String, String> = rows
            .into_iter()
            .filter(|(_, _, expiration)| *expiration > now)
            .map(|(key, value, _)| (key, value))
            .collect();
        Ok(lookup.iter().map(|key| found.get(*key).cloned()).collect())
    }

    async fn put_many(&self, values: Vec<(String, String)>, ttl: Duration) -> laravel::Result<()> {
        // One statement can't change a row twice, so a repeated key keeps its last value.
        let mut unique: Vec<(String, String)> = Vec::with_capacity(values.len());
        let mut positions = HashMap::new();
        for (key, value) in values {
            let key = stored(&key).into_owned();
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
        let stored = stored(name);
        let name = &*stored;
        let connection = self.lock_connection()?;
        let precision = connection.configuration().time_precision;
        let expires = || expiration(ttl, precision);
        let mine = self
            .locks()?
            .filter(col("key").eq(name) & col("owner").eq(owner))
            .use_write_connection();
        let is_ours = |expiration: Timestamp| {
            let ours = mine.clone();
            async move {
                let found = is_the_one(ours.value("expiration").await?, expiration);
                Ok(found.map(|ours| ours && expiration > now()))
            }
        };

        let locks = self.locks_in_transaction()?;
        let insert = |expiration| {
            locks
                .clone()
                .insert_or_ignore(values! { key: name, owner: owner, expiration: expiration })
        };
        if once(&connection, expires, insert, is_ours).await? {
            return Ok(true);
        }
        let take_over = |expiration| {
            locks
                .clone()
                .filter(col("key").eq(name) & col("expiration").le(now()))
                .update(values! { owner: owner, expiration: expiration })
        };
        once(&connection, expires, take_over, is_ours).await
    }

    async fn release_lock(&self, name: &str, owner: &str) -> laravel::Result<bool> {
        let stored = stored(name);
        let name = &*stored;
        let released = self
            .locks()?
            .filter(col("key").eq(name) & col("owner").eq(owner) & col("expiration").gt(now()))
            .delete()
            .await?;
        Ok(released > 0)
    }

    async fn force_release_lock(&self, name: &str) -> laravel::Result<()> {
        let stored = stored(name);
        let name = &*stored;
        self.locks()?.filter(col("key").eq(name)).delete().await?;
        Ok(())
    }

    async fn refresh_lock(&self, name: &str, owner: &str, ttl: Duration) -> laravel::Result<bool> {
        let stored = stored(name);
        let name = &*stored;
        let refreshed = self
            .locks()?
            .filter(col("key").eq(name) & col("owner").eq(owner) & col("expiration").gt(now()))
            .update(values! { expiration: self.lock_expiration(ttl)? })
            .await?;
        Ok(refreshed > 0)
    }

    async fn lock_owner(&self, name: &str) -> laravel::Result<Option<String>> {
        let stored = stored(name);
        let name = &*stored;
        self.locks()?
            .filter(col("key").eq(name) & col("expiration").gt(now()))
            .use_write_connection()
            .value("owner")
            .await
    }
}

/// Run `write`, one statement whose answer is whether it changed a row, so that it never runs
/// twice.
///
/// The framework repeats a statement after a lost connection, except in a transaction. So the
/// statement gets a transaction of its own on `connection`, and a lost connection means one of
/// two things:
///
/// - before `write` answered: the server rolls it back, so it's safe to start again;
/// - after, while committing: it may have committed. `landed` looks for it: `Some(true)` when it
///   did, `Some(false)` when it isn't there (so start again), `None` when that can't be told,
///   which returns the lost connection as the error.
///
/// `stamp` is made anew for each try, and tells the row it writes from everyone else's.
///
/// Because the answer is known before the commit, a write that changed nothing is never taken for
/// one that did: a second acquire by a lock's own owner still fails.
///
/// It runs `write` as it is in a transaction the caller already has open, which the framework
/// doesn't repeat, and on SQLite, which has no connection to lose.
async fn once<T, W, L>(
    connection: &Connection,
    stamp: impl Fn() -> T,
    write: impl Fn(T) -> W,
    landed: impl Fn(T) -> L,
) -> laravel::Result<bool>
where
    T: Copy,
    W: Future<Output = laravel::Result<u64>>,
    L: Future<Output = laravel::Result<Option<bool>>>,
{
    if connection.driver() == Driver::Sqlite || connection.in_transaction() {
        return Ok(write(stamp()).await? > 0);
    }
    let mut retried = false;
    // A try that changed a row, lost its commit, and wasn't there when it was looked for.
    let mut missing = None;
    loop {
        // The try's stamp, and whether it changed a row, once the server has said.
        let mut answer = None;
        let ended = Box::pin(connection.transaction(async |_tx| {
            // Once connected, which can take longer than a short lock lasts.
            let this = stamp();
            answer = Some((this, write(this).await? > 0));
            Ok(())
        }))
        .await;
        let lost = match ended {
            Ok(()) => None,
            Err(error) if laravel::db::is_lost_connection(&error) => Some(error),
            Err(error) => return Err(error),
        };
        match (answer, lost) {
            (Some((_, true)), None) => return Ok(true),
            // Nothing to commit. Unless the row in the way is the first try's, whose commit was
            // still running when it was looked for.
            (Some((_, false)), _) => {
                return match missing {
                    Some((first, error)) => landed(first).await?.ok_or(error),
                    None => Ok(false),
                };
            }
            (Some((this, true)), Some(error)) => match landed(this).await? {
                Some(true) => return Ok(true),
                Some(false) if !retried => missing = Some((this, error)),
                _ => return Err(error),
            },
            (None, Some(error)) if retried => return Err(error),
            // Rolled back. With no answer there's always an error, so nothing else gets here.
            (None, _) => {}
        }
        retried = true;
    }
}

/// Whether a row that expires at `found` is the one written to expire at `written`: `None` when
/// that can't be told, because the column keeps fewer digits of the seconds than the connection's
/// `time_precision` says, and `found` could be `written` rounded.
fn is_the_one(found: Option<Timestamp>, written: Timestamp) -> Option<bool> {
    let Some(found) = found else {
        return Some(false);
    };
    let (kept, wanted) = (found.as_nanosecond(), written.as_nanosecond());
    let rounded = (0..6).any(|digits| {
        let step = 10_i128.pow(9 - digits);
        kept % step == 0 && wanted % step != 0 && (kept - wanted).abs() < step
    });
    if rounded { None } else { Some(kept == wanted) }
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
///
/// Never finer than microseconds, which is all a database keeps, so the row that's read back is
/// equal to it.
fn expiration(ttl: Duration, precision: u8) -> Timestamp {
    let Ok(expires) = now().checked_add(ttl) else {
        return for_ever();
    };
    let step = 10_i128.pow(9 - u32::from(precision.min(6)));
    let nanoseconds = expires.as_nanosecond();
    let rounded = nanoseconds + (step - nanoseconds.rem_euclid(step)) % step;
    Timestamp::from_nanosecond(rounded).unwrap_or_else(|_| for_ever())
}

/// The expiration of what never expires: the last whole second, which any column keeps exactly.
fn for_ever() -> Timestamp {
    Timestamp::from_second(Timestamp::MAX.as_second()).unwrap_or(Timestamp::MAX)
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
        assert_eq!(expiration(Duration::MAX, 6), for_ever());
        assert_eq!(for_ever().subsec_nanosecond(), 0);
        assert_eq!(
            expiration(Duration::from_nanos(1), 9).subsec_nanosecond() % 1000,
            0
        );
    }

    #[test]
    fn a_row_is_known_by_its_expiration_unless_the_column_rounded_it() {
        let written: Timestamp = "2030-01-01T00:00:00.654321Z".parse().unwrap();
        let at = |text: &str| Some(text.parse().unwrap());
        assert_eq!(is_the_one(Some(written), written), Some(true));
        assert_eq!(is_the_one(None, written), Some(false));
        assert_eq!(
            is_the_one(at("2030-01-01T00:00:00.654322Z"), written),
            Some(false)
        );
        assert_eq!(is_the_one(at("2030-01-01T00:00:01Z"), written), None);
        assert_eq!(is_the_one(at("2030-01-01T00:00:00Z"), written), None);
        assert_eq!(is_the_one(at("2030-01-01T00:00:02Z"), written), Some(false));
        assert_eq!(is_the_one(at("2030-01-01T00:00:00.654Z"), written), None);
        assert_eq!(
            is_the_one(at("2030-01-01T00:00:00.656Z"), written),
            Some(false)
        );
    }

    #[test]
    fn only_a_key_that_fits_is_stored_as_it_is() {
        let fits = "é".repeat(MAX_KEY_LENGTH);
        assert_eq!(stored(&fits), fits);
        let long = "k".repeat(MAX_KEY_LENGTH + 1);
        let hashed = stored(&long).into_owned();
        assert_eq!(hashed.len(), HASHED.len() + 64);
        assert_ne!(hashed, stored(&format!("{long}2")));
        // The two tenants' segments are in the hash.
        let of = |tenant: &str| stored(&format!("tenant:{tenant}:{long}")).into_owned();
        assert_ne!(of("acme"), of("globex"));
        // A short key can't be spelled to meet a long key's row.
        assert_ne!(stored(&hashed), hashed);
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
