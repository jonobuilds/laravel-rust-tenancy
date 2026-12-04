# Impersonation

Support staff sometimes need to see what a customer sees. Impersonation lets central code sign in to a tenant as one of its users, through a **one-time link**:

1. Central code creates a token for a tenant, a user, and the session guard of that user type, with a redirect path and a short lifetime (60 seconds by default). Only a **hash** of the token is stored, in a central table.
2. The operator's browser opens the tenant's consume route with the token. It's consumed **once**, atomically, only on **that tenant's own host**, never on a central domain.
3. The route signs the user in through the framework's session guard, marks the session as **impersonated** with who started it, and **redirects** to the stored path, so the token doesn't stay in the address bar.

It works in both modes and on every driver.

::: warning The application decides who may impersonate whom
**The package performs no authorisation.** `Impersonation::create` makes a token for whatever tenant and user it's given. Before calling it, the application must check that the operator is allowed to impersonate, and allowed to impersonate that user of that tenant. The package's only guard is where it runs: `create` is refused inside any tenant scope (`ImpersonationInTenantScope`), so tenant code can't mint a link into another tenant by mistake; central code that takes the tenant or user from input must check them itself. An impersonated session can do anything the user can, including changing their password or email: check `impersonation::is_impersonating` before sensitive actions you want to keep from it. The consume URL carries the token, so it appears in access logs until it's spent.
:::

## Setting up

Register the central table's migration, and run `migrate` (again after upgrading from 0.1.0-beta.10 or earlier, for the `purpose` column):

```rust no_run
use laravel::Application;
use laravel_rust_tenancy::impersonation;

let app = Application::configure()
    .with_migrations(impersonation::migrations())
    .create();
```

Add a consume route to the **tenant** routes, inside the `web` group, after `InitializeTenancy` and `BindSessionToTenant` (and `EnsureUserBelongsToTenant` in single-database mode). The handler calls `impersonation::consume` with a function that loads the user by ID **from the current tenant**:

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

The user type implements `TenantUser`. In database-per-tenant mode its key isn't read (each tenant's users are in its own database), but single-database mode checks it.

## Starting an impersonation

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

- `new::<U>` names the **guard**: the session guard of user type `U`. The framework registers one session guard per user type; a token made for one type is refused by a consume route for another.
- `started_by` is required: who started it. It's stored on the token and in the session.
- `redirect_to` accepts only a path on the tenant's host: it must start with exactly one `/`, with no scheme, host, backslash or control character. `//evil.example`, `/\evil.example` and `https://…` are refused with `InvalidRedirectPath` (`422`). It's checked again when the token is consumed.
- `lifetime` defaults to 60 seconds and is capped at 15 minutes.
- `token.secret()` is the only copy of the token. Don't log or store it. Build the tenant's URL with the [tenant URL helpers](/features/tenant-urls), signed if you like: the consume route works behind `ValidateTenantSignature` unchanged.

If the tenant [stores its database identity](/database/database-identity), the token is bound to it: a token made before the tenant was provisioned again under its key is refused.

### The tenant-scope refusal catches mistakes, not deliberate code

`create` is refused in a tenant scope, but **code running in a tenant scope can still create a token** by leaving the scope first: `tenancy::central(async { Impersonation::new::<User>(..).create().await }).await` runs centrally and succeeds, for any tenant and user it names. That's by design, and it can't be otherwise: the application's code, tenant routes and jobs included, runs in one process with the central connection, so nothing in the package can stop code that sets out to call `tenancy::central`.

The refusal exists to catch the mistake of minting a link from tenant-scoped code without meaning to, such as a helper written for an admin panel and later called from a tenant route. It isn't a boundary between tenants. Treat every call site that reaches `Impersonation::create`, through `tenancy::central` or not, as privileged code: authorise the operator there, and don't let tenant input choose the tenant or user unchecked.

## What `consume` refuses

Every refusal is `ImpersonationRefused` (`403`), with nothing more in the response; the reason is logged at `info` level under `laravel_rust_tenancy`. In order:

1. The request's host is a central domain, or no tenant is in scope.
2. The token is malformed, unknown, or its secret doesn't match the stored hash.
3. It was made for another purpose (a [login handoff](./login-handoff)), another tenant, another guard, or another database of this tenant.
4. It has expired, or was already used. It's marked used by one conditional `UPDATE … WHERE consumed_at IS NULL AND expires_at > now`, so of two requests racing with the same token, exactly one gets through.
5. The loader finds no user with the stored ID in this tenant, or, in single-database mode, the user belongs to another tenant.
6. An `ImpersonationStarted` listener fails.

A tampered token doesn't spend the real one: the secret is checked before the token is marked used. Requests for a tenant that isn't ready, such as one deprovisioned since, never reach the route: `InitializeTenancy` answers `503`.

## The impersonated session

On success the user is signed in with `Auth::<U>::login`, which gives the session a new ID; no remember-me cookie is set. The session records an `Impersonated` value (tenant, user ID, who started it, when) under `impersonation::SESSION_KEY`.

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

- `impersonation::is_impersonating(&session)` says whether it is.
- `impersonation::end(&session)` invalidates the session (signing the user out) and dispatches `ImpersonationEnded`. It doesn't call `Auth::logout`, which would rotate the user's remember token and sign them out of their own devices.

The session stays bound to its tenant by `BindSessionToTenant`, and in single-database mode `EnsureUserBelongsToTenant` keeps checking the user, as for any login.

## Events

`ImpersonationStarted` is dispatched when a token is consumed, before the user is signed in: a listener that fails (an audit log that can't be written, say) stops the sign-in. `ImpersonationEnded` is dispatched by `end`. Both carry the `Impersonated` value, and are dispatched **centrally**, so a listener writing an audit row writes it to the central database. A listener that needs the tenant's own database enters its scope with `lifecycle::as_tenant`: see [Lifecycle events](./lifecycle-events).

## The central table

`tenant_impersonation_tokens` keeps, per token: a random lookup half (`selector`), a **bcrypt hash** of the secret half, the tenant key (and database identity, if tracked), the user ID, the guard, the redirect path, who started it, when it expires and when it was used. Used and expired rows are harmless; delete old ones on a schedule if you like.
