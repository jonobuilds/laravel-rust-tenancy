
A user who signs in on the central domain, `example.com`, isn't signed in on their tenant's domain, `acme.example.com` or `acme.com`: browsers don't send one host's cookies to another. A **login handoff** carries the sign-in across with a one-time link. It uses the same tokens as [impersonation](./impersonation), and the same checks, but the user is signed in **as themselves**: the session isn't marked impersonated.

::: danger Experimental
Login handoff is experimental. It signs a user in on a tenant's domain from a token made on the central domain, and has not had an independent review. Its API may change in a later beta.
:::

It works in both modes and on every driver.

::: warning The application decides who is handed off
**The package performs no authorisation.** `Handoff::create` makes a token for whatever tenant and user it's given. Before calling it, the central application must have signed the user in and checked that they are the user it names in that tenant. Never take the user ID or the tenant from the request. As with impersonation, `create` is refused inside a tenant scope (`ImpersonationInTenantScope`), which catches mistakes but isn't a boundary: see [the tenant-scope refusal](./impersonation#the-tenant-scope-refusal-catches-mistakes-not-deliberate-code).
:::

## Setting up

Handoff tokens live in impersonation's central table, which gains a `purpose` column. Register its migration and run `migrate`, even if you already had it:

```rust no_run
use laravel::Application;
use laravel_rust_tenancy::impersonation;

let app = Application::configure()
    .with_migrations(impersonation::migrations())
    .create();
```

Add a route among the **tenant** routes, in the `web` group, after `InitializeTenancy` and `BindSessionToTenant` (and `EnsureUserBelongsToTenant` in single-database mode). Its handler calls `handoff::consume` with a function that loads the user by ID from the current tenant, as impersonation's does:

```rust no_run
use laravel::http::{Redirect, Request};
use laravel::routing::Params;
use laravel_rust_tenancy::handoff;
use laravel_rust_tenancy::models::TenantModel as _;

// `User` is the tenant's user type, as on the impersonation page.

/// `GET /handoff/{token}` on the tenant's host.
pub async fn arrive(Params(token): Params<String>, request: Request) -> laravel::Result<Redirect> {
    handoff::consume::<User, _, _>(request, &token, |id| async move {
        let Ok(id) = id.parse::<i64>() else {
            return Ok(None);
        };
        User::for_tenant()?.filter(User::id.eq(id)).first().await
    })
    .await
}
```

## Handing a user over

From central code, once the user is signed in centrally and has chosen a tenant they belong to:

```rust no_run
use laravel::http::Redirect;
use laravel_rust_tenancy::handoff::Handoff;
use laravel_rust_tenancy::{Tenant, urls};

async fn go_to<User: Authenticatable>(team: &impl Tenant, tenant_user_id: i64) -> laravel::Result<Redirect> {
    let token = Handoff::new::<User>(team, tenant_user_id)
        .redirect_to("/dashboard")?
        .create()
        .await?;
    Ok(Redirect::to(urls::to(team, &format!("/handoff/{}", token.secret()))?))
}
```

`redirect_to`, `lifetime` (60 seconds by default, at most 15 minutes) and the token's secret work as they do for [impersonation](./impersonation#starting-an-impersonation). A handoff is followed at once, so keep the lifetime short. The token records `handoff` as who started it.

## What `consume` refuses

Every refusal is `ImpersonationRefused` (`403`), and the reason is logged at `info` level under `laravel_rust_tenancy`. `handoff::consume` refuses exactly what [`impersonation::consume` refuses](./impersonation#what-consume-refuses): a central domain or no tenant in scope; a malformed, unknown or tampered token; a token for another tenant, guard or database of this tenant; an expired or used token (of two racing requests, one gets through); and a user the loader doesn't find in this tenant.

**A token is redeemed only for its purpose.** `handoff::consume` refuses an impersonation token, and `impersonation::consume` refuses a handoff token, so a handoff link can't open an impersonated session and an impersonation link can't sign in without the impersonation mark. The purpose is checked before the token is marked used, so a token presented at the wrong route still works at the right one.

Tokens made before the `purpose` column existed are impersonation tokens.

## The signed-in session

On success the user is signed in with `Auth::<U>::login`, which gives the session a new ID, and no remember-me cookie is set. Any impersonation the session recorded is removed, since the user is now signed in as themselves. `HandoffCompleted` (tenant, user ID, when) is dispatched centrally before the sign-in, and a listener that fails stops it.
