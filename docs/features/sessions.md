# Sessions {#sessions-bind-them-to-the-tenant}

## Introduction

Sessions work as they do in any Laravel Rust application: the `web` group starts them, and your handlers read and write them. The package adds two pieces. `BindSessionToTenant` ties each session to the tenant it started on, and `ScopeSessionCookies` gives each tenant its own session cookie when tenants share a host.

The binding matters because Laravel's session middleware runs before `InitializeTenancy`, and one session store (or, with the default `cookie` driver, one `APP_KEY`) serves every tenant. Without it, a session cookie from `acme` is accepted on `globex`'s host, and in database-per-tenant mode it can sign in as the user with the same ID in `globex`'s database.

An application whose routes keep no session, like the [example app](https://github.com/jonobuilds/laravel-rust-tenancy/tree/main/examples/saas), doesn't need `BindSessionToTenant`, but every route in the `web` group does. So does every `api` route once you turn on Laravel's `stateful_api()`: see [API routes that use the session](./authentication#stateful-api).

## Binding sessions to the tenant {#binding-sessions-to-the-tenant}

Add `BindSessionToTenant` to every route group in the `web` group, central routes included, after `InitializeTenancy` or `EnsureCentral`:

```rust
// src/app.rs
use laravel_rust_tenancy::middleware::{BindSessionToTenant, EnsureCentral, InitializeTenancy};
use laravel_rust_tenancy::resolvers::SubdomainResolver;

use crate::tenants::Teams;

// In Application::configure():
.with_routing(|routing, _config| {
    routing.web(|route| {
        route
            .middleware(EnsureCentral)
            .middleware(BindSessionToTenant)
            .group(|route| {
                route.get("/", landing);
            });

        route
            .middleware(InitializeTenancy::new(SubdomainResolver::new(), Teams))
            .middleware(BindSessionToTenant)
            .group(|route| {
                route.get("/projects", projects);
            });
    });
})
```

On a session's first request, the middleware records the tenant in the session, or that it's central. On every later request it compares. When they differ, it invalidates the session (clearing its data and giving it a new ID) and responds `403`.

This `403` is the package's own, not a CSRF failure, and never carries the `X-CSRF-Error` header. Since Laravel Rust 0.3, a CSRF token mismatch is also `403`, marked `X-CSRF-Error: token-mismatch`, so a client that refreshes its token on a mismatch must check that header, not only the status. A `403` without it, after a session was bound to another tenant, won't go away on retry.

Order matters. The middleware needs the session and the tenant, so it goes after the `web` group's `StartSession` and after the tenant decision, and before anything that reads the signed-in user:

```text
web group (StartSession) → InitializeTenancy / EnsureCentral → BindSessionToTenant → auth → handler
```

Placed before `InitializeTenancy` or `EnsureCentral`, it can't tell which tenant the request is for, so it fails every request with a `500` (`NoTenancyDecision`) rather than protect nothing. A request without a session, such as one with a bearer token on an `api` route, passes through as a guest's. Placed before `StartSession`, it fails with a `500` (`SessionStartedAfterBinding`), since that session would never be bound.

## Checking that the user belongs to the tenant {#checking-that-the-user-belongs-to-the-tenant}

Binding the session doesn't check that the signed-in user belongs to the tenant.

In database-per-tenant mode it doesn't need to, because each tenant's users live in its own database, and a bound session never leaves its tenant. Remember-me cookies aren't bound, but Laravel checks each against the user's own token, so another tenant's doesn't match. The exception is a [database copied from another tenant's](./authentication#copying-a-tenant), which has the same tokens.

In single-database mode, add the two layers in [Keep users inside their tenant](/single-database#keep-users-inside-their-tenant).

## Logging out {#logging-out}

`Auth::logout` does more than end the session. It also gives the user a new remember token, which signs them out of every other device that remembers them. That's right for "log me out everywhere", and wrong in two cases:

- **An impersonated session.** Support staff would sign the customer out of the customer's own devices. End it with [`impersonation::end`](./impersonation#the-impersonated-session).
- **A shared device**, such as a till or a reception tablet, where people sign in and out all day. Use `Auth::logout_current_device`, which ends the session and removes this device's remember-me cookie, and leaves the user's other devices alone.

```rust
async fn leave_till(auth: Auth<User>) -> laravel::Result<Redirect> {
    auth.logout_current_device().await?;
    Ok(Redirect::to("/till"))
}
```

To sign out a user's *other* devices, see [Signing out other devices](./authentication#other-devices).

## Storing sessions in the database {#storing-sessions-in-the-database}

Database sessions normally go on the central connection, which the application refuses to boot without. See [Pinning central drivers](/database/pinning-central-drivers).

### Keeping sessions in the tenant's database {#sessions-in-the-tenant-database}

In database-per-tenant mode, each tenant's sessions can live in its own database, so they go when the tenant goes and no session ID of one tenant means anything to another:

```rust
tenancy.sessions_in_tenant_database = true;
```

1. Use the `database` session driver, and leave `SESSION_CONNECTION` unset.
2. Add the framework's sessions table to a tenant migration, and keep it in the central database as well.
3. Put `InitializeTenancy` at the **start** of the `web` group, so the tenant is known before the session starts:

   ```rust
   middleware.web(|web| {
       web.prepend(
           InitializeTenancy::new(SubdomainResolver::new(), Teams)
               .unresolved(Unresolved::Central),
       );
   });
   ```

With `Unresolved::Central`, central pages keep their sessions in the central database. A session that started before the tenant was known is refused with `SessionStartedBeforeTenancy`. Keep `BindSessionToTenant`.

## Giving each tenant its own session cookie {#a-session-cookie-per-tenant}

The session cookie has one name for every request. With subdomain tenancy and the default host-only cookie, each tenant's host already gets its own cookie, and you don't need this section.

**Under one host**, with path, header or query tenancy, or with a `SESSION_DOMAIN` that covers every subdomain, every tenant reads and overwrites the same cookie. Signing in to a second tenant in the same browser then fails with `403`, and the binding ends the first tenant's session too.

`ScopeSessionCookies` gives each tenant its own cookie. Put it at the start of the `web` group, with the resolver and finder your tenant routes use:

```rust
// src/app.rs
use laravel_rust_tenancy::middleware::ScopeSessionCookies;
use laravel_rust_tenancy::resolvers::PathResolver;

use crate::tenants::Teams;

Application::configure().with_middleware(|middleware, _config| {
    middleware.web(|web| {
        web.prepend(ScopeSessionCookies::new(PathResolver, Teams));
    });
});
```

- When the resolver gives a known tenant's key, such as `acme`, the browser's `{cookie}_acme` is passed on under the configured name, and the response's cookie is sent back as `{cookie}_acme`. `XSRF-TOKEN` is scoped the same way; `.also("name")` adds others.
- An unscoped session cookie sent to a tenant's routes is dropped, so a central session never reaches a tenant.
- A request with no key, an invalid key, or a key no tenant has keeps the configured names. That's how central paths such as `/login` stay central with `PathResolver`.

With `stateful_api()`, put it in the global middleware instead, so the API reads the same cookie: see [Tenants on one host](./authentication#stateful-api-on-one-host).

::: warning Keep `BindSessionToTenant` too.
Scoping keeps honest browsers' sessions apart, but a client can send one tenant's cookie under another tenant's name. The binding is what refuses it, so keep both.
:::

## Under the hood

### The binding {#the-binding}

The tenant is stored in the session under `_tenancy_tenant` (`BindSessionToTenant::SESSION_KEY`): the tenant's key, or `null` for a central session. A mismatch is reported as `SessionTenantMismatch`; see [Errors](/reference/errors).

### How cookies are scoped {#how-cookies-are-scoped}

`ScopeSessionCookies` runs before `EncryptCookies` and `StartSession`, and renames cookies on the way in and out. The cookies stay encrypted under the configured name, so the framework is unchanged.

The resolver and finder run here as well as in `InitializeTenancy`, so a finder that queries the database runs twice per request. A resolver or finder that fails here fails the request. The middleware works the same on every driver and in both modes: it renames cookies and touches no database.
