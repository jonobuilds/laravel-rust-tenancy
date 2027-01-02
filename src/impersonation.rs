//! Signing in to a tenant as one of its users, from the central application: support staff
//! opening a customer's account, say.
//!
//! The central side creates a **one-time token** for a tenant, a user and the session guard of
//! that user type, with a redirect path and a short lifetime (60 seconds by default). Only a
//! hash of the token is stored, centrally. A tenant route consumes it: once, atomically, only on
//! that tenant's own host and never on a central domain. On success it signs the user in through
//! the framework's session guard, marks the session as impersonated with who started it, and
//! redirects to the stored path, so the token doesn't stay in the browser's address bar.
//!
//! ```no_run
//! use laravel::http::{Redirect, Request};
//! use laravel::prelude::Params;
//! use laravel_rust_tenancy::impersonation::{self, Impersonation};
//! use laravel_rust_tenancy::{Tenant, TenantKey};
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
//! // Central: an operator asks to open user 42 of `acme`.
//! async fn start(team: Team) -> laravel::Result<String> {
//!     let token = Impersonation::new::<User>(&team, 42)
//!         .started_by("support:7")
//!         .redirect_to("/dashboard")?
//!         .create()
//!         .await?;
//!     // Send the operator to `https://acme.example.com/impersonate/{token}`.
//!     Ok(token.secret().to_owned())
//! }
//!
//! // Tenant: `route.get("/impersonate/{token}", consume)` among the tenant routes.
//! async fn consume(Params(token): Params<String>, request: Request) -> laravel::Result<Redirect> {
//!     impersonation::consume::<User, _, _>(request, &token, |id| async move {
//!         let Ok(id) = id.parse() else { return Ok(None) };
//!         find_user(id).await
//!     })
//!     .await
//! }
//! ```
//!
//! Register [`migrations`] for the central table. See the documentation's "Impersonation" page.

use std::any::type_name;
use std::future::Future;
use std::time::Duration;

use laravel::auth::{Auth, Authenticatable};
use laravel::axum::extract::FromRequestParts as _;
use laravel::http::{Redirect, Request};
use laravel::model::model;
use laravel::session::Session;
use laravel::time::{Dates as _, Timestamp, ToSpan as _};
use serde::{Deserialize, Serialize};

use crate::auth::TenantUser;
use crate::config::with_config;
use crate::login::MarkedLogin;
use crate::{Mode, StoredIdentity, TenancyError, Tenant, TenantKey, tenancy};

/// The session key that marks an impersonated session.
pub const SESSION_KEY: &str = "_tenancy_impersonation";

/// The default lifetime of a token.
pub const DEFAULT_LIFETIME: Duration = Duration::from_secs(60);

/// The longest lifetime a token may have.
pub const MAX_LIFETIME: Duration = Duration::from_mins(15);

/// Characters in a token's lookup half.
const SELECTOR_LENGTH: usize = 24;
/// Characters in a token's secret half: 48 of 62 letters and digits, about 285 bits.
const VERIFIER_LENGTH: usize = 48;

/// A row of the central `tenant_impersonation_tokens` table. The token's secret half is stored
/// only as a bcrypt hash.
#[model(table = "tenant_impersonation_tokens")]
pub struct ImpersonationTokenRecord {
    /// The row's id.
    pub id: i64,
    /// The token's lookup half.
    pub selector: String,
    /// A bcrypt hash of the token's secret half.
    #[serde(skip)]
    pub verifier_hash: String,
    /// The tenant the token signs in to.
    pub tenant_key: String,
    /// The tenant's stored database identity when the token was made, if it tracks one.
    pub tenant_identity: Option<String>,
    /// The user to sign in, as the user type's ID displays.
    pub user_id: String,
    /// The user type whose session guard signs the user in.
    pub guard: String,
    /// Where to send the browser afterwards: a path on the tenant's host.
    pub redirect_path: String,
    /// Who started the impersonation.
    pub started_by: String,
    /// When the token stops working.
    pub expires_at: Timestamp,
    /// When the token was used, if it was.
    pub consumed_at: Option<Timestamp>,
    /// When the token was made.
    pub created_at: Timestamp,
    /// What the token is for: `impersonation`, or `handoff` for a
    /// [login handoff](crate::handoff) (`handoff_2fa` for one
    /// [whose user already gave their second factor](crate::handoff::Handoff::two_factor_confirmed)).
    /// Each is redeemed only by its own function.
    pub purpose: String,
}

/// What a token is for. Stored in `purpose`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Purpose {
    /// [`consume`] redeems it, and the session is marked impersonated.
    Impersonation,
    /// [`handoff::consume`](crate::handoff::consume) redeems it: a plain sign-in, which asks a
    /// user with two-factor authentication for a code.
    Handoff,
    /// The same, for a user who gave their second factor centrally. The column holds 16
    /// characters.
    HandoffTwoFactor,
}

impl Purpose {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Impersonation => "impersonation",
            Self::Handoff => "handoff",
            Self::HandoffTwoFactor => "handoff_2fa",
        }
    }

    /// Whether the function that redeems this purpose redeems a token stored as `stored`.
    fn redeems(self, stored: &str) -> bool {
        stored == self.as_str()
            || (self == Self::Handoff && stored == Self::HandoffTwoFactor.as_str())
    }
}

/// The migration that creates the central `tenant_impersonation_tokens` table. Register it with
/// `Application::configure().with_migrations(..)`.
#[must_use]
pub fn migrations() -> laravel::db::Migrations {
    token_table_migrations()
}

laravel::db::migrations!(fn token_table_migrations = "src/impersonation/migrations");

/// An impersonation about to be started: see [the module](self).
#[derive(Debug, Clone)]
#[must_use = "nothing happens until `create` is awaited"]
pub struct Impersonation {
    tenant: TenantKey,
    identity: Option<String>,
    user_id: String,
    guard: &'static str,
    redirect: String,
    lifetime: Duration,
    started_by: String,
    purpose: Purpose,
}

impl Impersonation {
    /// Impersonate the user `user_id` of `tenant`, to be signed in by the session guard of user
    /// type `U` (the framework has one session guard per user type). The user ID is stored as
    /// it displays, and given back to the loader in [`consume`].
    ///
    /// When the tenant [stores its database identity](crate::Tenant::database_identity), the
    /// token is bound to it, so it can't be used on a tenant provisioned again under the key.
    pub fn new<U: Authenticatable>(tenant: &impl Tenant, user_id: impl std::fmt::Display) -> Self {
        let identity = match tenant.database_identity() {
            StoredIdentity::Stored(identity) => Some(identity),
            _ => None,
        };
        Self {
            tenant: TenantKey::parse(tenant.tenant_key()).unwrap_or_else(|_| invalid_key()),
            identity,
            user_id: user_id.to_string(),
            guard: type_name::<U>(),
            redirect: "/".to_owned(),
            lifetime: DEFAULT_LIFETIME,
            started_by: String::new(),
            purpose: Purpose::Impersonation,
        }
    }

    /// The same token, for another purpose: a [login handoff](crate::handoff).
    pub(crate) const fn for_purpose(mut self, purpose: Purpose) -> Self {
        self.purpose = purpose;
        self
    }

    /// Where to send the browser once signed in: a path on the tenant's host, such as
    /// `/dashboard?tab=billing`. The default is `/`.
    ///
    /// # Errors
    ///
    /// [`TenancyError::InvalidRedirectPath`] unless `path` starts with exactly one `/` and has no
    /// backslash, control character, scheme or host.
    pub fn redirect_to(mut self, path: &str) -> laravel::Result<Self> {
        check_redirect(path)?;
        path.clone_into(&mut self.redirect);
        Ok(self)
    }

    /// How long the token works: 60 seconds by default, at most [`MAX_LIFETIME`].
    pub fn lifetime(mut self, lifetime: Duration) -> Self {
        self.lifetime = lifetime.min(MAX_LIFETIME);
        self
    }

    /// Who started it, such as the central operator's ID, recorded on the token and in the
    /// session.
    pub fn started_by(mut self, who: impl Into<String>) -> Self {
        self.started_by = who.into();
        self
    }

    /// Store the token's hash centrally and return the token. Call it from central code: it's
    /// refused inside any tenant scope, so code running as one tenant (a handler, a job, a
    /// seeder) doesn't mint a link into another by mistake. The package performs no
    /// authorisation: deciding who may impersonate whom is the application's job, before it
    /// calls this.
    ///
    /// The refusal catches mistakes; it doesn't stop deliberate code. Tenant-scoped code that
    /// wraps the call in [`tenancy::central`] leaves the scope and
    /// creates a token for any tenant and user it names. Nothing in one process could prevent
    /// that, so treat every call site as privileged.
    ///
    /// # Errors
    ///
    /// [`TenancyError::ImpersonationInTenantScope`] inside a tenant scope,
    /// [`TenancyError::InvalidKey`] for a tenant with an invalid key, a missing
    /// [`started_by`](Self::started_by), or the insert's error, such as a missing table.
    pub async fn create(self) -> laravel::Result<ImpersonationToken> {
        if let Some(scope) = tenancy::current_key() {
            return Err(TenancyError::ImpersonationInTenantScope { scope }.into_error());
        }
        if self.tenant.as_str() == INVALID {
            return Err(TenancyError::InvalidKey { key: String::new() }.into_error());
        }
        if self.started_by.trim().is_empty() {
            return Err(laravel::Error::msg(
                "an impersonation needs `started_by`: who started it",
            ));
        }
        let selector = laravel::str::random(SELECTOR_LENGTH);
        let verifier = laravel::str::random(VERIFIER_LENGTH);
        let hash = laravel::hash::make(&verifier).await?;
        let seconds = i64::try_from(self.lifetime.as_secs()).unwrap_or(60).max(1);
        let now = laravel::now();
        let expires_at = now.clone().plus(seconds.seconds()).timestamp();
        let stored = selector.clone();
        let record = Box::pin(tenancy::central(async move {
            ImpersonationTokenRecord::create()
                .selector(stored)
                .verifier_hash(hash.into_string())
                .tenant_key(self.tenant.to_string())
                .tenant_identity(self.identity)
                .user_id(self.user_id)
                .guard(self.guard.to_owned())
                .redirect_path(self.redirect)
                .started_by(self.started_by)
                .expires_at(expires_at)
                .created_at(now.timestamp())
                .purpose(self.purpose.as_str().to_owned())
                .await
        }))
        .await?;
        Ok(ImpersonationToken {
            secret: format!("{selector}.{verifier}"),
            expires_at: record.expires_at,
        })
    }
}

const INVALID: &str = "invalid-impersonation-tenant";

fn invalid_key() -> TenantKey {
    TenantKey::parse(INVALID).expect("a valid placeholder key")
}

/// A token from [`Impersonation::create`]. It's the only copy of the secret: put it in the link
/// to the tenant's consume route, and don't log or store it.
#[derive(Clone)]
pub struct ImpersonationToken {
    secret: String,
    expires_at: Timestamp,
}

impl std::fmt::Debug for ImpersonationToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImpersonationToken")
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

impl ImpersonationToken {
    /// The token, for the consume route's URL. URL-safe: letters, digits and one `.`.
    #[must_use]
    pub fn secret(&self) -> &str {
        &self.secret
    }

    /// When it stops working.
    #[must_use]
    pub const fn expires_at(&self) -> Timestamp {
        self.expires_at
    }
}

/// What the session records about an impersonation: see [`current`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Impersonated {
    /// The tenant.
    pub tenant: String,
    /// The impersonated user's ID.
    pub user_id: String,
    /// Who started it.
    pub started_by: String,
    /// When it started.
    pub started_at: Timestamp,
}

/// Dispatched when a token is consumed, before the user is signed in. A listener that fails
/// stops the sign-in.
#[derive(Debug, Clone, laravel::event::Event)]
#[non_exhaustive]
pub struct ImpersonationStarted {
    /// What the session records.
    pub impersonation: Impersonated,
}

/// Dispatched by [`end`] after the impersonated session is ended.
#[derive(Debug, Clone, laravel::event::Event)]
#[non_exhaustive]
pub struct ImpersonationEnded {
    /// What the session recorded.
    pub impersonation: Impersonated,
}

/// Consume `token` on a tenant route and sign its user in: see [the module](self).
///
/// Run it inside the tenant's routes, after `InitializeTenancy` (and `BindSessionToTenant`, in
/// the `web` group). In order, it refuses with [`TenancyError::ImpersonationRefused`] when:
///
/// 1. the request's host is a central domain, or no tenant is in scope;
/// 2. the token is malformed, unknown, or its secret doesn't match the stored hash;
/// 3. it was made for another purpose (a [login handoff](crate::handoff)), another tenant,
///    another guard (user type), or, for a tenant that stores its database identity, another
///    database;
/// 4. it has expired or was already used: it's marked used with one conditional update, so of
///    two requests racing, exactly one gets through;
/// 5. `find_user`, called with the stored user ID inside the tenant's scope, finds nobody, or in
///    single-database mode finds a user of another tenant
///    ([`TenantUser::belongs_to_current_tenant`]);
/// 6. an [`ImpersonationStarted`] listener fails.
///
/// Then it records [`Impersonated`] in the session under [`SESSION_KEY`], signs the user in with
/// `Auth::<U>::login` (which gives the session a new ID; no remember-me cookie), and redirects to
/// the stored path. If the login fails, the session keeps what it recorded before.
///
/// The login dispatches the framework's `LoggedIn` and `UserAuthenticated` events, as a user's own
/// does. Their listeners can tell with [`login_origin`](crate::auth::login_origin).
///
/// # Errors
///
/// As above, and the errors of the queries, the session and the guard.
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
    } = redeem::<U, F, Fut>(&request, token, find_user, Purpose::Impersonation).await?;

    let impersonated = Impersonated {
        tenant: tenant.to_string(),
        user_id: record.user_id,
        started_by: record.started_by,
        started_at: now,
    };
    // Centrally: listeners are audit trails, kept with the central application.
    let started = ImpersonationStarted {
        impersonation: impersonated.clone(),
    };
    Box::pin(tenancy::central(started.dispatch())).await?;

    let session = request.session()?.clone();
    let (mut parts, _body) = request.into_http().into_parts();
    let auth = Auth::<U>::from_request_parts(&mut parts, &()).await?;
    // Before the login, which dispatches the framework's events; taken back if it fails.
    let login = MarkedLogin::impersonation(&session, &impersonated);
    auth.login(&user).await?;
    drop(login);

    Ok(Redirect::to(record.redirect_path))
}

/// A token that passed every check of [`redeem`] and is now used.
pub(crate) struct Redeemed<U> {
    pub(crate) user: U,
    pub(crate) record: ImpersonationTokenRecord,
    pub(crate) tenant: TenantKey,
    pub(crate) now: Timestamp,
}

/// Every check [`consume`] makes, for a token of `purpose`, then mark it used and find its user.
/// Steps 1 to 5 of [`consume`]'s list; a token made for another purpose is refused before it's
/// marked used.
pub(crate) async fn redeem<U, F, Fut>(
    request: &Request,
    token: &str,
    find_user: F,
    purpose: Purpose,
) -> laravel::Result<Redeemed<U>>
where
    U: Authenticatable + TenantUser,
    F: FnOnce(String) -> Fut + Send,
    Fut: Future<Output = laravel::Result<Option<U>>> + Send,
{
    let refused = |reason: &'static str| {
        tracing::info!(
            target: "laravel_rust_tenancy",
            reason,
            purpose = purpose.as_str(),
            "one-time sign-in refused"
        );
        TenancyError::ImpersonationRefused { reason }.into_error()
    };

    let host = crate::resolvers::request_host(request)?;
    if with_config(|config| config.is_central_domain(&host))? {
        return Err(refused("consumed on a central domain"));
    }
    let Some((tenant, identity)) = tenancy::current_key_and_identity()? else {
        return Err(refused("no tenant in scope"));
    };
    let Some((selector, verifier)) = parse(token) else {
        return Err(refused("malformed token"));
    };

    let selector = selector.to_owned();
    let record = Box::pin(tenancy::central(async move {
        ImpersonationTokenRecord::query()
            .filter(ImpersonationTokenRecord::selector.eq(selector))
            // A link followed at once may be ahead of a read replica.
            .use_write_connection()
            .first()
            .await
    }))
    .await?
    .ok_or_else(|| refused("unknown token"))?;
    // Exactly, whatever the column's collation.
    if record.selector != token_selector(token) {
        return Err(refused("unknown token"));
    }
    if !laravel::hash::check(verifier, &record.verifier_hash).await {
        return Err(refused("the token's secret doesn't match"));
    }
    if !purpose.redeems(&record.purpose) {
        return Err(refused("made for another purpose"));
    }
    if record.tenant_key != tenant.as_str() {
        return Err(refused("made for another tenant"));
    }
    if record.guard != type_name::<U>() {
        return Err(refused("made for another guard"));
    }
    if let Some(bound) = &record.tenant_identity
        && identity != StoredIdentity::Stored(bound.clone())
    {
        return Err(refused("made for another database of this tenant"));
    }
    check_redirect(&record.redirect_path).map_err(|_| refused("bad redirect path"))?;

    // Once: a conditional update, so of two racing requests exactly one changes the row.
    let now = laravel::now().timestamp();
    let id = record.id;
    let stored_purpose = record.purpose.clone();
    // Built inside the central scope: a query takes its connection when it's built.
    let marked = Box::pin(tenancy::central(async move {
        ImpersonationTokenRecord::query()
            .filter(ImpersonationTokenRecord::id.eq(id))
            .filter(ImpersonationTokenRecord::purpose.eq(stored_purpose))
            .filter(ImpersonationTokenRecord::consumed_at.is_null())
            .filter(ImpersonationTokenRecord::expires_at.gt(now))
            .update()
            .consumed_at(Some(now))
            .await
    }))
    .await?;
    if marked != 1 {
        return Err(refused("expired or already used"));
    }

    let user = find_user(record.user_id.clone())
        .await?
        .ok_or_else(|| refused("the user doesn't exist in this tenant"))?;
    if with_config(|config| config.mode)? == Mode::SingleDatabase
        && !user.belongs_to_current_tenant()
    {
        return Err(refused("the user belongs to another tenant"));
    }
    Ok(Redeemed {
        user,
        record,
        tenant,
        now,
    })
}

/// The impersonation the session records, if it's impersonated.
#[must_use]
pub fn current(session: &Session) -> Option<Impersonated> {
    session.get::<Impersonated>(SESSION_KEY)
}

/// Whether the session is impersonated.
#[must_use]
pub fn is_impersonating(session: &Session) -> bool {
    current(session).is_some()
}

/// End an impersonated session: invalidate it (which signs the user out and gives the session a
/// new ID), then dispatch [`ImpersonationEnded`]. The user's remember token is left alone, so
/// the user stays signed in on their own devices. Returns what the session recorded, or `None`
/// (doing nothing) when it isn't impersonated.
///
/// # Errors
///
/// When the session can't be invalidated, or a listener fails.
pub async fn end(session: &Session) -> laravel::Result<Option<Impersonated>> {
    let Some(impersonation) = current(session) else {
        return Ok(None);
    };
    session.invalidate()?;
    let ended = ImpersonationEnded {
        impersonation: impersonation.clone(),
    };
    Box::pin(tenancy::central(ended.dispatch())).await?;
    Ok(Some(impersonation))
}

/// The lookup half of a well-formed token.
fn token_selector(token: &str) -> &str {
    token.split_once('.').map_or("", |(selector, _)| selector)
}

/// The token's two halves, if it's well formed.
fn parse(token: &str) -> Option<(&str, &str)> {
    let (selector, verifier) = token.split_once('.')?;
    let ok = |part: &str, length| {
        part.len() == length && part.bytes().all(|b| b.is_ascii_alphanumeric())
    };
    (ok(selector, SELECTOR_LENGTH) && ok(verifier, VERIFIER_LENGTH)).then_some((selector, verifier))
}

/// Fail unless `path` is a path on the current host: one leading `/`, then no `/` or `\` right
/// after it, no backslash or control character anywhere, and no scheme.
pub(crate) fn check_redirect(path: &str) -> laravel::Result<()> {
    let bytes = path.as_bytes();
    let valid = bytes.first() == Some(&b'/')
        && !matches!(bytes.get(1), Some(b'/' | b'\\'))
        && !path.chars().any(|c| c == '\\' || c.is_control())
        && path.len() <= 2048
        // `/x:y` is a path, but refuse anything a browser might read as a scheme after decoding.
        && !path.to_ascii_lowercase().contains("%2f%2f")
        && !path.to_ascii_lowercase().starts_with("/%2f")
        && !path.to_ascii_lowercase().starts_with("/%5c");
    if valid {
        Ok(())
    } else {
        Err(TenancyError::InvalidRedirectPath {
            path: path.chars().take(200).collect(),
        }
        .into_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_relative_paths_on_the_tenants_host_are_accepted() {
        for path in ["/", "/dashboard", "/a/b?c=d#e", "/x:y", "/caf%C3%A9"] {
            assert!(check_redirect(path).is_ok(), "{path}");
        }
        for path in [
            "",
            "dashboard",
            "//evil.example",
            "/\\evil.example",
            "\\\\evil.example",
            "https://evil.example",
            "javascript:alert(1)",
            "/%2F%2Fevil.example",
            "/%5Cevil.example",
            "/a\nLocation: x",
            "/a\tb",
            " /dashboard",
        ] {
            assert!(check_redirect(path).is_err(), "{path:?}");
        }
    }

    #[test]
    fn tokens_parse_only_in_their_exact_shape() {
        let good = format!("{}.{}", "a".repeat(24), "B".repeat(48));
        assert!(parse(&good).is_some());
        for bad in [
            String::new(),
            "a".repeat(73),
            format!("{}.{}", "a".repeat(23), "B".repeat(48)),
            format!("{}.{}x", "a".repeat(24), "B".repeat(48)),
            format!("{}.{}", "a".repeat(24), "B".repeat(47) + "-"),
            format!("{}.{}.", "a".repeat(24), "B".repeat(48)),
        ] {
            assert!(parse(&bad).is_none(), "{bad}");
        }
    }
}
