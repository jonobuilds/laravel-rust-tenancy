//! Login handoff: a user signed in on the central domain continues, signed in, on their
//! tenant's own domain.
//!
//! **Experimental.** It signs a user in on a tenant's domain from a token made on the central
//! domain, and has not had an independent review.
//!
//! Cookies don't cross from `example.com` to `acme.example.com` or `acme.com`, so a sign-in on
//! the central domain doesn't reach the tenant. A handoff carries it across with the same
//! one-time tokens as [impersonation](crate::impersonation), and the same checks, but the
//! session isn't marked impersonated: the user is signed in as themselves.
//!
//! The central side creates a token for a tenant, one of its users and the user type's session
//! guard, with a redirect path and a short lifetime (60 seconds by default). Only a hash of it is
//! stored, centrally, in the impersonation tokens table, marked as a handoff. A tenant route
//! redeems it: once, atomically, only on that tenant's host and never on a central domain. On
//! success it signs the user in and redirects to the stored path, so the token doesn't stay in
//! the address bar.
//!
//! ```no_run
//! use laravel::http::{Redirect, Request};
//! use laravel::prelude::Params;
//! use laravel_rust_tenancy::handoff::{self, Handoff};
//! use laravel_rust_tenancy::{Tenant, urls};
//! # #[derive(Clone)] struct User { id: i64 }
//! # impl laravel::auth::Authenticatable for User {
//! #     type Id = i64;
//! #     fn auth_id(&self) -> i64 { self.id }
//! #     fn auth_password(&self) -> Option<&laravel::hash::PasswordHash> { None }
//! #     fn remember_token(&self) -> Option<&str> { None }
//! # }
//! # impl laravel_rust_tenancy::auth::TenantUser for User {
//! #     fn user_tenant_key(&self) -> Option<&str> { None }
//! # }
//! # async fn find_user(id: i64) -> laravel::Result<Option<User>> { Ok(None) }
//! # #[derive(Clone)] struct Team(String);
//! # impl Tenant for Team { fn tenant_key(&self) -> String { self.0.clone() } }
//!
//! // Central, after the user signed in centrally and chose `acme`, of which they are user 42:
//! async fn go(team: Team) -> laravel::Result<Redirect> {
//!     let token = Handoff::new::<User>(&team, 42).redirect_to("/dashboard")?.create().await?;
//!     Ok(Redirect::to(urls::to(&team, &format!("/handoff/{}", token.secret()))?))
//! }
//!
//! // Tenant: `route.get("/handoff/{token}", arrive)` among the tenant routes.
//! async fn arrive(Params(token): Params<String>, request: Request) -> laravel::Result<Redirect> {
//!     handoff::consume::<User, _, _>(request, &token, |id| async move {
//!         let Ok(id) = id.parse() else { return Ok(None) };
//!         find_user(id).await
//!     })
//!     .await
//! }
//! ```
//!
//! **The package performs no authorisation.** Before calling [`Handoff::create`], the central
//! application must have signed the user in and checked that they are the tenant user it names.
//! Never take the user ID or the tenant from the request.
//!
//! Register [`impersonation::migrations`](crate::impersonation::migrations) and run `migrate`:
//! handoff tokens need its `purpose` column.

use std::time::Duration;

use laravel::auth::{Auth, Authenticatable, TwoFactorRequired};
use laravel::axum::extract::FromRequestParts as _;
use laravel::http::{Redirect, Request};
use laravel::time::Timestamp;

use crate::Tenant;
use crate::auth::TenantUser;
use crate::impersonation::{Impersonation, ImpersonationToken, Purpose, Redeemed, redeem};
use crate::login::MarkedLogin;
use crate::tenancy;

/// What [`Handoff::create`] records as who started a handoff.
pub const STARTED_BY: &str = "handoff";

/// The session key `Redirect::intended` reads. Private in the framework: `tests/two_factor.rs`
/// checks that a handoff's path arrives.
const INTENDED: &str = "url.intended";

/// A login handoff about to be started: see [the module](self).
#[derive(Debug, Clone)]
#[must_use = "nothing happens until `create` is awaited"]
pub struct Handoff {
    inner: Impersonation,
}

impl Handoff {
    /// Hand user `user_id` of `tenant` over, to be signed in by the session guard of user type
    /// `U`. The user ID is stored as it displays, and given back to the loader in [`consume`].
    ///
    /// When the tenant [stores its database identity](crate::Tenant::database_identity), the
    /// token is bound to it, so it can't be used on a tenant provisioned again under the key.
    pub fn new<U: Authenticatable>(tenant: &impl Tenant, user_id: impl std::fmt::Display) -> Self {
        Self {
            inner: Impersonation::new::<U>(tenant, user_id)
                .started_by(STARTED_BY)
                .for_purpose(Purpose::Handoff),
        }
    }

    /// Where to send the browser once signed in: a path on the tenant's host. The default is
    /// `/`.
    ///
    /// # Errors
    ///
    /// [`TenancyError::InvalidRedirectPath`](crate::TenancyError::InvalidRedirectPath) unless
    /// `path` starts with exactly one `/` and has no backslash, control character, scheme or
    /// host.
    pub fn redirect_to(mut self, path: &str) -> laravel::Result<Self> {
        self.inner = self.inner.redirect_to(path)?;
        Ok(self)
    }

    /// How long the token works: 60 seconds by default, at most
    /// [`impersonation::MAX_LIFETIME`](crate::impersonation::MAX_LIFETIME). A handoff is
    /// followed at once, so keep it short.
    pub fn lifetime(mut self, lifetime: Duration) -> Self {
        self.inner = self.inner.lifetime(lifetime);
        self
    }

    /// Say that the central application already asked this user for their second factor, so that
    /// [`consume`] doesn't ask again.
    ///
    /// Without it, a user with two-factor authentication enabled is sent to the tenant's
    /// challenge page, since a central sign-in by password alone would otherwise get around their
    /// second factor. Call it only after the user entered a code (or a recovery code) in this
    /// central session, for the account the tenant's user stands for. It changes nothing for a
    /// user without two-factor authentication.
    pub fn two_factor_confirmed(mut self) -> Self {
        self.inner = self.inner.for_purpose(Purpose::HandoffTwoFactor);
        self
    }

    /// Store the token's hash centrally and return the token. Refused inside any tenant scope,
    /// as [`Impersonation::create`] is, with the same error.
    ///
    /// # Errors
    ///
    /// As [`Impersonation::create`].
    pub async fn create(self) -> laravel::Result<ImpersonationToken> {
        self.inner.create().await
    }
}

/// Dispatched, centrally, when a handoff token is redeemed, before the user is signed in, or asked
/// for a two-factor code. A listener that fails stops the sign-in.
#[derive(Debug, Clone, laravel::event::Event)]
#[non_exhaustive]
pub struct HandoffCompleted {
    /// The tenant.
    pub tenant: String,
    /// The user signed in.
    pub user_id: String,
    /// When.
    pub at: Timestamp,
}

/// Redeem a handoff `token` on a tenant route and sign its user in: see [the module](self).
///
/// Run it inside the tenant's routes, after `InitializeTenancy` (and `BindSessionToTenant`, in
/// the `web` group). It refuses with
/// [`TenancyError::ImpersonationRefused`](crate::TenancyError::ImpersonationRefused) exactly
/// where [`impersonation::consume`](crate::impersonation::consume) does: on a central domain or
/// with no tenant in scope; for a malformed, unknown or wrong token; for a token made for another
/// tenant, guard or database of the tenant; once expired or used; and when `find_user` finds
/// nobody, or in single-database mode a user of another tenant. It also refuses an
/// **impersonation** token, and `impersonation::consume` refuses a handoff token, both before the
/// token is marked used.
///
/// Then it removes any impersonation the session recorded, signs the user in with
/// `Auth::<U>::login`, which gives the session a new ID, and redirects to the stored path. If the
/// login fails, the session keeps the impersonation.
///
/// A user with two-factor authentication enabled isn't signed in yet: as with a password login,
/// the framework sends them to the page marked `#[laravel::auth::page(two_factor_challenge)]`
/// (a client that expects JSON gets `{"two_factor": true}`), and signs them in there once they
/// enter a code. The stored path is where `Redirect::intended` then goes. The token is used up,
/// and the session is a guest's meanwhile. A handoff made with
/// [`two_factor_confirmed`](Handoff::two_factor_confirmed) signs them in at once.
///
/// The login dispatches the framework's `LoggedIn` and `UserAuthenticated` events, as a user's own
/// does. Their listeners can tell with [`login_origin`](crate::auth::login_origin).
///
/// # Errors
///
/// As above, a failing [`HandoffCompleted`] listener, `laravel::auth::TwoFactorRequired` for a
/// user who has to enter a code, and the errors of the queries, the session and the guard.
pub async fn consume<U, F, Fut>(
    request: Request,
    token: &str,
    find_user: F,
) -> laravel::Result<Redirect>
where
    U: Authenticatable + TenantUser,
    F: FnOnce(String) -> Fut + Send,
    Fut: Future<Output = laravel::Result<Option<U>>> + Send,
{
    let Redeemed {
        user,
        record,
        tenant,
        now,
    } = redeem::<U, F, Fut>(&request, token, find_user, Purpose::Handoff).await?;

    let completed = HandoffCompleted {
        tenant: tenant.to_string(),
        user_id: record.user_id,
        at: now,
    };
    Box::pin(tenancy::central(completed.dispatch())).await?;

    let session = request.session()?.clone();
    let (mut parts, _body) = request.into_http().into_parts();
    let auth = Auth::<U>::from_request_parts(&mut parts, &()).await?;
    // Before the login, which dispatches the framework's events; taken back if it fails. A login
    // that asks for a code gives the session a new ID and signs out whoever it held, so an
    // impersonation it recorded stays removed then too.
    let marked = MarkedLogin::handoff(&session);
    let mut login = auth.login(&user);
    if record.purpose != Purpose::HandoffTwoFactor.as_str() {
        login = login.with_two_factor();
    }
    if let Err(error) = login.await {
        if error.downcast_ref::<TwoFactorRequired>().is_some() {
            session.put(INTENDED, &record.redirect_path);
        }
        return Err(error);
    }
    drop(marked);

    Ok(Redirect::to(record.redirect_path))
}
