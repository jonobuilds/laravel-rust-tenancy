# Login handoff

## Introduction

A user who signs in on the central domain, `example.com`, isn't signed in on their tenant's domain, `acme.example.com` or `acme.com`: browsers don't send one host's cookies to another. A **login handoff** carries the sign-in across with a one-time link.

It uses the same tokens and the same checks as [impersonation](./impersonation), but the user is signed in **as themselves**: the session isn't marked impersonated. It works in both modes and on every driver.

## Setting up {#setting-up}

Handoff tokens live in impersonation's central table. Register its migration and run `migrate`, even if you already had it:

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

Then add a route among the **tenant** routes, in the `web` group, after `InitializeTenancy` and `BindSessionToTenant` (and `EnsureUserBelongsToTenant` in single-database mode). Its handler calls `handoff::consume` with a function that loads the user by ID from the current tenant, as impersonation's does:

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

## Handing a user over {#handing-a-user-over}

::: danger The package doesn't check who is handed off.
`Handoff::create` makes a token for whatever tenant and user it's given, and the link signs that user in. Sign the user in centrally first, check they are the user it names in that tenant, and never take the user ID or the tenant from the request.
:::

From central code, once the user is signed in centrally and has chosen a tenant they belong to:

```rust no_run
use laravel::auth::Authenticatable;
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

::: warning Whoever opens the link is signed in as that user.
Someone can send the link to their own account to another person, who then works in it without noticing. Redirect to the link at once, as above, and never show it or send it by email. Show who is signed in on the tenant's pages.
:::

As with impersonation, `create` is refused inside a tenant scope (`ImpersonationInTenantScope`). That catches mistakes but isn't a boundary: see [who can create a token](./impersonation#the-tenant-scope-refusal-catches-mistakes-not-deliberate-code).

## After the handoff {#the-signed-in-session}

On success the user is signed in with `Auth::<U>::login`, which gives the session a new ID, and no remember-me cookie is set. Any impersonation the session recorded is removed, since the user is now signed in as themselves.

`HandoffCompleted` (tenant, user ID, when) is dispatched centrally before the sign-in, and a listener that fails stops it.

Laravel's own `LoggedIn` and `UserAuthenticated` events are dispatched too, since the user really does sign in to the tenant. If your central login already sent a "new sign-in" email, a listener can skip the second one: during a handoff, `login_origin()` is `LoginOrigin::Handoff`. See [Sign-in emails and last-login times](./impersonation#login-events).

## Users with two-factor authentication {#two-factor}

A user who has two-factor authentication turned on in the tenant isn't signed in at once. As after a password, Laravel sends them to your challenge page (or answers `{"two_factor": true}` to a client that expects JSON), and signs them in when they enter a code. Otherwise a central login with only a password would get around it. End the challenge with `Redirect::intended`, as Laravel's guide does, and they arrive at the path the token named.

If your central application already asked for a code, say so, and they aren't asked twice:

```rust no_run
use laravel::auth::Authenticatable;
use laravel_rust_tenancy::Tenant;
use laravel_rust_tenancy::handoff::Handoff;

async fn after_the_central_code<User: Authenticatable>(team: &impl Tenant, tenant_user_id: i64) -> laravel::Result<String> {
    let token = Handoff::new::<User>(team, tenant_user_id)
        .two_factor_confirmed()
        .create()
        .await?;
    Ok(token.secret().to_owned())
}
```

::: warning Call `two_factor_confirmed` only after a code was entered in this session.
It turns off the tenant user's second factor for this sign-in. A central login by password, or by a "remember me" cookie, isn't enough.
:::

`HandoffCompleted` is dispatched when the link is used, before the code is entered, so it doesn't mean that the user got in. When they enter the code, `LoggedIn` is dispatched in a request of its own, where `login_origin()` is `Direct`.

## When a link is refused {#what-consume-refuses}

Every refusal is `ImpersonationRefused` (`403`), and the reason is logged at `info` level under `laravel_rust_tenancy`. `handoff::consume` refuses exactly what [`impersonation::consume` refuses](./impersonation#what-consume-refuses): a central domain or no tenant in scope; a malformed, unknown or tampered token; a token for another tenant, guard or database of this tenant; an expired or used token (of two racing requests, one gets through); and a user the loader doesn't find in this tenant.

**A token is redeemed only for its purpose.** `handoff::consume` refuses an impersonation token, and `impersonation::consume` refuses a handoff token. So a handoff link can't open an impersonated session, and an impersonation link can't sign in without the impersonation mark.

## Under the hood

The purpose (`handoff`, or `handoff_2fa` after `two_factor_confirmed`) is stored in the `purpose` column of `tenant_impersonation_tokens`, and checked before the token is marked used, so a token presented at the wrong route still works at the right one. Tokens made before the `purpose` column existed are impersonation tokens.

Each handoff adds a row to that table, and the package never deletes one, as impersonations may be your audit trail. A token works for 15 minutes at most, so a scheduled task may delete older handoffs: the rows whose `started_by` is `handoff` and whose `expires_at` has passed.
