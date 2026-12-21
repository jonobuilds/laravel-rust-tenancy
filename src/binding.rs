//! Route model binding inside a tenant: [`TenantBound`].
//!
//! The framework finds a route's model by its key alone, `first()` of the rows that match. With
//! every tenant's rows in one table, that can be another tenant's row even when the current
//! tenant has a row with the same key, so checking the row it returns isn't enough: the tenant
//! has to be part of the lookup.
//!
//! The framework has no hook for that, but it does narrow a lookup by a relationship to the
//! parameter before it, and it finds those relationships in a compile-time registry. So
//! [`belongs_to_tenant!`](crate::belongs_to_tenant) registers one more "relationship" per model
//! ([`tenant_scope`]): to a parent parameter named [`TENANT`], which no route can have, whose
//! value is the tenant's key. Looking a model up with that parameter as its last parent runs the
//! framework's own binding, with the key or `{model:field}` the route names, over
//! [`tenant_query`]'s rows only.
//!
//! The real parents still scope the lookup. `tenant_query` applies them itself, with a copy of
//! the framework's rules for choosing the relationship ([`relationship`]), and looks each parent
//! up inside the tenant too.

use std::any::{Any, TypeId};
use std::future::ready;
use std::marker::PhantomData;
use std::pin::Pin;

use laravel::axum::extract::FromRequestParts;
use laravel::axum::http::request::Parts;
use laravel::db::Builder;
use laravel::http::Request;
use laravel::model::{__RouteBinding, __RouteScope, __Side, Model};
use laravel::routing::{__Parameter, Bound, RouteModel};
use laravel::str::Str as _;

use crate::models::{BelongsToTenant, in_current_tenant};
use crate::{TenancyError, tenancy};

/// The name of the parameter that holds the tenant's key. A route's parameters can't have a `:`
/// in their names, where it starts the field in `{model:field}`.
const TENANT: &str = ":tenant";

/// The type registered as the "model" of the [`TENANT`] parameter.
enum CurrentTenant {}

/// Route model binding that finds only the current tenant's rows, and responds `404 Not Found`
/// for any other.
///
/// Laravel's own binding (a handler argument of the model type, or `Bound<M>`) finds the row by
/// its route key with the model's unscoped query. In single-database mode that finds **any
/// tenant's** row. Use `TenantBound<M>` instead. In database-per-tenant mode, the tenant's
/// connection already isolates rows, and `TenantBound` also checks that a tenant is set.
///
/// ```no_run
/// use laravel::model::model;
/// use laravel_rust_tenancy::models::TenantBound;
///
/// #[model(hooks)]
/// pub struct Post { pub id: i64, pub tenant_id: String, pub title: String }
///
/// laravel_rust_tenancy::belongs_to_tenant!(Post, tenant_id);
///
/// // GET /posts/{post}
/// async fn show(TenantBound(post): TenantBound<Post>) -> String {
///     post.title
/// }
/// ```
///
/// Everything else works as in Laravel's binding: `{post:slug}` finds the row by another column,
/// and a nested route such as `/projects/{project:slug}/posts/{post:slug}` finds only the
/// project's posts. The parents a binding is scoped to are looked up inside the tenant too,
/// however the handler takes them. Take every tenant model in the route as a `TenantBound`: a
/// plain `Project` argument beside it is still any tenant's.
#[derive(Debug, Clone)]
pub struct TenantBound<M>(pub M);

/// A model that `belongs_to_tenant!` has registered for [`TenantBound`].
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "`{Self}` isn't registered as a tenant model, so `TenantBound` can't find its rows",
    label = "not declared with `belongs_to_tenant!`",
    note = "declare it with `belongs_to_tenant!({Self}, tenant_id)`, or with \
            `belongs_to_tenant!({Self}, tenant_id, own_hooks)` when the model implements `Hooks` itself"
)]
pub trait __TenantRouteModel: BelongsToTenant + RouteModel {}

impl<M, S> FromRequestParts<S> for TenantBound<M>
where
    M: __TenantRouteModel,
    S: Send + Sync,
{
    type Rejection = laravel::Error;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> laravel::Result<Self> {
        tenancy::require_key()?;
        let Bound(located) = Bound::<Located<M>>::from_request_parts(parts, state).await?;
        located.find().await.map(Self)
    }
}

impl<M: __TenantRouteModel> TenantBound<M> {
    /// The current tenant's `M` that the request's route names, for code that has the request but
    /// not the handler's arguments: a form's `authorize` and `rules`, or middleware.
    ///
    /// Use it in place of `request.bound()`, which finds any tenant's row. The parameter is the
    /// model's own (`{post}` for `Post`), by its route key or by the field in `{post:slug}`, and a
    /// nested route scopes it to its parents. The request finds each row once, so this and a
    /// `TenantBound` argument share one query.
    ///
    /// ```no_run
    /// # use laravel::auth::{Authenticatable, RememberToken, policy};
    /// # use laravel::hash::PasswordHash;
    /// use laravel::http::Request;
    /// # use laravel::model::model;
    /// use laravel::validation::{Validate, ValidatesRequest};
    /// use laravel_rust_tenancy::models::TenantBound;
    /// # #[model(hooks)]
    /// # pub struct Post { pub id: i64, pub tenant_id: String, pub author_id: i64 }
    /// # laravel_rust_tenancy::belongs_to_tenant!(Post, tenant_id);
    /// # #[model]
    /// # #[derive(Authenticatable)]
    /// # pub struct User { pub id: i64, #[serde(skip)] pub password: PasswordHash, #[serde(skip)] pub remember_token: Option<RememberToken> }
    /// # pub struct PostPolicy;
    /// # #[policy]
    /// # impl PostPolicy {
    /// #     pub fn update(user: &User, post: &Post) -> bool { post.author_id == user.id }
    /// # }
    ///
    /// #[derive(serde::Deserialize, Validate)]
    /// pub struct UpdatePost { pub title: String }
    ///
    /// impl ValidatesRequest for UpdatePost {
    ///     async fn authorize(request: &Request) -> laravel::Result<bool> {
    ///         let post = TenantBound::<Post>::load(request).await?;
    ///         request.authorize(PostPolicy::update, &post).await?;
    ///         Ok(true)
    ///     }
    /// }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`TenancyError::NoTenant`] when no tenant is set, a `404` when the tenant has no
    /// such row, or the query's error. Fails when the route has no such parameter.
    pub async fn load(request: &Request) -> laravel::Result<M> {
        Self::load_as(request, M::PARAMETER).await
    }

    /// [`load`](Self::load) by another parameter than the model's own, such as `source` in
    /// `/posts/{source}/copies`. Use it in place of `request.model("source")`.
    ///
    /// # Errors
    ///
    /// As [`load`](Self::load).
    pub async fn load_as(request: &Request, parameter: &str) -> laravel::Result<M> {
        tenancy::require_key()?;
        let located: Located<M> = request.model(parameter).await?;
        located.find().await
    }
}

impl<M> std::ops::Deref for TenantBound<M> {
    type Target = M;

    fn deref(&self) -> &M {
        &self.0
    }
}

/// Where a route names an `M`: its parameter, and the parents the route scopes it to. The
/// framework works these out for each [`RouteModel`] and hands them to `__find_in_route`; this
/// one returns them instead of finding a record.
struct Located<M> {
    param: __Parameter,
    parents: Vec<__Parameter>,
    model: PhantomData<fn() -> M>,
}

impl<M> Clone for Located<M> {
    fn clone(&self) -> Self {
        Self {
            param: self.param.clone(),
            parents: self.parents.clone(),
            model: PhantomData,
        }
    }
}

impl<M: RouteModel> RouteModel for Located<M> {
    const PARAMETER: &'static str = M::PARAMETER;
    type Key = M::Key;

    fn find(_key: M::Key) -> impl Future<Output = laravel::Result<Option<Self>>> + Send {
        ready(Ok(None))
    }

    fn __find_in_route<'a>(
        param: &'a __Parameter,
        parents: &'a [__Parameter],
    ) -> impl Future<Output = laravel::Result<Option<Self>>> + Send + 'a {
        ready(Ok(Some(Self {
            param: param.clone(),
            parents: parents.to_vec(),
            model: PhantomData,
        })))
    }
}

impl<M: __TenantRouteModel> Located<M> {
    /// The current tenant's row, found once per request and tenant, or a `404`.
    async fn find(self) -> laravel::Result<M> {
        let tenant = tenant_parameter(&self.param)?;
        let parents = within_tenant(&self.param, &self.parents, &tenant);
        // The tenant's key is among the parents, so a request that works in two tenants keeps
        // their rows apart.
        let found = laravel::once_for((self.param, parents), |(param, parents)| async move {
            M::__find_in_route(&param, &parents).await
        })
        .await?;
        let model: M = found.ok_or_else(|| laravel::abort(404))?;
        // The lookup already filters by tenant. This holds even if it one day doesn't.
        model
            .ensure_current_tenant()
            .map_err(|_| TenancyError::WrongTenant.into_error())?;
        Ok(model)
    }
}

/// The parameter that stands for the current tenant beside `param`.
fn tenant_parameter(param: &__Parameter) -> laravel::Result<__Parameter> {
    Ok(__Parameter {
        name: TENANT.to_owned(),
        value: tenancy::require_key()?,
        field: None,
        extractors: param.extractors.clone(),
    })
}

/// The parents that make the framework look `param` up inside the tenant: its real ones, itself,
/// then the tenant. The framework passes a relationship's query its parameter and the ones before
/// that, so [`tenant_query`] gets the tenant, and then everything it needs to scope the model.
fn within_tenant(
    param: &__Parameter,
    parents: &[__Parameter],
    tenant: &__Parameter,
) -> Vec<__Parameter> {
    let mut chain = parents.to_vec();
    chain.push(param.clone());
    chain.push(tenant.clone());
    chain
}

/// Registers `M` as a child of the tenant's parameter.
#[doc(hidden)]
#[must_use]
pub const fn __tenant_scope<M: __TenantRouteModel>() -> __RouteScope {
    __RouteScope {
        child: TypeId::of::<M>,
        parent: TypeId::of::<CurrentTenant>,
        parent_parameter: TENANT,
        side: __Side::Parent,
        field: TENANT,
        name: "the current tenant",
        filtered: false,
        query: tenant_query::<M>,
    }
}

/// Registers `TenantBound<M>` as an extractor that binds an `M`, so that the framework knows a
/// nested route's parent is a model, and refuses a child it has no relationship to.
#[doc(hidden)]
#[must_use]
pub const fn __tenant_binding<M: __TenantRouteModel>() -> __RouteBinding {
    __RouteBinding {
        parameter: M::PARAMETER,
        model: <M as Model>::META.name,
        matches_extractor: |id| {
            id == TypeId::of::<TenantBound<M>>()
                || id == TypeId::of::<laravel::Result<TenantBound<M>>>()
        },
    }
}

type ScopedQuery<'a> =
    Pin<Box<dyn Future<Output = laravel::Result<Box<dyn Any + Send>>> + Send + 'a>>;

/// A query of the tenant's `M`s that the route's real parents own. `chain` is the real parents
/// and the `M`'s own parameter, from [`within_tenant`].
fn tenant_query<'a, M: __TenantRouteModel>(
    tenant: &'a __Parameter,
    chain: &'a [__Parameter],
) -> ScopedQuery<'a> {
    Box::pin(async move {
        if tenant.value != tenancy::require_key()? {
            return Err(TenancyError::WrongTenant.into_error());
        }
        let (param, parents) = chain
            .split_last()
            .ok_or_else(|| laravel::Error::msg("a tenant's route has no model parameter"))?;
        let query: Builder<M> = match parents.split_last() {
            None => in_current_tenant(M::unscoped())?,
            Some((parent, grandparents)) => match relationship(TypeId::of::<M>(), param, parent)? {
                Some(scope) => {
                    let parents =
                        parents_in_tenant((scope.parent)(), parent, grandparents, tenant)?;
                    let owned = (scope.query)(parent, &parents)
                        .await?
                        .downcast::<Builder<M>>()
                        .map_err(|_| {
                            laravel::Error::msg(format!("`{}` doesn't query its child", scope.name))
                        })?;
                    in_current_tenant(*owned)?
                }
                None => match bound_model(parent) {
                    Some(model) => return Err(unrelated::<M>(param, parent, model)),
                    None => in_current_tenant(M::unscoped())?,
                },
            },
        };
        Ok(Box::new(query) as Box<dyn Any + Send>)
    })
}

/// The parents to look `param`, which names a `model`, up with: inside the tenant when it's a
/// tenant model. Otherwise (a central model) as the route has them, with any tenant models among
/// its own parents looked up inside the tenant.
fn parents_in_tenant(
    model: TypeId,
    param: &__Parameter,
    parents: &[__Parameter],
    tenant: &__Parameter,
) -> laravel::Result<Vec<__Parameter>> {
    if is_tenant_model(model) {
        return Ok(within_tenant(param, parents, tenant));
    }
    let Some((parent, grandparents)) = parents.split_last() else {
        return Ok(Vec::new());
    };
    let mut chain = match relationship(model, param, parent)? {
        Some(scope) => parents_in_tenant((scope.parent)(), parent, grandparents, tenant)?,
        None => grandparents.to_vec(),
    };
    chain.push(parent.clone());
    Ok(chain)
}

/// Whether `belongs_to_tenant!` registered this model.
fn is_tenant_model(model: TypeId) -> bool {
    inventory::iter::<__RouteScope>
        .into_iter()
        .any(|scope| scope.parent_parameter == TENANT && (scope.child)() == model)
}

/// The name of the model that the route's handler binds to `parent`, if any.
///
/// A copy of the framework's private `bound_model` (`laravel-rust-0.4.0/src/model/route.rs`).
fn bound_model(parent: &__Parameter) -> Option<&'static str> {
    inventory::iter::<__RouteBinding>
        .into_iter()
        .find(|binding| {
            binding.parameter == parent.name
                && parent
                    .extractors
                    .iter()
                    .any(|&id| (binding.matches_extractor)(id))
        })
        .map(|binding| binding.model)
}

/// The framework's error for a scoped binding whose models have no relationship.
fn unrelated<M: Model>(param: &__Parameter, parent: &__Parameter, model: &str) -> laravel::Error {
    laravel::Error::msg(format!(
        "can't scope `{{{}}}` to `{{{}}}`: no relationship connects `{}` to `{model}`. Add one, or \
             call `without_scoped_bindings()` on the route",
        param.name,
        parent.name,
        M::META.name,
    ))
}

/// The relationship that scopes the `child` model, which `param` names, to the model that
/// `parent` names, or `None` when none connects them.
///
/// A copy of the framework's private `scope` (`laravel-rust-0.4.0/src/model/route.rs`), so that a
/// `TenantBound` child is scoped through the same relationship as a plain one.
/// `tests/tripwire.rs` fails when the framework changes its rules, and `tests/tenant_bound.rs`
/// compares the two on every rule.
fn relationship(
    child: TypeId,
    param: &__Parameter,
    parent: &__Parameter,
) -> laravel::Result<Option<&'static __RouteScope>> {
    let scopes: Vec<&__RouteScope> = inventory::iter::<__RouteScope>
        .into_iter()
        .filter(|scope| (scope.child)() == child)
        .collect();
    let field_parents: Vec<TypeId> = scopes
        .iter()
        .filter(|scope| scope.side == __Side::Child && scope.field == parent.name)
        .map(|scope| (scope.parent)())
        .collect();
    let between: Vec<&__RouteScope> = scopes
        .into_iter()
        .filter(|scope| {
            scope.parent_parameter == parent.name || field_parents.contains(&(scope.parent)())
        })
        .collect();
    let plural = param.name.plural();
    let find = |side: __Side, field: &str| {
        between
            .iter()
            .find(|scope| scope.side == side && scope.field == field)
            .copied()
    };
    // A relationship with a `filter` holds some of the rows that one without holds, so the only
    // one without a filter owns the child.
    let only = |side: __Side| {
        let sides: Vec<&__RouteScope> = between
            .iter()
            .filter(|scope| scope.side == side)
            .copied()
            .collect();
        let unfiltered: Vec<&__RouteScope> = sides
            .iter()
            .filter(|scope| !scope.filtered)
            .copied()
            .collect();
        match (&sides[..], &unfiltered[..]) {
            ([scope], _) | (_, [scope]) => Some(*scope),
            _ => None,
        }
    };
    let chosen = find(__Side::Parent, &plural)
        .or_else(|| find(__Side::Child, &parent.name))
        .or_else(|| only(__Side::Parent))
        .or_else(|| only(__Side::Child));
    if chosen.is_none() && !between.is_empty() {
        let mut names: Vec<String> = between
            .iter()
            .map(|scope| format!("`{}`", scope.name))
            .collect();
        names.sort();
        return Err(laravel::Error::msg(format!(
            "can't tell how `{{{}}}` belongs to `{{{}}}`: through {}. Name the parent's relationship after the \
                 parameter in the plural, as `{plural}`, or the child's after the parent's parameter, or call \
                 `without_scoped_bindings()` on the route",
            param.name,
            parent.name,
            names.join(" or "),
        )));
    }
    Ok(chosen)
}
