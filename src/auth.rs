//! Keeping signed-in users inside their own tenant, for single-database mode.
//!
//! In single-database mode, users of every tenant share one table. Laravel's session guard and
//! request guards look users up by ID, login or token without knowing about tenants. So without
//! these layers, tenant A's user can sign in on tenant B's host: by password, by a remember-me
//! cookie, or with an API token.
//!
//! Two layers close that:
//!
//! 1. [`TenantUsers`] wraps the application's user provider and scopes the session guard's
//!    lookups to the current tenant. A login by email only finds the current tenant's user,
//!    even when another tenant has a user with the same email. A user ID from the session or a
//!    remember-me cookie only resolves to a user of the current tenant.
//! 2. [`EnsureUserBelongsToTenant`] runs after authentication and checks the signed-in user,
//!    from any guard (session, remember-me, or a request guard such as an API-token guard),
//!    against the current tenant. On a mismatch it logs the user out, invalidates the session
//!    and responds `403`.
//!
//! In database-per-tenant mode, each tenant's users live in its own database, so both layers
//! are unnecessary. `EnsureUserBelongsToTenant` does nothing in that mode.
//!
//! Whatever the mode, [`login_origin`] tells listeners for the framework's login events whether
//! the user signed in themselves.
//!
//! ```text
//! web group (StartSession) → InitializeTenancy → BindSessionToTenant → auth middleware
//!     → EnsureUserBelongsToTenant → handler
//! ```

use std::marker::PhantomData;
use std::sync::Arc;

use laravel::auth::{Auth, Authenticatable, TwoFactorUpdate, UserProvider};
use laravel::axum::extract::FromRequestParts as _;
use laravel::container::Container;
use laravel::hash::PasswordHash;
use laravel::http::{Middleware, Next, Request, Response};

use crate::config::with_config;
use crate::models::TenantModel;
use crate::{Mode, TenancyError, tenancy};

pub use crate::login::{LoginOrigin, login_origin};

/// A user that belongs to a tenant. Implement it on the application's user model.
///
/// ```
/// use laravel_rust_tenancy::auth::TenantUser;
///
/// struct User { tenant_id: Option<String> }
///
/// impl TenantUser for User {
///     fn user_tenant_key(&self) -> Option<&str> {
///         self.tenant_id.as_deref()
///     }
/// }
/// ```
pub trait TenantUser {
    /// The column [`TenantUsers`] finds users by when they log in. The default is `email`.
    const LOGIN_COLUMN: &'static str = "email";

    /// The column [`TenantUsers`] finds users by for password resets. The default is `email`.
    /// Set it when users log in by another column, such as a username, and their email address
    /// is in a column not named `email`.
    const EMAIL_COLUMN: &'static str = "email";

    /// The key of the tenant the user belongs to, or `None` for a central user, such as an
    /// operator who signs in only on central routes.
    fn user_tenant_key(&self) -> Option<&str>;

    /// Whether the user belongs to the current tenant, or is a central user on a central route.
    /// Fails closed: when the scope and the active connection disagree, no user belongs.
    fn belongs_to_current_tenant(&self) -> bool {
        tenancy::checked_key().is_ok_and(|key| self.user_tenant_key() == key.as_deref())
    }
}

/// A user provider that scopes the session guard's lookups to the current tenant.
///
/// It wraps the application's provider `P`, usually `laravel::model::Users<User>`, and keeps
/// its password, remember-token and email-verification writes. It changes the lookups:
///
/// - `find(id)`, used for the session's user and for remember-me cookies, returns the user only
///   when it belongs to the current tenant. Otherwise the guard treats the request as a guest.
/// - `find_for_login(login)`, used for password logins, queries the current tenant's users
///   through [`TenantModel::for_tenant`], by [`TenantUser::LOGIN_COLUMN`]. Outside a tenant scope
///   it finds no one.
/// - `find_by_email(email)`, used for password resets, does the same by
///   [`TenantUser::EMAIL_COLUMN`], whatever column users log in by.
///
/// ```no_run
/// use laravel::model;
/// use laravel_rust_tenancy::auth::TenantUsers;
/// # #[laravel::model::model(hooks)]
/// # #[derive(laravel::auth::Authenticatable)]
/// # pub struct User {
/// #     pub id: i64, pub tenant_id: String, pub email: String,
/// #     #[serde(skip)] pub password: laravel::hash::PasswordHash,
/// #     #[serde(skip)] pub remember_token: Option<laravel::auth::RememberToken>,
/// # }
/// # laravel_rust_tenancy::belongs_to_tenant!(User, tenant_id);
/// # impl laravel_rust_tenancy::auth::TenantUser for User {
/// #     fn user_tenant_key(&self) -> Option<&str> { Some(&self.tenant_id) }
/// # }
///
/// laravel::Application::configure().with_auth(|auth, _| {
///     auth.session::<TenantUsers<model::Users<User>>>();
/// });
/// ```
pub struct TenantUsers<P> {
    inner: Arc<P>,
}

impl<P> std::fmt::Debug for TenantUsers<P> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenantUsers").finish_non_exhaustive()
    }
}

impl<P: UserProvider> TenantUsers<P> {
    /// Wrap `inner`.
    pub fn new(inner: P) -> Self {
        Self {
            inner: Arc::new(inner),
        }
    }
}

impl<P> UserProvider for TenantUsers<P>
where
    P: UserProvider,
    P::User: TenantUser + TenantModel,
{
    type User = P::User;

    async fn find(
        &self,
        id: &<Self::User as Authenticatable>::Id,
    ) -> laravel::Result<Option<Self::User>> {
        Ok(self
            .inner
            .find(id)
            .await?
            .filter(TenantUser::belongs_to_current_tenant))
    }

    async fn find_for_login(&self, login: &str) -> laravel::Result<Option<Self::User>> {
        find_in_tenant::<P::User>(<P::User as TenantUser>::LOGIN_COLUMN, login).await
    }

    // Overridden, not left to the framework's default, which calls `find_for_login` only when
    // users log in by `email` and fails otherwise. Not forwarded to the inner provider either:
    // in single-database mode its query isn't limited to the tenant, so it could find another
    // tenant's user with the same address first.
    async fn find_by_email(&self, email: &str) -> laravel::Result<Option<Self::User>> {
        find_in_tenant::<P::User>(<P::User as TenantUser>::EMAIL_COLUMN, email).await
    }

    fn update_password(
        &self,
        user: &Self::User,
        password: &PasswordHash,
    ) -> impl Future<Output = laravel::Result<()>> + Send {
        let vouched = vouch_for_write(user);
        async move {
            // Held across the inner provider's write, and removes any token left unused, the
            // model hook's included, when the write completes or fails.
            let _guard = vouched?;
            self.inner.update_password(user, password).await
        }
    }

    fn update_remember_token(
        &self,
        user: &Self::User,
        token: &str,
    ) -> impl Future<Output = laravel::Result<()>> + Send {
        let vouched = vouch_for_write(user);
        async move {
            // Held across the inner provider's write, and removes any token left unused, the
            // model hook's included, when the write completes or fails.
            let _guard = vouched?;
            self.inner.update_remember_token(user, token).await
        }
    }

    // The inner provider's result is the row as it now is. Compare-and-write is the inner
    // provider's rule, so a conflict's `Ok(None)` goes back as it is.
    fn update_two_factor(
        &self,
        user: &Self::User,
        update: TwoFactorUpdate<'_>,
    ) -> impl Future<Output = laravel::Result<Option<Self::User>>> + Send {
        let vouched = vouch_for_write(user);
        async move {
            // Held across the inner provider's write, and removed unused when it wrote nothing.
            let _guard = vouched?;
            let updated = self.inner.update_two_factor(user, update).await?;
            Ok(updated.filter(TenantUser::belongs_to_current_tenant))
        }
    }

    fn mark_email_as_verified(
        &self,
        user: &Self::User,
    ) -> impl Future<Output = laravel::Result<()>> + Send {
        let vouched = vouch_for_write(user);
        async move {
            // Held across the inner provider's write, and removes any token left unused, the
            // model hook's included, when the write completes or fails.
            let _guard = vouched?;
            self.inner.mark_email_as_verified(user).await
        }
    }

    // `#[doc(hidden)]` in the framework, but part of the public trait: forward to the inner
    // provider, so validation rules that skip the logged-in user use the right column.
    fn __id_column() -> &'static str {
        P::__id_column()
    }

    // `model::Users` builds itself rather than coming from the container, so resolve the inner
    // provider the way it resolves, and wrap it.
    async fn __resolve(container: Container) -> laravel::Result<Arc<Self>> {
        Ok(Arc::new(Self {
            inner: P::__resolve(container).await?,
        }))
    }
}

/// The current tenant's user whose `column` is `value`, through [`TenantModel::for_tenant`].
/// Outside a tenant scope, no one.
async fn find_in_tenant<U>(column: &str, value: &str) -> laravel::Result<Option<U>>
where
    U: TenantUser + TenantModel,
{
    if tenancy::checked_key()?.is_none() {
        return Ok(None);
    }
    let column = laravel::db::col(format!(
        "{}.{}",
        <U as laravel::model::Model>::META.table,
        column
    ));
    let user = U::for_tenant()?
        .filter(column.eq(value.to_owned()))
        .first()
        .await?;

    Ok(user.filter(TenantUser::belongs_to_current_tenant))
}

/// Before the inner provider updates `user`'s row (password, remember token, verification),
/// check that the user belongs to the current tenant and tell the single-database write guard
/// that the update is tenant-checked.
fn vouch_for_write<U: TenantUser + TenantModel>(
    user: &U,
) -> laravel::Result<Option<tenancy::WriteGuard>> {
    if tenancy::checked_key()?.is_none() {
        // Central code isn't guarded.
        return Ok(None);
    }
    if !user.belongs_to_current_tenant() {
        return Err(TenancyError::UserTenantMismatch.into_error());
    }
    Ok(Some(tenancy::authorise_write(
        <U as laravel::model::Model>::META.table,
        crate::single_guard::WriteKind::Update,
    )))
}

/// Rejects a signed-in user who doesn't belong to the current tenant, from any guard.
///
/// It runs after authentication and reads the request's user with `request.user::<U>()`. That
/// covers the session guard, remember-me cookies, and request guards (such as API tokens)
/// behind `Authenticate::via`. When the user's [`TenantUser::user_tenant_key`] isn't the
/// current tenant, it logs the user out (rotating their remember token), invalidates the session,
/// and responds `403` with [`TenancyError::UserTenantMismatch`]. Guests pass through.
///
/// In database-per-tenant mode it does nothing: each tenant's users are in its own database.
///
/// ```no_run
/// use laravel::routing::Router;
/// use laravel_rust_tenancy::auth::EnsureUserBelongsToTenant;
/// use laravel_rust_tenancy::middleware::{BindSessionToTenant, InitializeTenancy};
/// # #[derive(Clone)] struct User { tenant_id: String }
/// # impl laravel::auth::Authenticatable for User {
/// #     type Id = i64;
/// #     fn auth_id(&self) -> i64 { 1 }
/// #     fn auth_password(&self) -> Option<&laravel::hash::PasswordHash> { None }
/// #     fn remember_token(&self) -> Option<&str> { None }
/// # }
/// # impl laravel_rust_tenancy::auth::TenantUser for User {
/// #     fn user_tenant_key(&self) -> Option<&str> { Some(&self.tenant_id) }
/// # }
///
/// fn routes(route: &mut Router, initialize: impl laravel::http::Middleware) {
///     route
///         .middleware(initialize)
///         .middleware(BindSessionToTenant)
///         .middleware(EnsureUserBelongsToTenant::<User>::new())
///         .group(|route| {
///             route.get("/dashboard", || async { "Dashboard" });
///         });
/// }
/// ```
pub struct EnsureUserBelongsToTenant<U>(PhantomData<fn() -> U>);

impl<U> EnsureUserBelongsToTenant<U> {
    /// The middleware for user type `U`.
    #[must_use]
    pub const fn new() -> Self {
        Self(PhantomData)
    }
}

impl<U> Default for EnsureUserBelongsToTenant<U> {
    fn default() -> Self {
        Self::new()
    }
}

impl<U> Clone for EnsureUserBelongsToTenant<U> {
    fn clone(&self) -> Self {
        Self::new()
    }
}

impl<U> std::fmt::Debug for EnsureUserBelongsToTenant<U> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EnsureUserBelongsToTenant")
    }
}

impl<U> Middleware for EnsureUserBelongsToTenant<U>
where
    U: Authenticatable + TenantUser,
{
    async fn handle(&self, request: Request, next: Next) -> laravel::Result<Response> {
        if with_config(|config| config.mode)? == Mode::Database {
            return Ok(next.run(request).await);
        }

        let Some(user) = request.user::<U>().await? else {
            return Ok(next.run(request).await);
        };
        if user.belongs_to_current_tenant() {
            return Ok(next.run(request).await);
        }

        // The request is rejected, so take it apart to reach the session guard. Log the user out
        // if the guard holds them. A request guard's user, such as an API token's, has no session
        // login to end, so invalidate whatever session there is.
        let session = request.session().ok().cloned();
        let (mut parts, _body) = request.into_http().into_parts();
        let logged_out = match Auth::<U>::from_request_parts(&mut parts, &()).await {
            // Centrally: rotating the user's remember token writes to another tenant's row, which
            // the single-database write guard refuses inside this tenant's scope.
            Ok(auth) => tenancy::central(auth.logout()).await.is_ok(),
            Err(_) => false,
        };
        if !logged_out && let Some(session) = session {
            session.invalidate()?;
        }

        Err(TenancyError::UserTenantMismatch.into_error())
    }
}
