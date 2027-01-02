//! Resource syncing: a central row copied into the tenants that use it, and kept up to date.
//!
//! An application with central accounts that also need a row in each tenant they belong to,
//! such as a user who signs in centrally and appears in each team's own `users` table,
//! implements [`SyncedResource`] for that row. The central row is the source of truth:
//!
//! - [`attach`] records that a tenant holds a copy of the central row and writes the copy.
//! - [`push`] writes the central row into every tenant that holds a copy, after the central row
//!   changes. When the central row is gone, it deletes the copies instead.
//! - [`detach`] deletes one tenant's copy and forgets that the tenant holds one.
//! - `tenants:sync` pushes every recorded copy again, for every resource registered with
//!   [`SyncedResources`]: after a failed push, or to repair copies changed in a tenant.
//!
//! Which tenants hold which rows is recorded centrally, in the `tenant_resources` table that
//! [`migrations`] creates. Each copy is written by the application's own
//! [`save_copy`](SyncedResource::save_copy), **inside the tenant's scope**, as a request for the
//! tenant would write it: to the tenant's database in database-per-tenant mode, and through the
//! tenant model's checks in single-database mode. The functions here run from central code only,
//! and refuse to run inside a tenant scope.
//!
//! Syncing goes one way, from the central row to the copies. A copy changed in a tenant is
//! overwritten by the next push: a tenant can't change the central row, which other tenants see.
//! [`pull`] takes a tenant's change back, for a resource that allows it ([`SyncsBack`]).
//!
//! Calls may overlap, in one process or several. Each copy is written under a lock of its own,
//! and the central row is read again under it, so the copy ends up as the central row was when the
//! last of them wrote it. Call these functions after the central change is committed: another
//! process can't read it before.
//!
//! ```no_run
//! use laravel::model::model;
//! use laravel_rust_tenancy::models::TenantModel as _;
//! use laravel_rust_tenancy::syncing::SyncedResource;
//!
//! /// The central account.
//! #[model(table = "accounts")]
//! pub struct Account { pub id: i64, pub global_id: String, pub name: String, pub email: String }
//!
//! /// Each tenant's copy.
//! #[model(table = "members")]
//! pub struct Member { pub id: i64, pub global_id: String, pub name: String, pub email: String }
//! laravel_rust_tenancy::tenant_model!(Member);
//!
//! struct Accounts;
//!
//! impl SyncedResource for Accounts {
//!     const NAME: &'static str = "accounts";
//!     type Row = Account;
//!
//!     async fn find(global_id: &str) -> laravel::Result<Option<Account>> {
//!         Account::query().filter(Account::global_id.eq(global_id.to_owned())).first().await
//!     }
//!
//!     async fn save_copy(account: &Account) -> laravel::Result<()> {
//!         let existing = Member::for_tenant()?
//!             .filter(Member::global_id.eq(account.global_id.clone()))
//!             .first()
//!             .await?;
//!         match existing {
//!             Some(mut member) => {
//!                 member.update().name(account.name.clone()).email(account.email.clone()).await?;
//!             }
//!             None => {
//!                 Member::create()
//!                     .global_id(account.global_id.clone())
//!                     .name(account.name.clone())
//!                     .email(account.email.clone())
//!                     .await?;
//!             }
//!         }
//!         Ok(())
//!     }
//!
//!     async fn delete_copy(global_id: &str) -> laravel::Result<()> {
//!         Member::for_tenant()?.filter(Member::global_id.eq(global_id.to_owned())).delete().await?;
//!         Ok(())
//!     }
//! }
//! ```

use std::any::TypeId;
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;

use laravel::console::{Console, clap, command};
use laravel::container::Inject;
use laravel::model::model;
use laravel::time::Timestamp;

use crate::{TenancyError, TenantEntry, TenantKey, TenantResults, Tenants, tenancy};

mod lock;

use lock::{CopyLock, CopyLocks};

/// A central row that tenants hold copies of. See the [module](self) documentation.
pub trait SyncedResource: Send + Sync + 'static {
    /// The resource's name, recorded in `tenant_resources`: at most 64 bytes, and unique among
    /// the application's synced resources. Changing it orphans the recorded copies.
    const NAME: &'static str;

    /// The central row, as [`find`](Self::find) reads it.
    type Row: Send + Sync + 'static;

    /// Read the central row with this global id, or `None` when there's none. Runs on the
    /// central connection, outside any tenant scope, once for each copy that's written.
    fn find(global_id: &str) -> impl Future<Output = laravel::Result<Option<Self::Row>>> + Send;

    /// Create or update the current tenant's copy of `row`. Runs inside the tenant's scope.
    fn save_copy(row: &Self::Row) -> impl Future<Output = laravel::Result<()>> + Send;

    /// Delete the current tenant's copy of the row with this global id, if it has one. Runs
    /// inside the tenant's scope.
    fn delete_copy(global_id: &str) -> impl Future<Output = laravel::Result<()>> + Send;
}

/// The migration that creates the central `tenant_resources` table.
#[must_use]
pub fn migrations() -> laravel::db::Migrations {
    resource_table_migrations()
}

laravel::db::migrations!(fn resource_table_migrations = "src/syncing/migrations");

/// A row of `tenant_resources`: the tenant `tenant_key` holds a copy of the central row
/// `global_id` of the resource `resource`.
#[model(table = "tenant_resources")]
pub struct TenantResource {
    /// The row's id.
    pub id: i64,
    /// The resource's [`NAME`](SyncedResource::NAME).
    pub resource: String,
    /// The central row's global id.
    pub global_id: String,
    /// The tenant holding the copy.
    pub tenant_key: String,
    /// When the copy was first recorded.
    pub created_at: Option<Timestamp>,
    /// When the row was last updated.
    pub updated_at: Option<Timestamp>,
}

/// Refuse to run inside a tenant scope: these functions choose their tenants themselves, and
/// tenant code mustn't write into other tenants.
fn central_only() -> laravel::Result<()> {
    match tenancy::current_key() {
        Some(scope) => Err(TenancyError::SyncInTenantScope { scope }.into_error()),
        None => read_from_the_writer(),
    }
}

/// Send the central connection's reads to its writer for the rest of the request or command: a
/// read replica that lags would give an older row, or miss a copy just recorded or forgotten.
fn read_from_the_writer() -> laravel::Result<()> {
    let name = crate::config::with_config(crate::driver::central_connection_name)?;
    laravel::db::connection(&name)?.use_write_connection_when_reading(true);
    Ok(())
}

/// Check a resource's name and a global id before they're stored or compared.
fn check_names<R: SyncedResource>(global_id: &str) -> laravel::Result<()> {
    if R::NAME.is_empty() || R::NAME.len() > 64 || R::NAME.chars().any(char::is_control) {
        return Err(laravel::Error::msg(format!(
            "the synced resource name {:?} must be 1 to 64 bytes, with no control characters",
            R::NAME
        )));
    }
    if global_id.is_empty() || global_id.len() > 191 || global_id.chars().any(char::is_control) {
        return Err(laravel::Error::msg(
            "a synced resource's global id must be 1 to 191 bytes, with no control characters",
        ));
    }
    Ok(())
}

/// The tenants recorded as holding a copy of `R`'s row `global_id`, in key order.
///
/// # Errors
///
/// [`TenancyError::SyncInTenantScope`] inside a tenant scope, or the query's error.
pub async fn tenants_of<R: SyncedResource>(global_id: &str) -> laravel::Result<Vec<TenantKey>> {
    central_only()?;
    check_names::<R>(global_id)?;
    let rows = recorded(R::NAME, Some(global_id), None).await?;
    let mut keys = rows
        .into_iter()
        .map(|row| TenantKey::parse(&row.tenant_key))
        .collect::<laravel::Result<Vec<_>>>()?;
    keys.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    keys.dedup();
    Ok(keys)
}

/// Record that the tenant `key` holds a copy of `R`'s row `global_id`, then write the copy in the
/// tenant's scope. Attaching a tenant that already holds a copy writes it again.
///
/// The record comes first: if writing the copy fails, `tenants:sync` or another `attach` retries
/// it.
///
/// # Errors
///
/// [`TenancyError::SyncInTenantScope`] inside a tenant scope,
/// [`TenancyError::InvalidKey`] for an invalid key, [`TenancyError::NoSuchTenant`] when the
/// directory doesn't know the tenant, [`TenancyError::SyncedResourceNotFound`] when there's no
/// central row, or the error of writing the record or the copy.
pub async fn attach<R: SyncedResource>(
    tenants: &Tenants,
    global_id: &str,
    key: &str,
) -> laravel::Result<()> {
    central_only()?;
    check_names::<R>(global_id)?;
    let key = TenantKey::parse(key)?;
    known(tenants, &key).await?;
    with_copy::<R, _>(global_id, &key, async |lock| {
        // Recorded before anything is read: a push that doesn't see the record listed the tenants
        // before it, so the row it pushes is there to read below, and a removal that doesn't see
        // it removed the tenant before it, so the tenant isn't there to find.
        let new = record(R::NAME, global_id, &key).await?;
        let read = async {
            let entry = known(tenants, &key).await?;
            let row = central_row::<R>(global_id).await?.ok_or_else(|| {
                TenancyError::SyncedResourceNotFound {
                    resource: R::NAME.to_owned(),
                    global_id: global_id.to_owned(),
                }
                .into_error()
            })?;
            Ok((entry, row))
        };
        let (entry, row) = match read.await {
            Ok(read) => read,
            Err(error) => {
                if new {
                    forget(R::NAME, global_id, &key).await?;
                }
                return Err(error);
            }
        };
        lock.check().await?;
        entry.run(async { R::save_copy(&row).await }).await?;
        lock.check_after().await
    })
    .await
}

/// The tenant `key`, which the directory must know.
async fn known(tenants: &Tenants, key: &TenantKey) -> laravel::Result<TenantEntry> {
    tenants.find(key).await?.ok_or_else(|| {
        TenancyError::NoSuchTenant {
            key: key.to_string(),
        }
        .into_error()
    })
}

/// Run `work` holding the lock on the tenant `key`'s copy, on a session made for it alone.
async fn with_copy<R: SyncedResource, T>(
    global_id: &str,
    key: &TenantKey,
    work: impl AsyncFnOnce(&CopyLock<'_>) -> laravel::Result<T>,
) -> laravel::Result<T> {
    let locks = CopyLocks::open()?;
    let done = match Box::pin(locks.take(R::NAME, global_id, key)).await {
        Ok(lock) => {
            let done = work(&lock).await;
            lock.release().await;
            done
        }
        Err(error) => Err(error),
    };
    locks.close().await;
    done
}

/// Delete the tenant `key`'s copy of `R`'s row `global_id` in the tenant's scope, then forget
/// that the tenant holds one. Returns whether a copy was recorded.
///
/// The copy goes first: if deleting it fails, the record stays, and `detach` can be retried. A
/// tenant the directory no longer knows has no copy to delete, so only its record goes.
///
/// # Errors
///
/// [`TenancyError::SyncInTenantScope`] inside a tenant scope, [`TenancyError::InvalidKey`] for
/// an invalid key, or the error of deleting the copy or the record.
pub async fn detach<R: SyncedResource>(
    tenants: &Tenants,
    global_id: &str,
    key: &str,
) -> laravel::Result<bool> {
    central_only()?;
    check_names::<R>(global_id)?;
    let key = TenantKey::parse(key)?;
    let entry = tenants.find(&key).await?;
    with_copy::<R, _>(global_id, &key, async |lock| {
        if let Some(entry) = entry {
            lock.check().await?;
            entry.run(async { R::delete_copy(global_id).await }).await?;
            lock.check_after().await?;
        }
        forget(R::NAME, global_id, &key).await
    })
    .await
}

/// Write `R`'s row `global_id` into every tenant recorded as holding a copy, each in its own
/// scope, one tenant at a time. Call it after the central row changes.
///
/// When the central row is gone, each tenant's copy is deleted instead, and the record of each
/// copy deleted goes too: call it after deleting the central row.
///
/// The central row is read again for each tenant, so a push that overlaps another never leaves an
/// older row than the other wrote. A tenant that's detached meanwhile is left alone.
///
/// One tenant's failure doesn't stop the others: each tenant's result is in the returned
/// [`TenantResults`], in key order. A recorded tenant the directory no longer knows fails with
/// [`TenancyError::NoSuchTenant`]; [`forget_tenant`] removes its records.
///
/// # Errors
///
/// [`TenancyError::SyncInTenantScope`] inside a tenant scope, or the error of reading the
/// records. Each tenant's own error, or that of reading the central row for it, is in the results.
pub async fn push<R: SyncedResource>(
    tenants: &Tenants,
    global_id: &str,
) -> laravel::Result<TenantResults> {
    central_only()?;
    check_names::<R>(global_id)?;
    let keys = tenants_of::<R>(global_id).await?;
    push_to::<R>(tenants, global_id, keys).await
}

/// A [`SyncedResource`] whose copies may be changed in a tenant, and the change taken back to the
/// central row with [`pull`].
///
/// Whatever [`save_central`](Self::save_central) writes reaches every tenant that holds a copy, so
/// write only what any of those tenants may decide for the others.
pub trait SyncsBack: SyncedResource {
    /// What a tenant's copy may change in the central row.
    type Change: Send + Sync + 'static;

    /// Read the current tenant's copy. It runs in the tenant's scope.
    fn read_copy(
        global_id: &str,
    ) -> impl Future<Output = laravel::Result<Option<Self::Change>>> + Send;

    /// Write a tenant's change to the central row. It runs on the central connection, outside any
    /// tenant scope. `from` is the tenant it came from: fail to refuse the change. Don't sync the
    /// same row in it: `from`'s copy is locked until it returns.
    fn save_central(
        global_id: &str,
        change: &Self::Change,
        from: &TenantKey,
    ) -> impl Future<Output = laravel::Result<()>> + Send;
}

/// Take tenant `key`'s copy back to the central row, then [`push`] that row to every tenant that
/// holds a copy, `key` included. Returns each tenant's result.
///
/// Call it from central code after a tenant changed its copy. When two tenants change theirs, the
/// last one pulled wins.
///
/// # Errors
///
/// [`TenancyError::SyncInTenantScope`] inside a tenant scope, [`TenancyError::NoSuchTenant`] for an
/// unknown tenant, [`TenancyError::SyncedResourceNotFound`] when the tenant isn't recorded as
/// holding a copy or has none, or the central row is gone, which a pull never makes again, and the
/// resource's own errors. Nothing is pushed then.
pub async fn pull<R: SyncsBack>(
    tenants: &Tenants,
    global_id: &str,
    key: &str,
) -> laravel::Result<TenantResults> {
    central_only()?;
    check_names::<R>(global_id)?;
    let key = TenantKey::parse(key)?;
    let entry = known(tenants, &key).await?;
    let missing = || {
        TenancyError::SyncedResourceNotFound {
            resource: R::NAME.to_owned(),
            global_id: global_id.to_owned(),
        }
        .into_error()
    };
    // Under the copy's lock, so a tenant detached meanwhile has no say.
    with_copy::<R, _>(global_id, &key, async |lock| {
        if recorded(R::NAME, Some(global_id), Some(&key))
            .await?
            .is_empty()
        {
            return Err(
                missing().context(format!("tenant `{key}` isn't recorded as holding a copy"))
            );
        }
        if central_row::<R>(global_id).await?.is_none() {
            return Err(missing());
        }
        let mut change = None;
        let id = global_id.to_owned();
        entry
            .run(async {
                change = R::read_copy(&id).await?;
                Ok(())
            })
            .await?;
        let Some(change) = change else {
            return Err(missing().context(format!("tenant `{key}` has no copy")));
        };
        lock.check().await?;
        Box::pin(tenancy::central(async {
            R::save_central(global_id, &change, &key).await
        }))
        .await
    })
    .await?;
    // The tenants are listed now, with any that was attached meanwhile.
    push::<R>(tenants, global_id).await
}

/// [`push`] to `keys` only.
async fn push_to<R: SyncedResource>(
    tenants: &Tenants,
    global_id: &str,
    keys: Vec<TenantKey>,
) -> laravel::Result<TenantResults> {
    let locks = CopyLocks::open()?;
    let mut results = Vec::with_capacity(keys.len());
    for key in keys {
        let result = Box::pin(push_one::<R>(tenants, &locks, global_id, &key)).await;
        results.push((key, result));
    }
    locks.close().await;
    Ok(TenantResults::from_results(results))
}

/// Write `R`'s row into the tenant `key`, or delete its copy and record when the row is gone.
async fn push_one<R: SyncedResource>(
    tenants: &Tenants,
    locks: &CopyLocks,
    global_id: &str,
    key: &TenantKey,
) -> laravel::Result<()> {
    let entry = known(tenants, key).await?;
    let lock = Box::pin(locks.take(R::NAME, global_id, key)).await?;
    let pushed = push_locked::<R>(&entry, &lock, global_id, key).await;
    lock.release().await;
    pushed
}

/// [`push_one`], holding the copy's lock. What decides what's written is read here, under it.
async fn push_locked<R: SyncedResource>(
    entry: &TenantEntry,
    lock: &CopyLock<'_>,
    global_id: &str,
    key: &TenantKey,
) -> laravel::Result<()> {
    if recorded(R::NAME, Some(global_id), Some(key))
        .await?
        .is_empty()
    {
        // Detached since the tenants were listed.
        return Ok(());
    }
    let row = central_row::<R>(global_id).await?;
    lock.check().await?;
    if let Some(row) = row {
        entry.run(async { R::save_copy(&row).await }).await?;
        return lock.check_after().await;
    }
    entry.run(async { R::delete_copy(global_id).await }).await?;
    lock.check_after().await?;
    forget(R::NAME, global_id, key).await.map(drop)
}

/// Forget every copy recorded for the tenant `key`, of every resource, without touching the
/// tenant's data. Returns how many records went.
///
/// `Tenants::deprovision`, `tenants:delete` and `tenants:delete-due` do it themselves. Call it when
/// you remove a tenant any other way: the next tenant with its key would get the copies.
///
/// # Errors
///
/// [`TenancyError::SyncInTenantScope`] inside a tenant scope, [`TenancyError::InvalidKey`] for
/// an invalid key, or the delete's error.
pub async fn forget_tenant(key: &str) -> laravel::Result<u64> {
    central_only()?;
    let key = TenantKey::parse(key)?;
    forget_all(&key).await
}

/// [`forget_tenant`] for a tenant whose copies are gone with its database or its rows. Nothing to do
/// in an application without the `tenant_resources` table.
pub(crate) async fn forget_gone(key: &TenantKey) -> laravel::Result<()> {
    Box::pin(tenancy::central(async {
        let central = laravel::db::default_connection()?;
        if !crate::provisioning::table_exists(&central, central.driver(), "tenant_resources")
            .await?
        {
            return Ok(());
        }
        read_from_the_writer()?;
        forget_all(key).await.map(drop)
    }))
    .await
}

async fn forget_all(key: &TenantKey) -> laravel::Result<u64> {
    let rows = recorded_for_tenant(key).await?;
    delete_records(rows.into_iter().map(|row| row.id).collect()).await
}

/// Delete the records `ids`, in parts: a statement holds only so many values.
async fn delete_records(ids: Vec<i64>) -> laravel::Result<u64> {
    let mut deleted = 0;
    for ids in ids.chunks(1000) {
        let ids = ids.to_vec();
        deleted += Box::pin(tenancy::central(async move {
            TenantResource::query()
                .filter(TenantResource::id.is_in(ids))
                .delete()
                .await
        }))
        .await?;
    }
    Ok(deleted)
}

/// Read `R`'s central row outside any scope.
async fn central_row<R: SyncedResource>(global_id: &str) -> laravel::Result<Option<R::Row>> {
    let id = global_id.to_owned();
    Box::pin(tenancy::central(async move { R::find(&id).await })).await
}

/// The records of `resource`, optionally for one global id and one tenant, compared byte for
/// byte whatever the columns' collation.
async fn recorded(
    resource: &str,
    global_id: Option<&str>,
    key: Option<&TenantKey>,
) -> laravel::Result<Vec<TenantResource>> {
    let (wanted_resource, wanted_id, wanted_key) = (
        resource.to_owned(),
        global_id.map(str::to_owned),
        key.map(ToString::to_string),
    );
    let mut rows = Box::pin(tenancy::central(async move {
        let mut query =
            TenantResource::query().filter(TenantResource::resource.eq(wanted_resource));
        if let Some(id) = wanted_id {
            query = query.filter(TenantResource::global_id.eq(id));
        }
        if let Some(key) = wanted_key {
            query = query.filter(TenantResource::tenant_key.eq(key));
        }
        query.get().await
    }))
    .await?;
    rows.retain(|row| {
        row.resource == resource
            && global_id.is_none_or(|id| row.global_id == id)
            && key.is_none_or(|key| row.tenant_key == key.as_str())
    });
    Ok(rows)
}

/// Every record of the tenant `key`, byte for byte.
async fn recorded_for_tenant(key: &TenantKey) -> laravel::Result<Vec<TenantResource>> {
    let wanted = key.to_string();
    let mut rows = Box::pin(tenancy::central(async move {
        TenantResource::query()
            .filter(TenantResource::tenant_key.eq(wanted))
            .get()
            .await
    }))
    .await?;
    rows.retain(|row| row.tenant_key == key.as_str());
    Ok(rows)
}

/// Record a copy, unless it's recorded already. Returns whether it's new.
async fn record(resource: &str, global_id: &str, key: &TenantKey) -> laravel::Result<bool> {
    if !recorded(resource, Some(global_id), Some(key))
        .await?
        .is_empty()
    {
        return Ok(false);
    }
    let (new_resource, new_id, new_key) =
        (resource.to_owned(), global_id.to_owned(), key.to_string());
    let created = Box::pin(tenancy::central(async move {
        TenantResource::create()
            .resource(new_resource)
            .global_id(new_id)
            .tenant_key(new_key)
            .await
    }))
    .await;
    match created {
        Ok(_) => Ok(true),
        // Recorded at the same time by another process: the unique index kept one.
        Err(error) => {
            if recorded(resource, Some(global_id), Some(key))
                .await?
                .is_empty()
            {
                Err(error)
            } else {
                Ok(false)
            }
        }
    }
}

/// Delete the record of one copy. Returns whether there was one.
async fn forget(resource: &str, global_id: &str, key: &TenantKey) -> laravel::Result<bool> {
    let rows = recorded(resource, Some(global_id), Some(key)).await?;
    let deleted = delete_records(rows.into_iter().map(|row| row.id).collect()).await?;
    Ok(deleted > 0)
}

/// A boxed future that may borrow.
type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Pushes one resource's row to some tenants.
type PushFn = for<'a> fn(
    &'a Tenants,
    String,
    Vec<TenantKey>,
) -> BoxFuture<'a, laravel::Result<TenantResults>>;

/// The synced resources `tenants:sync` pushes. Register it as a service:
///
/// ```ignore
/// app.instance(SyncedResources::new().add::<Accounts>());
/// ```
#[derive(Default)]
pub struct SyncedResources {
    resources: BTreeMap<&'static str, (TypeId, PushFn)>,
    /// Names that two resources gave.
    taken_twice: BTreeSet<&'static str>,
}

impl std::fmt::Debug for SyncedResources {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.resources.keys()).finish()
    }
}

impl SyncedResources {
    /// No resources.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Let `tenants:sync` push `R`, under its [`NAME`](SyncedResource::NAME). When two resources
    /// have one name, `tenants:sync` refuses to run: each would write the other's copies.
    #[must_use]
    pub fn add<R: SyncedResource>(mut self) -> Self {
        let push: PushFn = |tenants, global_id, keys| {
            Box::pin(async move { push_to::<R>(tenants, &global_id, keys).await })
        };
        let of = TypeId::of::<R>();
        if let Some((other, _)) = self.resources.insert(R::NAME, (of, push))
            && other != of
        {
            self.taken_twice.insert(R::NAME);
        }
        self
    }

    /// The registered resources' names, in order.
    pub fn names(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.resources.keys().copied()
    }
}

/// Push every recorded copy of the registered synced resources again.
#[derive(Debug, clap::Parser)]
#[command(name = "tenants:sync")]
pub struct SyncTenants {
    /// Only this resource, by name. Repeat it for several. Every registered resource without it.
    #[arg(long = "resource", value_name = "NAME")]
    resources: Vec<String>,
    /// Only this tenant's copies, by key. Repeat it for several. Every tenant without it.
    #[arg(long = "tenant", value_name = "KEY")]
    tenants: Vec<String>,
}

#[command]
impl SyncTenants {
    async fn handle(self, tenants: Inject<Tenants>, console: &mut Console) -> laravel::Result<u8> {
        let Ok(registry) = laravel::resolve::<SyncedResources>().await else {
            console.error(
                "No synced resources are registered. Register a `SyncedResources` service with the resources `tenants:sync` may push.",
            );
            return Ok(1);
        };
        if let Some(name) = registry.taken_twice.first() {
            console.error(format!(
                "more than one synced resource is named `{name}`, and each would write the other's copies. Nothing was synced: give each a `NAME` of its own."
            ));
            return Ok(1);
        }
        for name in &self.resources {
            if !registry.resources.contains_key(name.as_str()) {
                console.error(format!(
                    "`{name}` isn't registered with `SyncedResources`. Registered: {}",
                    registry.names().collect::<Vec<_>>().join(", ")
                ));
                return Ok(1);
            }
        }
        central_only()?;
        // Every key is checked before any tenant is written.
        let only = self
            .tenants
            .iter()
            .map(TenantKey::parse)
            .collect::<laravel::Result<Vec<_>>>()?;

        let (mut synced, mut failed) = (0_usize, 0_usize);
        for (name, (_, push)) in &registry.resources {
            if !self.resources.is_empty() && !self.resources.iter().any(|wanted| wanted == name) {
                continue;
            }
            // Each global id's tenants, in order.
            let mut copies: BTreeMap<String, Vec<TenantKey>> = BTreeMap::new();
            for row in recorded(name, None, None).await? {
                let key = TenantKey::parse(&row.tenant_key)?;
                if only.is_empty() || only.contains(&key) {
                    copies.entry(row.global_id).or_default().push(key);
                }
            }
            for (global_id, mut keys) in copies {
                keys.sort_by(|a, b| a.as_str().cmp(b.as_str()));
                keys.dedup();
                for (key, result) in push(&tenants, global_id.clone(), keys).await? {
                    match result {
                        Ok(()) => synced += 1,
                        Err(error) => {
                            failed += 1;
                            console.error(format!("{name} {global_id} -> {key}: {error}"));
                        }
                    }
                }
            }
        }
        console.error(format!("Synced {synced} copies, {failed} failed."));
        Ok(u8::from(failed > 0))
    }
}
