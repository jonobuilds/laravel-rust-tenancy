# Authentication

## Introduction

Your tenants' users sign in as in any Laravel application: with a password, a "remember me" cookie, a two-factor code, or a personal access token. The package keeps each of these inside its tenant, so what works on `acme.example.com` is refused on `globex.example.com`.

You set up two things. Tenant routes bind their session to the tenant, as [Sessions](./sessions) describes. In single-database mode, where every tenant's users share one table, you also wrap the user provider in `TenantUsers`: see [Keep users inside their tenant](/single-database#keep-users-inside-their-tenant).

This page is about the rest: API routes, two-factor authentication, and confirming a password.

## API routes that use the session {#stateful-api}

A single-page application on the tenant's own domain can call your API with the session it already has. Laravel turns this on with `stateful_api()`:

```rust no_run
// src/app.rs
use laravel::Application;
use laravel_rust_tenancy::middleware::{BindSessionToTenant, InitializeTenancy};
use laravel_rust_tenancy::resolvers::SubdomainResolver;
# use laravel_rust_tenancy::{TenantKey, resolvers::find_with};
# #[derive(Clone, serde::Serialize)] struct Team { slug: String }
# impl laravel_rust_tenancy::Tenant for Team { fn tenant_key(&self) -> String { self.slug.clone() } }
# macro_rules! Teams { () => { find_with(|_key: TenantKey| async { Ok(None::<Team>) }) } }
# async fn projects() -> &'static str { "" }

let app = Application::configure()
    .with_middleware(|middleware, _config| {
        middleware.stateful_api();
    })
    .with_routing(|routing, _config| {
        routing.api(|route| {
            route
                .middleware(InitializeTenancy::new(SubdomainResolver::new(), Teams!()))
                .middleware(BindSessionToTenant)
                .group(|route| {
                    route.get("/projects", projects);
                });
        });
    })
    .create();
```

::: danger Every API route needs `BindSessionToTenant` once `stateful_api()` is on.
Without it, a session cookie from `acme` is accepted by `globex`'s API, and can sign in as the `globex` user with the same ID. The application refuses to boot while an `api` route lacks it, central ones included (`UnboundStatefulApi`, which names the routes).
:::

A request without a session passes through `BindSessionToTenant`, so mobile apps and other clients with a bearer token can call the same routes. A session from another tenant gets a `403`.

If your API routes refuse other tenants' sessions in some other way, set [`allow_unbound_stateful_api`](/reference/configuration#sessions).

### Tenants on one host {#stateful-api-on-one-host}

If you use [`ScopeSessionCookies`](./sessions#a-session-cookie-per-tenant), move it from the `web` group to the global middleware. `stateful_api()` reads the cookies before anything in the `api` group runs:

```rust no_run
# use laravel::Application;
# use laravel_rust_tenancy::middleware::ScopeSessionCookies;
# use laravel_rust_tenancy::resolvers::PathResolver;
# use laravel_rust_tenancy::{TenantKey, resolvers::find_with};
# #[derive(Clone, serde::Serialize)] struct Team { slug: String }
# impl laravel_rust_tenancy::Tenant for Team { fn tenant_key(&self) -> String { self.slug.clone() } }
# macro_rules! Teams { () => { find_with(|_key: TenantKey| async { Ok(None::<Team>) }) } }
# let app = Application::configure()
.with_middleware(|middleware, _config| {
    middleware.stateful_api();
    middleware.prepend(ScopeSessionCookies::new(PathResolver, Teams!()));
})
# .create();
```

Left in the `web` group, it does no harm, but the API doesn't see the tenant's session and treats the browser as a guest.

## Personal access tokens {#personal-access-tokens}

In database-per-tenant mode, create the tokens table in a [tenant migration](/database/migrations#writing-a-tenant-migration), after the `users` table, which it refers to:

```rust no_run
// database/tenant_migrations/2026_12_27_000001_create_personal_access_tokens_table.rs
laravel::auth::tokens_table!();
```

Each tenant's tokens are then in its own database. A token from `acme` is refused by `globex`, even when the token and its user have the same IDs there.

In single-database mode, use a central migration, and wrap the user provider in `TenantUsers`, which refuses a token whose user belongs to another tenant.

### Pruning expired tokens {#pruning-tokens}

Laravel's `auth:prune-tokens` prunes the central database only. In database-per-tenant mode, run it for every tenant, such as once a day:

```bash
cargo run -- tenants:run auth:prune-tokens
cargo run -- tenants:run auth:prune-tokens --tenant=acme -- --hours=48
```

You don't register it with `TenantCommands`. In single-database mode one table holds every tenant's tokens, so this command is refused there: run Laravel's own `auth:prune-tokens` once.

## Two-factor authentication {#two-factor}

Two-factor authentication works as Laravel documents it, in both modes. Add its columns to the users table, in a tenant migration if that's where your users are.

- **A challenge stays on its tenant.** After the password, the session waits for a code. That session can't be finished on another tenant, where the same user ID is somebody else.
- **Attempts are counted per tenant**, in your default [cache store](./cache#throttling-logins). Wrong codes for user 1 of `acme` don't lock out user 1 of `globex`.
- **Impersonation asks for no code.** Your support staff don't have the user's phone. See [What an impersonator can't do](./impersonation#password-and-two-factor).
- **A login handoff asks for the code**, unless you say the user already gave one. See [Users with two-factor authentication](./login-handoff#two-factor).

## Confirming a password {#confirming-a-password}

`RequirePassword` asks for the password again before a sensitive page. A confirmation counts on the tenant it was given on, and never in an impersonated session.

Put the pages where users turn two-factor authentication on or off, or see their recovery codes, behind it. That also keeps an impersonator out of them.

### Signing out other devices {#other-devices}

`auth.logout_other_devices(..)` changes the user's own row, in their own tenant. With Laravel's `cookie` and `redis` session drivers it signs out nobody else.

::: warning With the `database` and `memory` session drivers, it reaches other tenants' users.
In database-per-tenant mode, these drivers delete sessions by user ID, from one table for all tenants. When user 1 of `acme` signs out their other devices, changes their password, or turns two-factor authentication on or off, user 1 of every other tenant has to sign in again. Nobody sees another tenant's data. Use the `cookie` or `redis` driver, or give users IDs that are unique across tenants, such as UUIDs.
:::

## Copying a tenant {#copying-a-tenant}

A database made from another tenant's, such as a demo account copied from a template, has the same users, passwords and tokens. Laravel can't tell the two apart, so a remember-me cookie or personal access token from the original also works on the copy.

Clear them in the copy before you open it:

```sql
UPDATE users SET remember_token = NULL;
DELETE FROM personal_access_tokens;
```

If the copy has [AI conversations](./ai#files-embeddings-and-search), delete those too: their messages name the original tenant's files.

## Under the hood

### Why a session could cross tenants {#why-a-session-could-cross}

Laravel stores the user's ID in the session with a fingerprint of their password hash and two-factor secret, and compares it on each request. So an unbound session from `acme` is usually a guest on `globex`, where user 1 has another password. But users without a password, who sign in with a social account or a link, all have the same fingerprint, and so do the users of a copied database. For them, only the binding tells the tenants apart. `tests/api_auth.rs` and `tests/two_factor.rs` test each of these cases with and without it.

### How the boot check works {#the-boot-check}

`stateful_api()` puts a middleware on every route in the `api` group. When the application boots, the package looks through the route table for routes that have it and lack `BindSessionToTenant`. It runs in both modes, and skips the framework's own `404` route.

`BindSessionToTenant` drops the session and remember-me cookies from a request that reaches it without a session. If `StartSession` runs after it by mistake, the handler sees a guest and the request fails with `SessionStartedAfterBinding`. The boot check doesn't look at the order, so put the binding after whatever starts the session.
