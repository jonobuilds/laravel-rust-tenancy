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
//! # What isn't covered
//!
//! Hooks run for writes of one model: creates, updates, `delete` and `destroy`. Writes through a
//! query, such as `Post::query().filter(..).delete()`, `insert` and `upsert`, run no hooks. Start
//! those from [`TenantModel::for_tenant`], which filters them to the current tenant.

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
