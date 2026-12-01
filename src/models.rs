//! Tenant-scoped models: queries, writes, route binding and job fields.
//!
//! Laravel Rust has no global query scopes, so tenant scoping is explicit:
//!
//! - [`TenantModel::for_tenant`] starts a query of the current tenant's rows. It fails with
//!   [`TenancyError::NoTenant`] when no tenant is set. `Model::query()` stays unscoped.
//! - [`BelongsToTenant`], for single-database mode, adds a tenant column. Its hook helpers fill
//!   the column on create and refuse to update or delete another tenant's row.
//! - [`TenantBound`] is route model binding that responds `404` for another tenant's row.
//! - [`TenantRef`] is a job field that stores only a model's key, and loads the row inside the
//!   job's tenant scope.
//!
//! Implement the traits with [`tenant_model!`](crate::tenant_model) or
//! [`belongs_to_tenant!`](crate::belongs_to_tenant):
//!
//! ```no_run
//! use laravel::model::model;
//! use laravel_tenancy::belongs_to_tenant;
//! use laravel_tenancy::models::TenantModel;
//!
//! #[model(hooks)]
//! pub struct Post {
//!     pub id: i64,
//!     pub tenant_id: String,
//!     pub title: String,
//! }
//!
//! belongs_to_tenant!(Post, tenant_id);
//!
//! # async fn example() -> laravel::Result<()> {
//! // Inside a tenant scope: only this tenant's posts.
//! let posts = Post::for_tenant()?.get().await?;
//! # Ok(()) }
//! ```
//!
//! # Single-database mode is experimental
//!
//! Without global scopes or row-level security, the package can only check the writes it can
//! see. **Enforcement arrives with PostgreSQL row-level security in 0.2.** Until then:
//!
//! - **Single-model writes** (create, update, `delete`, `destroy`, `increment`,
//!   `update_or_create`) run the hooks, which check the tenant column.
//! - **`for_tenant()` filters which rows a query matches, not which values it writes.** In a
//!   tenant scope, a query guard refuses the writes whose values can't be checked on registered
//!   tenant tables: mass updates that set the tenant column, upserts, and bulk inserts. Use
//!   `insert_for_tenant`, `upsert_for_tenant`, `first_or_create_for_tenant` and
//!   `update_or_create_for_tenant`, which `belongs_to_tenant!` adds.
//! - **Reads are only scoped through `for_tenant()`, `TenantBound` and `TenantRef`.**
//!   `Model::query()`, `find`, `all`, `first_or_create`, relation methods and eager loads read
//!   every tenant's rows.

use std::marker::PhantomData;

use laravel::axum::extract::FromRequestParts;
use laravel::axum::http::request::Parts;
use laravel::db::Builder;
use laravel::model::{Changes, Column, Draft, Model};
use laravel::routing::{Bound, RouteModel};
use serde::{Deserialize, Serialize};

use crate::{TenancyError, tenancy};

/// A model whose rows belong to tenants.
///
/// In database-per-tenant mode, the tenant's connection isolates rows, so
/// [`for_tenant`](Self::for_tenant) only checks that a tenant is set. In single-database mode,
/// implement [`BelongsToTenant`] too, and `for_tenant` filters on the tenant column.
pub trait TenantModel: Model {
    /// The model's unscoped query. Implement it as `Self::query()`.
    fn unscoped() -> Builder<Self>;

    /// A query of the current tenant's rows.
    ///
    /// # Errors
    ///
    /// Returns [`TenancyError::NoTenant`] when no tenant is set.
    fn for_tenant() -> laravel::Result<Builder<Self>> {
        tenancy::require_key()?;
        Ok(Self::unscoped())
    }
}

/// A model with a tenant column, for single-database mode.
///
/// [`belongs_to_tenant!`](crate::belongs_to_tenant) implements this trait, [`TenantModel`] with
/// a filtered [`for_tenant`](TenantModel::for_tenant), and the model's `Hooks` with the hook
/// helpers below. A model that has hooks of its own calls the helpers from them.
pub trait BelongsToTenant: TenantModel {
    /// The column that holds the tenant key.
    const TENANT_COLUMN: Column<Self, String>;

    /// This row's tenant key.
    fn row_tenant(&self) -> &str;

    /// `for_tenant` for a model with a tenant column: the unscoped query, filtered to the current
    /// tenant. [`belongs_to_tenant!`](crate::belongs_to_tenant) makes it the model's
    /// [`TenantModel::for_tenant`].
    ///
    /// # Errors
    ///
    /// Returns [`TenancyError::NoTenant`] when no tenant is set.
    fn tenant_rows() -> laravel::Result<Builder<Self>> {
        let key = tenancy::require_key()?;
        Ok(Self::unscoped().filter(Self::TENANT_COLUMN.eq(key)))
    }

    /// Fail unless this row belongs to the current tenant.
    ///
    /// # Errors
    ///
    /// Returns [`TenancyError::NoTenant`] when no tenant is set, and
    /// [`TenancyError::WrongTenant`] when the row belongs to another tenant.
    fn ensure_current_tenant(&self) -> laravel::Result<()> {
        if self.row_tenant() == tenancy::require_key()? {
            Ok(())
        } else {
            Err(TenancyError::WrongTenant.into_error())
        }
    }

    /// For `Hooks::creating`: fill the tenant column with the current tenant, or refuse a row
    /// for another tenant.
    ///
    /// # Errors
    ///
    /// Returns [`TenancyError::NoTenant`] when no tenant is set, and
    /// [`TenancyError::WrongTenant`] when the create sets another tenant's key.
    fn tenant_creating(draft: &mut Draft<Self>) -> laravel::Result<()> {
        let key = tenancy::require_key()?;
        match draft.get(Self::TENANT_COLUMN) {
            None => {
                draft.set(Self::TENANT_COLUMN, key);
                Ok(())
            }
            Some(set) if *set == key => Ok(()),
            Some(_) => Err(TenancyError::WrongTenant.into_error()),
        }
    }

    /// For `Hooks::updating`: refuse to update another tenant's row, or to move a row to another
    /// tenant.
    ///
    /// # Errors
    ///
    /// Returns [`TenancyError::NoTenant`] when no tenant is set, and
    /// [`TenancyError::WrongTenant`] when the row belongs to another tenant or the update changes
    /// the tenant column.
    fn tenant_updating(&self, changes: &Changes<Self>) -> laravel::Result<()> {
        if changes.has(Self::TENANT_COLUMN) {
            tenancy::require_key()?;
            return Err(TenancyError::WrongTenant.into_error());
        }
        self.ensure_current_tenant()
    }

    /// For `Hooks::deleting`: refuse to delete another tenant's row.
    ///
    /// # Errors
    ///
    /// As [`ensure_current_tenant`](Self::ensure_current_tenant).
    fn tenant_deleting(&self) -> laravel::Result<()> {
        self.ensure_current_tenant()
    }
}

/// Implement [`TenantModel`] for a model in database-per-tenant mode.
///
/// ```no_run
/// use laravel::model::model;
///
/// #[model]
/// pub struct Project { pub id: i64, pub name: String }
///
/// laravel_tenancy::tenant_model!(Project);
/// ```
#[macro_export]
macro_rules! tenant_model {
    ($model:ty) => {
        impl $crate::models::TenantModel for $model {
            fn unscoped() -> ::laravel::db::Builder<Self> {
                <$model>::query()
            }
        }

        $crate::__private::inventory::submit! {
            $crate::models::__TenantTable {
                table: <$model as ::laravel::model::Model>::META.table,
                column: ::core::option::Option::None,
            }
        }
    };
}

/// Implement [`BelongsToTenant`], [`TenantModel`] and the model's `Hooks` for a model with a
/// tenant column. Declare the model `#[model(hooks)]`.
///
/// The hooks fill the tenant column on create, and refuse to create a row for another tenant,
/// to update or delete another tenant's row, or to change a row's tenant. They fail with
/// [`TenancyError::NoTenant`] outside a tenant scope.
///
/// ```no_run
/// use laravel::model::model;
///
/// #[model(hooks)]
/// pub struct Post { pub id: i64, pub tenant_id: String, pub title: String }
///
/// laravel_tenancy::belongs_to_tenant!(Post, tenant_id);
/// ```
#[macro_export]
macro_rules! belongs_to_tenant {
    ($model:ty, $column:ident) => {
        impl $crate::models::TenantModel for $model {
            fn unscoped() -> ::laravel::db::Builder<Self> {
                <$model>::query()
            }

            fn for_tenant() -> ::laravel::Result<::laravel::db::Builder<Self>> {
                <Self as $crate::models::BelongsToTenant>::tenant_rows()
            }
        }

        impl $crate::models::BelongsToTenant for $model {
            const TENANT_COLUMN: ::laravel::model::Column<Self, ::std::string::String> =
                <$model>::$column;

            fn row_tenant(&self) -> &str {
                &self.$column
            }
        }

        impl ::laravel::model::Hooks for $model {
            fn creating(
                draft: &mut ::laravel::model::Draft<Self>,
            ) -> impl ::core::future::Future<Output = ::laravel::Result<()>> + ::core::marker::Send
            {
                ::core::future::ready(<Self as $crate::models::BelongsToTenant>::tenant_creating(
                    draft,
                ))
            }

            fn updating(
                &mut self,
                changes: &::laravel::model::Changes<Self>,
            ) -> impl ::core::future::Future<Output = ::laravel::Result<()>> + ::core::marker::Send
            {
                ::core::future::ready(<Self as $crate::models::BelongsToTenant>::tenant_updating(
                    self, changes,
                ))
            }

            fn deleting(
                &self,
            ) -> impl ::core::future::Future<Output = ::laravel::Result<()>> + ::core::marker::Send
            {
                ::core::future::ready(<Self as $crate::models::BelongsToTenant>::tenant_deleting(
                    self,
                ))
            }
        }

        $crate::__private::inventory::submit! {
            $crate::models::__TenantTable {
                table: <$model as ::laravel::model::Model>::META.table,
                column: ::core::option::Option::Some(<$model>::$column.name()),
            }
        }

        #[allow(dead_code)]
        impl $model {
            /// `first_or_create`, scoped to the current tenant: the condition only matches the
            /// current tenant's rows, and a created row gets the current tenant.
            ///
            /// # Errors
            ///
            /// Fails with `TenancyError::NoTenant` outside a tenant scope.
            pub fn first_or_create_for_tenant(
                condition: ::laravel::db::Condition,
                values: impl ::laravel::model::IntoCreate<Self>,
            ) -> ::laravel::Result<::laravel::model::FindOrCreate<Self>> {
                let key = $crate::tenancy::require_key()?;
                Ok(<$model>::first_or_create(
                    <$model>::$column.eq(key) & condition,
                    values,
                ))
            }

            /// `update_or_create`, scoped to the current tenant: the condition only matches the
            /// current tenant's rows, and a created row gets the current tenant.
            ///
            /// # Errors
            ///
            /// Fails with `TenancyError::NoTenant` outside a tenant scope.
            pub fn update_or_create_for_tenant(
                condition: ::laravel::db::Condition,
                values: impl ::laravel::model::IntoCreate<Self>,
            ) -> ::laravel::Result<::laravel::model::FindOrCreate<Self>> {
                let key = $crate::tenancy::require_key()?;
                Ok(<$model>::update_or_create(
                    <$model>::$column.eq(key) & condition,
                    values,
                ))
            }

            /// Create several rows for the current tenant in one transaction. Each create runs
            /// the model's hooks, which fill and check the tenant column. Use it instead of
            /// `insert`, which writes rows unchecked.
            ///
            /// # Errors
            ///
            /// Fails with `TenancyError::NoTenant` outside a tenant scope, or with the first
            /// create's error, rolling back every row.
            pub async fn insert_for_tenant(
                creates: impl ::core::iter::IntoIterator<
                    Item = <Self as ::laravel::model::Model>::Create,
                >,
            ) -> ::laravel::Result<::std::vec::Vec<Self>> {
                $crate::tenancy::require_key()?;
                ::laravel::db::transaction(async |_tx| {
                    let mut created = ::std::vec::Vec::new();
                    for create in creates {
                        created.push(create.await?);
                    }
                    Ok(created)
                })
                .await
            }

            /// Upsert rows for the current tenant in one transaction: each `(condition, values)`
            /// pair is an `update_or_create_for_tenant`. Use it instead of `upsert`, whose values
            /// the package can't check.
            ///
            /// # Errors
            ///
            /// Fails with `TenancyError::NoTenant` outside a tenant scope, or with the first
            /// row's error, rolling back every row.
            pub async fn upsert_for_tenant<V: ::laravel::model::IntoCreate<Self>>(
                rows: impl ::core::iter::IntoIterator<Item = (::laravel::db::Condition, V)>,
            ) -> ::laravel::Result<::std::vec::Vec<Self>> {
                $crate::tenancy::require_key()?;
                ::laravel::db::transaction(async |_tx| {
                    let mut upserted = ::std::vec::Vec::new();
                    for (condition, values) in rows {
                        upserted
                            .push(<$model>::update_or_create_for_tenant(condition, values)?.await?);
                    }
                    Ok(upserted)
                })
                .await
            }
        }
    };
}

/// Route model binding that responds `404 Not Found` unless the row belongs to the current
/// tenant.
///
/// Laravel's own binding (a handler argument of the model type, or `Bound<M>`) finds the row by
/// its route key with the model's unscoped query. In single-database mode that finds **any
/// tenant's** row. Use `TenantBound<M>` instead. In database-per-tenant mode, the tenant's
/// connection already isolates rows, and `TenantBound` also checks that a tenant is set.
///
/// ```no_run
/// use laravel::model::model;
/// use laravel_tenancy::models::TenantBound;
///
/// #[model(hooks)]
/// pub struct Post { pub id: i64, pub tenant_id: String, pub title: String }
///
/// laravel_tenancy::belongs_to_tenant!(Post, tenant_id);
///
/// // GET /posts/{post}
/// async fn show(TenantBound(post): TenantBound<Post>) -> String {
///     post.title
/// }
/// ```
#[derive(Debug, Clone)]
pub struct TenantBound<M>(pub M);

impl<M, S> FromRequestParts<S> for TenantBound<M>
where
    M: BelongsToTenant + RouteModel,
    S: Send + Sync,
{
    type Rejection = laravel::Error;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> laravel::Result<Self> {
        tenancy::require_key()?;
        let Bound(model) = Bound::<M>::from_request_parts(parts, state).await?;
        model
            .ensure_current_tenant()
            .map_err(|_| TenancyError::WrongTenant.into_error())?;
        Ok(Self(model))
    }
}

impl<M> std::ops::Deref for TenantBound<M> {
    type Target = M;

    fn deref(&self) -> &M {
        &self.0
    }
}

/// A job field that stores only a model's key, and loads the row inside the active tenant scope.
///
/// Laravel's queue reloads model fields before job middleware runs, so outside the tenant scope
/// (see [`jobs`](crate::jobs)). `TenantRef` serialises as the key alone, and the queue stores it
/// as plain JSON, not as a model. [`load`](Self::load) reads the row later, inside the scope
/// [`TenantAware`](crate::jobs::TenantAware) enters, through [`TenantModel::for_tenant`].
///
/// ```no_run
/// use laravel::model::model;
/// use laravel_tenancy::jobs::JobTenant;
/// use laravel_tenancy::models::TenantRef;
///
/// #[model]
/// pub struct Invoice { pub id: i64, pub total: i64 }
///
/// laravel_tenancy::tenant_model!(Invoice);
///
/// #[derive(laravel::queue::Queueable)]
/// pub struct SendInvoice {
///     tenant: JobTenant,
///     invoice: TenantRef<Invoice>,
/// }
///
/// # async fn handle(job: SendInvoice) -> laravel::Result<()> {
/// // In the job's handle, inside its tenant scope:
/// let invoice = job.invoice.load().await?;
/// # Ok(()) }
/// ```
#[derive(Serialize, Deserialize)]
#[serde(transparent, bound = "")]
pub struct TenantRef<M: Model> {
    key: M::Key,
    #[serde(skip)]
    model: PhantomData<fn() -> M>,
}

impl<M: TenantModel> TenantRef<M> {
    /// A reference to `model`, by its key.
    #[must_use]
    pub fn new(model: &M) -> Self
    where
        M: HasKey,
    {
        Self::from_key(model.key())
    }

    /// A reference to the row with `key`.
    #[must_use]
    pub const fn from_key(key: M::Key) -> Self {
        Self {
            key,
            model: PhantomData,
        }
    }

    /// The referenced key.
    #[must_use]
    pub const fn key(&self) -> &M::Key {
        &self.key
    }

    /// Load the row inside the current tenant scope, through [`TenantModel::for_tenant`].
    ///
    /// # Errors
    ///
    /// Returns [`TenancyError::NoTenant`] outside a tenant scope, a `ModelNotFound` error
    /// (`404`) when the tenant has no such row, or the query's error.
    pub async fn load(&self) -> laravel::Result<M> {
        M::for_tenant()?
            .filter(M::META.key.eq(self.key.clone()))
            .first()
            .await?
            .ok_or_else(|| TenancyError::TenantRowNotFound.into_error())
    }
}

/// A model whose key [`TenantRef::new`] can read. Implement it by returning the key field.
pub trait HasKey: Model {
    /// The row's key.
    fn key(&self) -> Self::Key;
}

impl<M: Model> Clone for TenantRef<M> {
    fn clone(&self) -> Self {
        Self {
            key: self.key.clone(),
            model: PhantomData,
        }
    }
}

impl<M: Model> std::fmt::Debug for TenantRef<M> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("TenantRef").field(&self.key).finish()
    }
}

impl<M: Model> PartialEq for TenantRef<M> {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}

/// A model's tenant table, and its tenant column for `belongs_to_tenant!`, registered at compile
/// time by `tenant_model!` and `belongs_to_tenant!` for the query guards.
#[doc(hidden)]
#[derive(Debug)]
pub struct __TenantTable {
    pub table: &'static str,
    pub column: Option<&'static str>,
}

/// Every table registered by `tenant_model!` and `belongs_to_tenant!`, in lower case.
pub(crate) fn registered_tenant_tables() -> impl Iterator<Item = String> {
    inventory::iter::<__TenantTable>
        .into_iter()
        .map(|table| table.table.to_ascii_lowercase())
}

inventory::collect!(__TenantTable);

/// The single-database write guard, run before every query.
///
/// Inside a tenant scope, for every table `belongs_to_tenant!` registered, it refuses the writes
/// whose values the package can't check:
///
/// - an `UPDATE` that sets the tenant column, which would move rows into another tenant
/// - an `INSERT … ON CONFLICT` (an upsert), which could overwrite another tenant's row
/// - an `INSERT` without `RETURNING` (a bulk `insert`), which could write rows for another
///   tenant. A model `create` returns its row, runs the hooks, and is allowed
///
/// Bound values aren't visible to the guard, so it judges the statement's shape. It's a
/// best-effort backstop until row-level security arrives in 0.2.
pub(crate) fn guard_write(sql: &str) -> laravel::Result<()> {
    if tenancy::current_key().is_none() {
        return Ok(());
    }
    let sql = sql.trim_start().to_ascii_lowercase();
    for table in inventory::iter::<__TenantTable> {
        let Some(column) = table.column else { continue };
        let quoted = format!("\"{}\"", table.table.to_ascii_lowercase());
        let column = format!("\"{}\"", column.to_ascii_lowercase());

        if let Some(rest) = sql
            .strip_prefix("update ")
            .and_then(|rest| rest.strip_prefix(quoted.as_str()))
        {
            let assignments = rest
                .trim_start()
                .strip_prefix("set ")
                .map(|set| set.split(" where ").next().unwrap_or(set));
            if assignments.is_some_and(|set| set.contains(&format!("{column} ="))) {
                return Err(TenancyError::UncheckedTenantWrite {
                    table: table.table.to_owned(),
                    reason: "it sets the tenant column",
                }
                .into_error());
            }
        }

        if let Some(rest) = sql
            .strip_prefix("insert into ")
            .and_then(|rest| rest.strip_prefix(quoted.as_str()))
        {
            if rest.contains(" on conflict ") {
                return Err(TenancyError::UncheckedTenantWrite {
                    table: table.table.to_owned(),
                    reason: "an upsert's values can't be checked; use `upsert_for_tenant`",
                }
                .into_error());
            }
            if !rest.contains(" returning ") {
                return Err(TenancyError::UncheckedTenantWrite {
                    table: table.table.to_owned(),
                    reason: "a bulk insert's values can't be checked; use `insert_for_tenant`",
                }
                .into_error());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod guard_tests {
    #[test]
    fn statements_without_a_registered_table_pass() {
        // No `belongs_to_tenant!` in this crate, so nothing is registered.
        assert!(super::guard_write("update \"posts\" set \"tenant_id\" = $1").is_ok());
    }
}
