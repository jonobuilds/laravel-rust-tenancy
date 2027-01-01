//! Per-tenant settings: named values each tenant keeps for itself, such as its display name or
//! the address its emails come from.
//!
//! The framework reads its configuration once, at boot, for the whole process. It has no way yet
//! to change a value for one tenant's scope (the package's upstream draft 9 asks for one). Until
//! it does, **this store is the package's answer to per-tenant configuration**: keep what varies
//! by tenant here, and read it where the code would otherwise read `laravel::config()`.
//!
//! Settings live in one central table, `tenant_settings`, that [`migrations`] creates. Values are
//! stored as JSON and read back as any `serde` type. **Every function runs inside a tenant scope
//! and reads or writes only that tenant's settings**; outside one it fails with
//! [`TenancyError::NoTenant`], so tenant code can't read another tenant's settings by name, and
//! central code can't read settings without saying whose. Central code that manages a tenant's
//! settings enters the tenant first:
//!
//! ```no_run
//! use laravel_rust_tenancy::{TenantKey, Tenants, settings};
//!
//! # async fn example(tenants: &Tenants) -> laravel::Result<()> {
//! // Inside a tenant scope, in a request or a job:
//! settings::set("invoice.footer", &"Thanks for your business")?.await?;
//! let footer: Option<String> = settings::get("invoice.footer").await?;
//! let reminders: u32 = settings::get_or("invoice.reminders", 3).await?;
//!
//! // From central code: enter the tenant first.
//! let acme = tenants.find(&TenantKey::parse("acme")?).await?.expect("acme exists");
//! acme.run(async { settings::set_app_name("Acme Portal").await }).await?;
//! # Ok(()) }
//! ```
//!
//! **Reads are cached** in the tenant's cache ([`TenantCache`] on the default store), one map
//! per tenant. A write through this module takes effect at once in every process that shares the
//! cache store. A row changed directly in the database shows up within [`CACHE_TTL`].

use std::collections::BTreeMap;

use laravel::mail::Address;
use laravel::model::model;
use laravel::time::{Timestamp, ToSpan as _};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::cache::TenantCache;
use crate::{TenancyError, TenantKey, tenancy};

/// The setting [`app_name`] reads.
pub const APP_NAME: &str = "app.name";
/// The setting [`mail_from`] reads the address from.
pub const MAIL_FROM_ADDRESS: &str = "mail.from.address";
/// The setting [`mail_from`] reads the display name from.
pub const MAIL_FROM_NAME: &str = "mail.from.name";
/// The setting [`mail_reply_to`] reads.
pub const MAIL_REPLY_TO: &str = "mail.reply_to.address";

/// How long a tenant's settings stay cached before they're read again.
pub const CACHE_TTL: std::time::Duration = std::time::Duration::from_mins(5);

/// The longest a setting's name may be, in bytes.
pub const MAX_NAME_LENGTH: usize = 191;
/// The longest a setting's value may be, as JSON, in bytes.
pub const MAX_VALUE_LENGTH: usize = 60_000;

/// [`CACHE_TTL`] times `times`, in whole seconds, as the cache takes it.
fn ttl_seconds(times: u64) -> i64 {
    i64::try_from(CACHE_TTL.as_secs() * times).unwrap_or(i64::MAX)
}

/// The cache key of the current version of a tenant's settings, under the tenant's prefix.
const VERSION_KEY: &str = "tenancy:settings:version";

/// The migration that creates the central `tenant_settings` table. Register it with
/// `Application::configure().with_migrations(..)` and run `migrate`.
#[must_use]
pub fn migrations() -> laravel::db::Migrations {
    setting_table_migrations()
}

laravel::db::migrations!(fn setting_table_migrations = "src/settings/migrations");

/// A row of the central `tenant_settings` table: one setting of one tenant.
#[model(table = "tenant_settings")]
pub struct TenantSetting {
    /// The row's id.
    pub id: i64,
    /// The tenant the setting belongs to.
    pub tenant_key: String,
    /// The setting's name.
    pub name: String,
    /// The value, as JSON.
    pub value: String,
    /// When the setting was first set.
    pub created_at: Option<Timestamp>,
    /// When it was last changed.
    pub updated_at: Option<Timestamp>,
}

fn invalid(name: &str, reason: &'static str) -> laravel::Error {
    TenancyError::InvalidSetting {
        name: name.chars().take(MAX_NAME_LENGTH).collect(),
        reason,
    }
    .into_error()
}

/// Check a setting's name: 1 to 191 bytes, no control characters.
fn check_name(name: &str) -> laravel::Result<()> {
    if name.is_empty() || name.len() > MAX_NAME_LENGTH {
        return Err(invalid(name, "a setting's name must be 1 to 191 bytes"));
    }
    if name.chars().any(char::is_control) {
        return Err(invalid(
            name,
            "a setting's name can't hold control characters",
        ));
    }
    Ok(())
}

/// The current tenant's settings, as stored: name to JSON. From the cache when it holds the
/// current version, otherwise from the table, then cached.
async fn load() -> laravel::Result<BTreeMap<String, String>> {
    let key = TenantKey::parse(tenancy::require_key()?)?;
    let cache = TenantCache::default_store()?;
    // A cache that fails is skipped, not trusted: the table is the source of truth.
    let version = cache.get::<String>(VERSION_KEY).await.ok().flatten();
    let map_key = format!("tenancy:settings:{}", version.as_deref().unwrap_or("0"));
    if let Ok(Some(map)) = cache.get::<BTreeMap<String, String>>(&map_key).await {
        return Ok(map);
    }
    let map = read_table(&key).await?;
    if let Err(error) = cache.put(&map_key, &map, ttl_seconds(1).seconds()).await {
        tracing::warn!(target: "laravel_rust_tenancy", %error, "tenant settings weren't cached");
    }
    Ok(map)
}

/// Every setting of `key`, read from the table and compared byte for byte.
async fn read_table(key: &TenantKey) -> laravel::Result<BTreeMap<String, String>> {
    let rows = rows_of(key, None).await?;
    Ok(rows.into_iter().map(|row| (row.name, row.value)).collect())
}

/// The rows of `key`, optionally for one name, compared byte for byte whatever the collation.
async fn rows_of(key: &TenantKey, name: Option<&str>) -> laravel::Result<Vec<TenantSetting>> {
    let (wanted_key, wanted_name) = (key.to_string(), name.map(str::to_owned));
    let mut rows = Box::pin(tenancy::central(async move {
        let mut query = TenantSetting::query().filter(TenantSetting::tenant_key.eq(wanted_key));
        if let Some(name) = wanted_name {
            query = query.filter(TenantSetting::name.eq(name));
        }
        query.get().await
    }))
    .await?;
    rows.retain(|row| row.tenant_key == key.as_str() && name.is_none_or(|name| row.name == name));
    Ok(rows)
}

/// Point readers at a new version of the current tenant's settings, after a write. A reader that
/// loaded the table before the write caches what it read under the old version, which nobody
/// reads again.
async fn bump_version() -> laravel::Result<()> {
    let cache = TenantCache::default_store()?;
    let version = laravel::str::random(20);
    cache
        .put(VERSION_KEY, version, ttl_seconds(12).seconds())
        .await
}

/// The current tenant's setting `name`, or `None` when it has none.
///
/// # Errors
///
/// [`TenancyError::NoTenant`] outside a tenant scope, [`TenancyError::InvalidSetting`] for a bad
/// name or a stored value that isn't a `T`, and the query's error.
pub async fn get<T: DeserializeOwned>(name: &str) -> laravel::Result<Option<T>> {
    check_name(name)?;
    let map = load().await?;
    map.get(name)
        .map(|json| {
            serde_json::from_str(json)
                .map_err(|_| invalid(name, "the stored value isn't that type"))
        })
        .transpose()
}

/// The current tenant's setting `name`, or `default` when it has none.
///
/// # Errors
///
/// As [`get`].
pub async fn get_or<T: DeserializeOwned>(name: &str, default: T) -> laravel::Result<T> {
    Ok(get(name).await?.unwrap_or(default))
}

/// Every setting of the current tenant, by name, as JSON values.
///
/// # Errors
///
/// [`TenancyError::NoTenant`] outside a tenant scope, and the query's error.
pub async fn all() -> laravel::Result<BTreeMap<String, serde_json::Value>> {
    load()
        .await?
        .into_iter()
        .map(|(name, json)| {
            let value = serde_json::from_str(&json)
                .map_err(|_| invalid(&name, "the stored value isn't JSON"))?;
            Ok((name, value))
        })
        .collect()
}

/// Set the current tenant's setting `name` to `value`.
///
/// It checks the name and value now, in the current scope, and returns the write to await, so
/// `value` needn't outlive the call.
///
/// # Errors
///
/// [`TenancyError::NoTenant`] outside a tenant scope, and [`TenancyError::InvalidSetting`] for a
/// bad name or a value that doesn't serialise or is longer than [`MAX_VALUE_LENGTH`] as JSON.
/// The returned future fails with the query's or the cache's error.
pub fn set<T: Serialize + ?Sized>(
    name: &str,
    value: &T,
) -> laravel::Result<impl Future<Output = laravel::Result<()>> + Send + use<T>> {
    let key = TenantKey::parse(tenancy::require_key()?)?;
    check_name(name)?;
    let json =
        serde_json::to_string(value).map_err(|_| invalid(name, "the value doesn't serialise"))?;
    if json.len() > MAX_VALUE_LENGTH {
        return Err(invalid(
            name,
            "the value is longer than 60,000 bytes as JSON",
        ));
    }
    let name = name.to_owned();
    Ok(async move { write(&key, &name, json).await })
}

/// Store `json` as `key`'s setting `name`, then bump the version.
async fn write(key: &TenantKey, name: &str, json: String) -> laravel::Result<()> {
    let existing = rows_of(key, Some(name)).await?;
    if let Some(row) = existing.into_iter().next() {
        let id = row.id;
        Box::pin(tenancy::central(async move {
            TenantSetting::query()
                .filter(TenantSetting::id.eq(id))
                .update()
                .value(json)
                .await
        }))
        .await?;
    } else {
        let (new_key, new_name, value) = (key.to_string(), name.to_owned(), json.clone());
        let created = Box::pin(tenancy::central(async move {
            TenantSetting::create()
                .tenant_key(new_key)
                .name(new_name)
                .value(value)
                .await
        }))
        .await;
        if let Err(error) = created {
            // Set at the same time by another process: the unique index kept one, so update it.
            let Some(row) = rows_of(key, Some(name)).await?.into_iter().next() else {
                return Err(error);
            };
            let id = row.id;
            Box::pin(tenancy::central(async move {
                TenantSetting::query()
                    .filter(TenantSetting::id.eq(id))
                    .update()
                    .value(json)
                    .await
            }))
            .await?;
        }
    }
    bump_version().await
}

/// Remove the current tenant's setting `name`. Returns whether it had one.
///
/// # Errors
///
/// [`TenancyError::NoTenant`] outside a tenant scope, [`TenancyError::InvalidSetting`] for a bad
/// name, and the query's or the cache's error.
pub async fn forget(name: &str) -> laravel::Result<bool> {
    let key = TenantKey::parse(tenancy::require_key()?)?;
    check_name(name)?;
    let ids: Vec<i64> = rows_of(&key, Some(name))
        .await?
        .into_iter()
        .map(|row| row.id)
        .collect();
    if ids.is_empty() {
        return Ok(false);
    }
    Box::pin(tenancy::central(async move {
        TenantSetting::query()
            .filter(TenantSetting::id.is_in(ids))
            .delete()
            .await
    }))
    .await?;
    bump_version().await?;
    Ok(true)
}

/// Remove every setting of the current tenant, for a tenant being deleted. Returns how many
/// went.
///
/// # Errors
///
/// [`TenancyError::NoTenant`] outside a tenant scope, and the query's or the cache's error.
pub async fn forget_all() -> laravel::Result<u64> {
    let key = TenantKey::parse(tenancy::require_key()?)?;
    let ids: Vec<i64> = rows_of(&key, None)
        .await?
        .into_iter()
        .map(|row| row.id)
        .collect();
    if ids.is_empty() {
        return Ok(0);
    }
    let deleted = Box::pin(tenancy::central(async move {
        TenantSetting::query()
            .filter(TenantSetting::id.is_in(ids))
            .delete()
            .await
    }))
    .await?;
    bump_version().await?;
    Ok(deleted)
}

/// Check a value that ends up in an email header or a page title: no control characters, so no
/// line break can start another header.
fn check_header_text(name: &str, value: &str) -> laravel::Result<()> {
    if value.trim().is_empty() {
        return Err(invalid(name, "the value is empty"));
    }
    if value.chars().any(char::is_control) {
        return Err(invalid(name, "the value can't hold control characters"));
    }
    if value.len() > 320 {
        return Err(invalid(name, "the value is longer than 320 bytes"));
    }
    Ok(())
}

/// The current tenant's application name: its [`APP_NAME`] setting, or the configured
/// `APP_NAME` when it has none.
///
/// # Errors
///
/// [`TenancyError::NoTenant`] outside a tenant scope, [`TenancyError::InvalidSetting`] when the
/// stored value isn't a string without control characters, and the query's error.
pub async fn app_name() -> laravel::Result<String> {
    match get::<String>(APP_NAME).await? {
        Some(name) => {
            check_header_text(APP_NAME, &name)?;
            Ok(name)
        }
        None => Ok(laravel::config().app.name.clone()),
    }
}

/// Set the current tenant's application name.
///
/// # Errors
///
/// As [`set`], and [`TenancyError::InvalidSetting`] for an empty name, one longer than 320
/// bytes, or one with a control character.
pub async fn set_app_name(name: &str) -> laravel::Result<()> {
    check_header_text(APP_NAME, name)?;
    set(APP_NAME, name)?.await
}

/// The address the current tenant's emails come from, for `Message::from`: its
/// [`MAIL_FROM_ADDRESS`] setting with its [`MAIL_FROM_NAME`] setting, or, without a name, its
/// [`app_name`]. Without an address setting, the configured sender (`MAIL_FROM_ADDRESS` and
/// `MAIL_FROM_NAME`) unchanged.
///
/// ```no_run
/// use laravel::mail::{self, Mailable, Message};
/// use laravel_rust_tenancy::settings;
///
/// # struct Welcome;
/// # impl Mailable for Welcome { fn build(&self) -> laravel::Result<Message> { Ok(Message::new()) } }
/// # async fn example() -> laravel::Result<()> {
/// // Inside the tenant's scope:
/// let from = settings::mail_from().await?;
/// mail::to("ada@example.com").send(WelcomeFrom { from }).await?;
/// # Ok(()) }
/// # struct WelcomeFrom { from: laravel::mail::Address }
/// # impl Mailable for WelcomeFrom {
/// #     fn build(&self) -> laravel::Result<Message> { Ok(Message::new().from(self.from.clone())) }
/// # }
/// ```
///
/// # Errors
///
/// [`TenancyError::NoTenant`] outside a tenant scope, [`TenancyError::InvalidSetting`] when a
/// stored value isn't a string without control characters, or the address has no `@`, and the
/// query's error.
pub async fn mail_from() -> laravel::Result<Address> {
    Ok(own_mail_from()
        .await?
        .unwrap_or_else(|| laravel::config().mail.from.clone()))
}

/// The sender the current tenant set, or `None` when it uses the configured one.
pub(crate) async fn own_mail_from() -> laravel::Result<Option<Address>> {
    let Some(address) = get::<String>(MAIL_FROM_ADDRESS).await? else {
        return Ok(None);
    };
    check_address(MAIL_FROM_ADDRESS, &address)?;
    let name = match get::<String>(MAIL_FROM_NAME).await? {
        Some(name) => {
            check_header_text(MAIL_FROM_NAME, &name)?;
            name
        }
        None => app_name().await?,
    };
    Ok(Some(Address::new(address).with_name(name)))
}

/// The address replies to the current tenant's emails go to, or `None` when it set none.
///
/// # Errors
///
/// As [`mail_from`].
pub async fn mail_reply_to() -> laravel::Result<Option<Address>> {
    let Some(address) = get::<String>(MAIL_REPLY_TO).await? else {
        return Ok(None);
    };
    check_address(MAIL_REPLY_TO, &address)?;
    Ok(Some(Address::new(address)))
}

/// Set the address replies to the current tenant's emails go to, or remove it with `None`.
/// [`mail::from_tenant`](crate::mail::from_tenant) puts it on an email.
///
/// # Errors
///
/// As [`set`], and [`TenancyError::InvalidSetting`] for an address that isn't one.
pub async fn set_mail_reply_to(address: Option<&str>) -> laravel::Result<()> {
    match address {
        Some(address) => {
            check_address(MAIL_REPLY_TO, address)?;
            set(MAIL_REPLY_TO, address)?.await
        }
        None => forget(MAIL_REPLY_TO).await.map(|_| ()),
    }
}

fn check_address(setting: &str, address: &str) -> laravel::Result<()> {
    check_header_text(setting, address)?;
    let valid = address
        .split_once('@')
        .is_some_and(|(local, domain)| !local.is_empty() && domain.contains('.'))
        && !address.contains(char::is_whitespace)
        && !address.contains(['<', '>', ',', ';', '"']);
    if valid {
        Ok(())
    } else {
        Err(invalid(setting, "the value isn't an email address"))
    }
}

/// Set the address the current tenant's emails come from, and optionally its display name.
/// Without a name, the stored name is removed and [`mail_from`] uses the tenant's
/// [`app_name`].
///
/// The mail provider still decides what it will send from: most only send from domains you've
/// verified with them.
///
/// # Errors
///
/// As [`set`], and [`TenancyError::InvalidSetting`] for an address that isn't one, or a name that
/// is empty, longer than 320 bytes, or has a control character.
pub async fn set_mail_from(address: &str, name: Option<&str>) -> laravel::Result<()> {
    check_address(MAIL_FROM_ADDRESS, address)?;
    if let Some(name) = name {
        check_header_text(MAIL_FROM_NAME, name)?;
    }
    set(MAIL_FROM_ADDRESS, address)?.await?;
    match name {
        Some(name) => set(MAIL_FROM_NAME, name)?.await,
        None => forget(MAIL_FROM_NAME).await.map(|_| ()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_header_values_are_checked() {
        assert!(check_name("invoice.footer").is_ok());
        assert!(check_name("").is_err());
        assert!(check_name(&"a".repeat(192)).is_err());
        assert!(check_name("a\nb").is_err());
        assert!(check_header_text("x", "Acme Portal").is_ok());
        assert!(check_header_text("x", "Acme\r\nBcc: all@example.com").is_err());
        assert!(check_header_text("x", "  ").is_err());
        assert!(check_address("x", "billing@acme.test").is_ok());
        for bad in [
            "acme.test",
            "@acme.test",
            "a@b",
            "a b@acme.test",
            "a@acme.test, b@evil.test",
            "Acme <a@acme.test>",
            "a@acme.test\r\nBcc: x@evil.test",
        ] {
            assert!(check_address("x", bad).is_err(), "{bad:?}");
        }
    }
}
