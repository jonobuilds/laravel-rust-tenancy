//! Tenant-scoped models: queries, writes, route binding and job fields.
//!
//! Laravel Rust has no global query scopes, so tenant scoping is explicit:
//!
//! - [`TenantModel::for_tenant`] starts a query of the current tenant's rows. It fails with
//!   [`TenancyError::NoTenant`] when no tenant is set. `Model::query()` stays unscoped.
//! - [`BelongsToTenant`], for single-database mode, adds a tenant column. Its hook helpers fill
//!   the column on create and refuse to update or delete another tenant's row.
//! - [`TenantBound`] is route model binding that finds only the current tenant's rows, and
//!   responds `404` for another's.
//! - [`TenantRef`] is a job field that stores only a model's key, and loads the row inside the
//!   job's tenant scope.
//!
//! Implement the traits with [`tenant_model!`](crate::tenant_model) or
//! [`belongs_to_tenant!`](crate::belongs_to_tenant):
//!
//! ```no_run
//! use laravel::model::model;
//! use laravel_rust_tenancy::belongs_to_tenant;
//! use laravel_rust_tenancy::models::TenantModel;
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
//! # Single-database mode without row-level security is experimental
//!
//! On PostgreSQL, turn on [row-level security](crate::rls): the server then adds the tenant to
//! every statement. Without it, and on MySQL and SQLite, the package can only check the writes it
//! can see:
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

use laravel::db::Builder;
use laravel::model::{Changes, Column, Draft, Model};
use serde::{Deserialize, Serialize};

pub use crate::binding::TenantBound;
#[doc(hidden)]
pub use crate::binding::{
    __TenantRoute, __TenantRouteModel, __tenant_binding, __tenant_route, __tenant_scope,
};

use crate::single_guard::WriteKind;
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
    /// In database-per-tenant mode the query is pinned to the tenant's connection, so it reaches
    /// the tenant's database wherever it runs. Run after its tenant scope has ended (for example
    /// in an unwrapped stream or a spawned task), it fails with
    /// [`TenancyError::TenantConnectionOutsideScope`] instead of reading the central database.
    ///
    /// # Errors
    ///
    /// Returns [`TenancyError::NoTenant`] when no tenant is set.
    fn for_tenant() -> laravel::Result<Builder<Self>> {
        tenancy::require_key()?;
        Ok(match tenancy::current_connection()? {
            Some(connection) => Self::unscoped().connection(connection),
            None => Self::unscoped(),
        })
    }
}

/// A model with a tenant column, for single-database mode.
///
/// [`belongs_to_tenant!`](crate::belongs_to_tenant) implements this trait, [`TenantModel`] with
/// a filtered [`for_tenant`](TenantModel::for_tenant), and the model's `Hooks` with the hook
/// helpers below. A model that has hooks of its own calls the helpers from them: declare it with
/// `belongs_to_tenant!(Model, tenant_id, own_hooks)`.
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
        in_current_tenant(Self::unscoped())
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
            None => draft.set(Self::TENANT_COLUMN, key),
            Some(set) if *set == key => {}
            Some(_) => return Err(TenancyError::WrongTenant.into_error()),
        }
        // Last, so that nothing in this hook can fail after authorising the write.
        tenancy::authorise_write(<Self as Model>::META.table, WriteKind::Insert)
            .until_next_statement();
        Ok(())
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
        self.ensure_current_tenant()?;
        // Last, so that nothing in this hook can fail after authorising the write.
        tenancy::authorise_write(<Self as Model>::META.table, WriteKind::Update)
            .until_next_statement();
        Ok(())
    }

    /// For `Hooks::deleting`: refuse to delete another tenant's row.
    ///
    /// # Errors
    ///
    /// As [`ensure_current_tenant`](Self::ensure_current_tenant).
    fn tenant_deleting(&self) -> laravel::Result<()> {
        self.ensure_current_tenant()?;
        // Last, so that nothing in this hook can fail after authorising the write.
        tenancy::authorise_write(<Self as Model>::META.table, WriteKind::Delete)
            .until_next_statement();
        Ok(())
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
/// laravel_rust_tenancy::tenant_model!(Project);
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

/// Let [`TenantBound`] find a model that has no tenant column, and belongs to a tenant through its
/// parent, such as the lines of an order.
///
/// ```no_run
/// use laravel::model::{HasMany, model};
/// use laravel_rust_tenancy::models::TenantBound;
///
/// #[model(hooks)]
/// pub struct Order {
///     pub id: i64,
///     pub tenant_id: String,
///     pub number: String,
///     #[has_many]
///     pub lines: HasMany<Line>,
/// }
/// laravel_rust_tenancy::belongs_to_tenant!(Order, tenant_id);
///
/// #[model]
/// pub struct Line { pub id: i64, pub order_id: i64, pub sku: String }
/// laravel_rust_tenancy::tenant_child!(Line);
///
/// // GET /orders/{order:number}/lines/{line:sku}
/// async fn show(_: TenantBound<Order>, TenantBound(line): TenantBound<Line>) -> String {
///     line.sku
/// }
/// ```
///
/// `TenantBound<Line>` finds the line among the rows of the tenant's order. Without a tenant model
/// before it that the binding is scoped to, it fails with a `500`, since the line could be any
/// tenant's. The parent can be a `tenant_child!` too, as long as one above it has a tenant column.
///
/// Use it for a central model that a route finds through a tenant's, too, such as the badges
/// attached to an order.
///
/// It only concerns route model binding. Nothing else scopes the model: read its rows through the
/// tenant's parent, as in `order.lines()`.
#[macro_export]
macro_rules! tenant_child {
    ($model:ty) => {
        impl $crate::models::__TenantRouteModel for $model {
            fn __ensure_current_tenant(&self) -> ::laravel::Result<()> {
                ::core::result::Result::Ok(())
            }
        }

        $crate::__private::inventory::submit! {
            $crate::models::__tenant_binding::<$model>()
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
/// laravel_rust_tenancy::belongs_to_tenant!(Post, tenant_id);
/// ```
///
/// A model with hooks of its own implements `Hooks` itself. Pass `own_hooks`, and call the tenant
/// helper last in each hook, so that nothing in the hook can fail after it authorises the write:
///
/// ```no_run
/// use laravel::model::{Changes, Draft, Hooks, model};
/// use laravel_rust_tenancy::models::BelongsToTenant as _;
///
/// #[model(hooks)]
/// pub struct Post { pub id: i64, pub tenant_id: String, pub title: String }
///
/// laravel_rust_tenancy::belongs_to_tenant!(Post, tenant_id, own_hooks);
///
/// impl Hooks for Post {
///     async fn creating(draft: &mut Draft<Self>) -> laravel::Result<()> {
///         if draft.get(Self::title).is_none() {
///             draft.set(Self::title, "Untitled".to_owned());
///         }
///         Self::tenant_creating(draft)
///     }
///
///     async fn updating(&mut self, changes: &Changes<Self>) -> laravel::Result<()> {
///         self.tenant_updating(changes)
///     }
///
///     async fn deleting(&self) -> laravel::Result<()> {
///         self.tenant_deleting()
///     }
/// }
/// ```
#[macro_export]
macro_rules! belongs_to_tenant {
    ($model:ty, $column:ident) => {
        $crate::belongs_to_tenant!($model, $column, own_hooks);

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
    ($model:ty, $column:ident, own_hooks) => {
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

        $crate::__private::inventory::submit! {
            $crate::models::__TenantTable {
                table: <$model as ::laravel::model::Model>::META.table,
                column: ::core::option::Option::Some(<$model>::$column.name()),
            }
        }

        impl $crate::models::__TenantRouteModel for $model {
            fn __ensure_current_tenant(&self) -> ::laravel::Result<()> {
                <Self as $crate::models::BelongsToTenant>::ensure_current_tenant(self)
            }
        }

        $crate::__private::inventory::submit! {
            $crate::models::__tenant_route::<$model>()
        }

        $crate::__private::inventory::submit! {
            $crate::models::__tenant_scope::<$model>()
        }

        $crate::__private::inventory::submit! {
            $crate::models::__tenant_binding::<$model>()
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

/// A job field that stores only a model's key, and loads the row inside the active tenant scope.
///
/// Laravel's queue reloads model fields before job middleware runs, so outside the tenant scope
/// (see [`jobs`](crate::jobs)). `TenantRef` serialises as the key alone, and the queue stores it
/// as plain JSON, not as a model. [`load`](Self::load) reads the row later, inside the scope
/// [`TenantAware`](crate::jobs::TenantAware) enters, through [`TenantModel::for_tenant`].
///
/// ```no_run
/// use laravel::model::model;
/// use laravel_rust_tenancy::jobs::JobTenant;
/// use laravel_rust_tenancy::models::TenantRef;
///
/// #[model]
/// pub struct Invoice { pub id: i64, pub total: i64 }
///
/// laravel_rust_tenancy::tenant_model!(Invoice);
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

/// `query`, filtered to the current tenant's rows.
pub(crate) fn in_current_tenant<M: BelongsToTenant>(
    query: Builder<M>,
) -> laravel::Result<Builder<M>> {
    let key = tenancy::require_key()?;
    Ok(
        match scoped_predicate(M::META.table, M::TENANT_COLUMN.name(), &key)? {
            Some(predicate) => query.filter(predicate),
            None => query.filter(M::TENANT_COLUMN.eq(key)),
        },
    )
}

/// `table.column = 'key'` as SQL text, so that the single-database guard can see which tenant a
/// mass update or delete is scoped to. Bound values are invisible to query hooks.
///
/// The key is re-validated here, at the point it becomes an SQL literal, even though every scope
/// already holds a validated key: a key that isn't `[a-z0-9_-]{1,64}` fails with
/// [`TenancyError::InvalidKey`] before any SQL text exists. `Ok(None)` when the table or column
/// name isn't a plain identifier; the caller then binds the key, and the guard can't recognise
/// mass writes on that table, so it refuses them.
pub(crate) fn scoped_predicate(
    table: &str,
    column: &str,
    key: &str,
) -> laravel::Result<Option<laravel::db::Raw>> {
    let key = crate::TenantKey::parse(key)?;
    let plain = |name: &str| {
        name.bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_lowercase() || byte == b'_')
            && name
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
    };
    if !(plain(table) && plain(column)) {
        return Ok(None);
    }
    Ok(Some(literal_predicate(table, column, &key)))
}

/// The SQL text of `table.column = 'key'`. Takes a [`TenantKey`](crate::TenantKey), so only a
/// validated key can reach the literal.
fn literal_predicate(table: &str, column: &str, key: &crate::TenantKey) -> laravel::db::Raw {
    use laravel::db::SqlSafeStr as _;

    // `#[doc(hidden)]` in the framework: the only way to put runtime SQL text into a condition.
    laravel::db::Raw::__verbatim(
        laravel::db::AssertSqlSafe(format!("{table}.{column} = '{key}'")).into_sql_str(),
    )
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Hostile strings pushed through the path where the key becomes an SQL literal are refused
    /// with `InvalidKey` before any SQL text is built: `scoped_predicate` returns an error, and
    /// `literal_predicate`, the only code that writes the literal, accepts only a `TenantKey`.
    #[test]
    fn hostile_keys_are_refused_before_the_literal_is_built() {
        let hostile = [
            "",
            "acme'",
            "acme' or '1' = '1",
            "acme'; drop table posts; --",
            "acme/*",
            "acme*/",
            "acme\\",
            "acme\0",
            "acme\u{0}x",
            "acme\u{2019}", // right single quotation mark
            "acme\u{ff07}", // fullwidth apostrophe
            "\u{0430}cme",  // Cyrillic a
            "ａｃｍｅ",     // fullwidth letters
            "acme\u{301}",  // combining accent
            "acme\u{200b}", // zero-width space
            "acme\n",
            "acme $1",
            "Acme",
            &"a".repeat(65),
        ];
        for key in hostile {
            let refused = scoped_predicate("posts", "tenant_id", key);
            assert!(
                matches!(
                    refused.as_ref().map_err(|error| error.downcast_ref()),
                    Err(Some(crate::TenancyError::InvalidKey { .. }))
                ),
                "{key:?} wasn't refused"
            );
        }
        assert!(
            scoped_predicate("posts", "tenant_id", "acme")
                .unwrap()
                .is_some()
        );
        // A table name that isn't a plain identifier binds the key instead of inlining it.
        assert!(
            scoped_predicate("Posts", "tenant_id", "acme")
                .unwrap()
                .is_none()
        );
    }
}
