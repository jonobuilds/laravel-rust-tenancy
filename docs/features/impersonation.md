# Impersonation

## Introduction

Support staff sometimes need to see what a customer sees. Impersonation lets central code, such as your admin panel, sign an operator in to a tenant as one of its users, through a **one-time link**.

Central code creates a short-lived token for a tenant and a user. The operator's browser opens the link on the tenant's own host, `acme.example.com`, which spends the token once, signs the user in, marks the session as impersonated, and redirects to the page you chose, so the token doesn't stay in the address bar.

It works in both modes and on every driver.

## Setting up {#setting-up}

Register the central table's migration, and run `migrate`:

```rust no_run
use laravel::Application;
use laravel_rust_tenancy::impersonation;

let app = Application::configure()
    .with_migrations(impersonation::migrations())
    .create();
```

```bash
cargo run -- migrate
```

Then add a consume route to the **tenant** routes, inside the `web` group, after `InitializeTenancy` and `BindSessionToTenant` (and `EnsureUserBelongsToTenant` in single-database mode). The handler calls `impersonation::consume` with a function that loads the user by ID **from the current tenant**:

```rust no_run
use laravel::auth::{Authenticatable, RememberToken};
use laravel::hash::PasswordHash;
use laravel::http::{Redirect, Request};
use laravel::model::model;
use laravel::routing::{Params, Router};
use laravel_rust_tenancy::auth::TenantUser;
use laravel_rust_tenancy::impersonation;
use laravel_rust_tenancy::models::TenantModel as _;

#[model(hooks)]
#[derive(Authenticatable)]
pub struct User {
    pub id: i64,
    pub tenant_id: String,
    pub email: String,
    #[serde(skip)]
    pub password: PasswordHash,
    #[serde(skip)]
    pub remember_token: Option<RememberToken>,
}

laravel_rust_tenancy::belongs_to_tenant!(User, tenant_id);

impl TenantUser for User {
    fn user_tenant_key(&self) -> Option<&str> {
        Some(&self.tenant_id)
    }
}

/// `GET /impersonate/{token}` on the tenant's host.
pub async fn consume(Params(token): Params<String>, request: Request) -> laravel::Result<Redirect> {
    impersonation::consume::<User, _, _>(request, &token, |id| async move {
        let Ok(id) = id.parse::<i64>() else {
            return Ok(None);
        };
        // `for_tenant` keeps the lookup to this tenant's users in single-database mode.
        User::for_tenant()?.filter(User::id.eq(id)).first().await
    })
    .await
}

fn tenant_routes(route: &mut Router) {
    route.get("/impersonate/{token}", consume);
}
```

The user type implements `TenantUser`. In database-per-tenant mode its key isn't read, since each tenant's users are in its own database, but single-database mode checks it.

## Starting an impersonation {#starting-an-impersonation}

::: danger The package doesn't check who may impersonate whom.
`Impersonation::create` makes a token for whatever tenant and user it's given, and the session it opens can do anything the user can. Before calling it, check that the operator may impersonate, and may impersonate that user of that tenant.
:::

From central code, such as an admin panel's handler:

```rust no_run
use std::time::Duration;

use laravel::auth::Authenticatable;
use laravel_rust_tenancy::Tenant;
use laravel_rust_tenancy::impersonation::Impersonation;

/// `User` is the tenant's user type, as above.
async fn open_account<User: Authenticatable>(
    team: &impl Tenant,
    user_id: i64,
    operator: &str,
) -> laravel::Result<String> {
    let token = Impersonation::new::<User>(team, user_id)
        .started_by(operator)
        .redirect_to("/dashboard")?
        .lifetime(Duration::from_secs(60))
        .create()
        .await?;
    // Send the operator's browser to the tenant's consume route.
    Ok(format!("/impersonate/{}", token.secret()))
}
```

- `new::<U>` names the **guard**: the session guard of user type `U`. The framework registers one session guard per user type, and a token made for one type is refused by a consume route for another.
- `started_by` is required: who started it. It's stored on the token and in the session.
- `redirect_to` accepts only a path on the tenant's host: it must start with exactly one `/`, with no scheme, host, backslash or control character. `//evil.example`, `/\evil.example` and `https://…` are refused with `InvalidRedirectPath` (`422`). It's checked again when the token is consumed.
- `lifetime` defaults to 60 seconds and is capped at 15 minutes.
- `token.secret()` is the only copy of the token. Don't log or store it. The consume URL carries it, so it appears in access logs until it's spent.

Build the tenant's URL with the [tenant URL helpers](/features/tenant-urls), signed if you like: the consume route works behind `ValidateTenantSignature` unchanged.

If the tenant [stores its database identity](/database/database-identity), the token is bound to it: a token made before the tenant was provisioned again under its key is refused.

### Who can create a token {#the-tenant-scope-refusal-catches-mistakes-not-deliberate-code}

`create` is refused inside any tenant scope, with `ImpersonationInTenantScope`, so tenant code can't mint a link into another tenant by mistake. That refusal catches mistakes, not deliberate code.

Code running in a tenant scope can still create a token by leaving the scope first: `tenancy::central(async { Impersonation::new::<User>(..).create().await }).await` runs centrally and succeeds, for any tenant and user it names. That's by design, and it can't be otherwise: the application's code, tenant routes and jobs included, runs in one process with the central connection, so nothing in the package can stop code that sets out to call `tenancy::central`.

The refusal is there for the helper written for an admin panel and later called from a tenant route. It isn't a boundary between tenants. Treat every call site that reaches `Impersonation::create`, through `tenancy::central` or not, as privileged code: authorise the operator there, and don't let tenant input choose the tenant or user unchecked.

## Showing and ending an impersonation {#the-impersonated-session}

```rust no_run
use laravel::session::Session;
use laravel_rust_tenancy::impersonation;

async fn banner(session: Session) -> String {
    match impersonation::current(&session) {
        Some(by) => format!("You are impersonating this user ({})", by.started_by),
        None => String::new(),
    }
}

async fn stop(session: Session) -> laravel::Result<&'static str> {
    impersonation::end(&session).await?;
    Ok("signed out")
}
```

On success, `consume` signs the user in with `Auth::<U>::login`, which gives the session a new ID; no remember-me cookie is set. The session records an `Impersonated` value (tenant, user ID, who started it, when) under `impersonation::SESSION_KEY`, which `impersonation::current` returns.

- `impersonation::is_impersonating(&session)` says whether the session is impersonated. Check it before sensitive actions you want to keep from an impersonator, such as changing the user's password or email.
- `impersonation::end(&session)` invalidates the session, signing the user out, and dispatches `ImpersonationEnded`.

::: warning
Don't end an impersonation with `Auth::logout`, such as by leaving your usual "Log out" button on the page. It gives the user a new remember token, which signs them out of their own devices, and it doesn't dispatch `ImpersonationEnded`. In a logout route that impersonated sessions can reach, check first:

```rust no_run
# use laravel::auth::{Auth, Authenticatable};
# use laravel::http::Redirect;
# use laravel::session::Session;
# use laravel_rust_tenancy::impersonation;
async fn log_out<U: Authenticatable>(auth: Auth<U>, session: Session) -> laravel::Result<Redirect> {
    if impersonation::is_impersonating(&session) {
        impersonation::end(&session).await?;
    } else {
        auth.logout().await?;
    }
    Ok(Redirect::to("/"))
}
```
:::

### What an impersonator can't do {#password-and-two-factor}

Signing in asks for no two-factor code, even if the user has two-factor authentication turned on: your support staff don't have the user's device, and the link has already been authorised centrally.

In return, the session never counts as having confirmed the user's password. Laravel's `RequirePassword` sends the impersonator to the confirmation page (or answers `423` to a client that expects JSON), whatever that browser confirmed before. So put what they mustn't reach behind it: the two-factor settings, the recovery codes, and changing the password or email. If they enter the user's password there, they do get through.

The session stays bound to its tenant by `BindSessionToTenant`, and in single-database mode `EnsureUserBelongsToTenant` keeps checking the user, as for any login.

## Sign-in emails and last-login times {#login-events}

An impersonation signs the user in through Laravel, so Laravel dispatches its `LoggedIn` and `UserAuthenticated` events, exactly as when users sign in themselves. A listener that emails "New sign-in to your account", or records when the user was last here, would run for your support staff too. The events carry only the user, so ask `login_origin` how they signed in:

```rust no_run
use laravel::Application;
use laravel::auth::events::{LoggedIn, UserAuthenticated};
use laravel::event::Event;
use laravel_rust_tenancy::auth::{LoginOrigin, login_origin};
# use laravel::auth::Authenticatable;
# use laravel::hash::PasswordHash;
# #[derive(Clone)] pub struct User { id: i64, email: String }
# impl Authenticatable for User {
#     type Id = i64;
#     fn auth_id(&self) -> i64 { self.id }
#     fn auth_password(&self) -> Option<&PasswordHash> { None }
#     fn remember_token(&self) -> Option<&str> { None }
# }
# async fn send_sign_in_email(email: &str) -> laravel::Result<()> { Ok(()) }
# async fn record_last_login(user: i64) -> laravel::Result<()> { Ok(()) }
# async fn record_last_seen(user: i64) -> laravel::Result<()> { Ok(()) }

let app = Application::configure()
    .with_events(|events, _config| {
        events.listen(async |event: Event<LoggedIn<User>>| {
            match login_origin() {
                // The user, with a password or a remember-me cookie.
                LoginOrigin::Direct => {
                    record_last_login(event.user.id).await?;
                    send_sign_in_email(&event.user.email).await
                }
                // The user again, coming from the central domain, where they signed in.
                LoginOrigin::Handoff => record_last_login(event.user.id).await,
                // Somebody else.
                _ => Ok(()),
            }
        });

        // On every request that loads the user.
        events.listen(async |event: Event<UserAuthenticated<User>>| {
            if matches!(login_origin(), LoginOrigin::Direct | LoginOrigin::Handoff) {
                record_last_seen(event.user.id).await?;
            }
            laravel::Result::<()>::Ok(())
        });
    })
    .create();
```

| `login_origin()` | When |
| --- | --- |
| `Direct` | The user signed in themselves, or nobody is signed in. |
| `Impersonation(by)` | The session is impersonated: during the sign-in, and on every request until `impersonation::end`. `by` is the `Impersonated` value. |
| `Handoff` | A [login handoff](./login-handoff) signed the user in during this request. Their later requests are `Direct`. |
| `Unknown` | The code isn't in a request, the request has no session, or none of the package's middleware has run yet. |

Treat `Unknown` as an impersonation, as this example does: it can be one.

- **In a job**, it's always `Unknown`, since a job runs outside the request. Call `login_origin` in the listener, and pass the job what it needs to know.
- **On a central route**, add `EnsureCentral` where users sign in. Without it, their own logins are `Unknown`, and they get no email.
- **In a middleware before `InitializeTenancy`**, loading the user dispatches `UserAuthenticated` too early to tell. Put such a middleware after it.

The session decides, not the credentials. If someone signs in with a password in a session that's still impersonated, that sign-in counts as part of the impersonation. End the impersonation before you show a login form.

## Keeping an audit trail {#events}

`ImpersonationStarted` is dispatched when a token is consumed, before the user is signed in: a listener that fails, such as an audit log that can't be written, stops the sign-in. `ImpersonationEnded` is dispatched by `end`. Both carry the `Impersonated` value.

Both are dispatched **centrally**, so a listener writing an audit row writes it to the central database. A listener that needs the tenant's own database enters its scope with `lifecycle::as_tenant`: see [Lifecycle events](./lifecycle-events).

## When a link is refused {#what-consume-refuses}

Every refusal is `ImpersonationRefused` (`403`), with nothing more in the response. The reason is logged at `info` level under `laravel_rust_tenancy`. `consume` refuses, in order:

1. A request on a central domain, or with no tenant in scope.
2. A malformed or unknown token, or one whose secret doesn't match the stored hash.
3. A token made for another purpose (a [login handoff](./login-handoff)), another tenant, another guard, or another database of this tenant.
4. An expired token, or one already used. Of two requests racing with the same token, exactly one gets through.
5. A user the loader doesn't find with the stored ID in this tenant, or, in single-database mode, a user who belongs to another tenant.
6. A sign-in an `ImpersonationStarted` listener fails.

A tampered token doesn't spend the real one: the secret is checked before the token is marked used. Requests for a tenant that isn't ready, such as one deprovisioned since, never reach the route: `InitializeTenancy` answers `503`.

## Under the hood

### The central table {#the-central-table}

`tenant_impersonation_tokens` keeps, per token: a random lookup half (`selector`), a **bcrypt hash** of the secret half, the tenant key (and database identity, if tracked), the user ID, the guard, the redirect path, who started it, its purpose, when it expires and when it was used. Only the hash of the secret is stored, so the table alone can't produce a working link. The `purpose` column separates impersonation tokens from [login handoff](./login-handoff) tokens; an application that created the table before that column existed gets it from `migrate`.

Used and expired rows are harmless. Delete old ones on a schedule if you like.

### Spending a token once

A token is marked used by one conditional `UPDATE … WHERE consumed_at IS NULL AND expires_at > now`, so of two requests racing with the same token, exactly one updates the row and gets through. The token is accepted only on its tenant's own host, never on a central domain.
