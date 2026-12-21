//! Telling an impersonated or handed-over login from a user's own: [`login_origin`].
//!
//! The framework's `LoggedIn` and `UserAuthenticated` events carry the user and nothing else, so
//! a listener can't see that [`impersonation::consume`](crate::impersonation::consume) or
//! [`handoff::consume`](crate::handoff::consume) signed them in. Both record it first, in a
//! [`MarkedLogin`]: an impersonation in the session, where every later request reads it too, and
//! a handoff in the request, since from the next request on the user is signed in as themselves.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use laravel::context::Context;
use laravel::http::Request;
use laravel::session::Session;
use laravel_workflow::context::Internals as _;

use crate::impersonation::{Impersonated, SESSION_KEY};

/// How the request's user came to be signed in: see [`login_origin`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum LoginOrigin {
    /// By themselves: with a password, a remember-me cookie, or whatever else your application
    /// calls `Auth::login` after. Also the answer when nobody is signed in.
    Direct,
    /// By an [impersonation](crate::impersonation): someone else is using their account.
    Impersonation(Impersonated),
    /// By a [login handoff](crate::handoff), in this request: they signed in on the central
    /// domain and continue here. Their later requests are [`Direct`](Self::Direct).
    Handoff,
    /// The package can't tell: the code isn't running in a request (it's in a job or a command),
    /// the request has no session, or none of the package's middleware has run yet. It learns of
    /// the session from [`InitializeTenancy`](crate::middleware::InitializeTenancy),
    /// [`InitializeTenancyFromOrigin`](crate::middleware::InitializeTenancyFromOrigin),
    /// [`EnsureCentral`](crate::middleware::EnsureCentral) and
    /// [`BindSessionToTenant`](crate::middleware::BindSessionToTenant).
    Unknown,
}

impl LoginOrigin {
    /// Whether the user signed in themselves, as far as the package can tell. `false` for
    /// [`Unknown`](Self::Unknown).
    #[must_use]
    pub const fn is_direct(&self) -> bool {
        matches!(self, Self::Direct)
    }

    /// Whether someone else is using the user's account.
    #[must_use]
    pub const fn is_impersonation(&self) -> bool {
        matches!(self, Self::Impersonation(_))
    }
}

/// How the current request's user came to be signed in. Call it in a listener for the framework's
/// `LoggedIn` or `UserAuthenticated` event, which an impersonation and a login handoff dispatch
/// too:
///
/// ```no_run
/// use laravel::Application;
/// use laravel::auth::events::LoggedIn;
/// use laravel::event::Event;
/// use laravel_rust_tenancy::auth::login_origin;
/// # use laravel::auth::Authenticatable;
/// # #[derive(Clone)] struct User { email: String }
/// # impl Authenticatable for User {
/// #     type Id = i64;
/// #     fn auth_id(&self) -> i64 { 1 }
/// #     fn auth_password(&self) -> Option<&laravel::hash::PasswordHash> { None }
/// #     fn remember_token(&self) -> Option<&str> { None }
/// # }
/// # async fn send_sign_in_email(email: &str) -> laravel::Result<()> { Ok(()) }
///
/// let app = Application::configure().with_events(|events, _| {
///     events.listen(async |event: Event<LoggedIn<User>>| {
///         // Not when support opens the account, or the user arrives from the central domain.
///         if login_origin().is_direct() {
///             send_sign_in_email(&event.user.email).await?;
///         }
///         laravel::Result::<()>::Ok(())
///     });
/// });
/// ```
///
/// Call it in the listener itself. A job the listener queues runs outside the request, where the
/// answer is [`LoginOrigin::Unknown`]. So is the answer on a route with none of the package's
/// middleware: give the central routes that sign users in
/// [`EnsureCentral`](crate::middleware::EnsureCentral).
///
/// The session says who is impersonated until
/// [`impersonation::end`](crate::impersonation::end), so a password login in a session that is
/// still impersonated counts as [`LoginOrigin::Impersonation`].
#[must_use]
pub fn login_origin() -> LoginOrigin {
    let Some(request) = RequestLogin::current() else {
        return LoginOrigin::Unknown;
    };
    let state = request.state();
    let Some(session) = &state.session else {
        // It could be an impersonated one.
        return LoginOrigin::Unknown;
    };
    if session.exists(SESSION_KEY) {
        return session
            .get(SESSION_KEY)
            .map_or(LoginOrigin::Unknown, LoginOrigin::Impersonation);
    }
    if state.handed_over {
        LoginOrigin::Handoff
    } else {
        LoginOrigin::Direct
    }
}

/// What [`login_origin`] reads, kept with the request's context.
#[derive(Default)]
struct RequestLogin(Mutex<State>);

#[derive(Default)]
struct State {
    /// The request's session, which the framework doesn't give to listeners.
    session: Option<Session>,
    /// Whether a handoff signed the user in, in this request.
    handed_over: bool,
}

impl RequestLogin {
    /// The current request's, or `None` outside a request.
    fn current() -> Option<Arc<Self>> {
        let context = Context::current()?;
        context.request()?;
        Some(context.local())
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Let [`login_origin`] read `session` for the rest of the request.
pub(crate) fn remember_session(session: &Session) {
    if let Some(request) = RequestLogin::current() {
        request.state().session = Some(session.clone());
    }
}

/// [`remember_session`], for a middleware whose request may have no session.
pub(crate) fn remember_session_of(request: &Request) {
    if let Some(session) = request.extension::<Session>() {
        remember_session(session);
    }
}

/// A login by an impersonation or a handoff, recorded before it happens so that the events it
/// dispatches can tell.
///
/// Dropped, it takes the record back unless the user was signed in: a login that failed, or was
/// cancelled, leaves the session as it was. Signing in gives the session a new ID, which is how
/// it can tell.
#[must_use = "dropping it before the login takes the record back"]
pub(crate) struct MarkedLogin {
    session: Session,
    id: String,
    mark: Option<serde_json::Value>,
    handed_over: bool,
}

impl MarkedLogin {
    /// Record that `impersonated` is about to be signed in.
    pub(crate) fn impersonation(session: &Session, impersonated: &Impersonated) -> Self {
        let login = Self::begin(session, false);
        session.put(SESSION_KEY, impersonated);
        login
    }

    /// Record that a handoff is about to sign its user in, as themselves: an impersonation the
    /// session recorded no longer applies.
    pub(crate) fn handoff(session: &Session) -> Self {
        let login = Self::begin(session, true);
        session.forget(SESSION_KEY);
        login
    }

    fn begin(session: &Session, handed_over: bool) -> Self {
        remember_session(session);
        Self {
            id: session.id(),
            mark: session.get(SESSION_KEY),
            handed_over: Self::set_handed_over(handed_over),
            session: session.clone(),
        }
    }

    /// Set the request's flag, and return what it was.
    fn set_handed_over(handed_over: bool) -> bool {
        RequestLogin::current()
            .is_some_and(|request| std::mem::replace(&mut request.state().handed_over, handed_over))
    }
}

impl Drop for MarkedLogin {
    fn drop(&mut self) {
        if self.session.id() != self.id {
            return;
        }
        match self.mark.take() {
            Some(mark) => self.session.put(SESSION_KEY, mark),
            None => self.session.forget(SESSION_KEY),
        }
        Self::set_handed_over(self.handed_over);
    }
}
