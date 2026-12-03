# Sessions: bind them to the tenant

Laravel's session middleware runs before `InitializeTenancy`, and one session store (or, with the default `cookie` driver, one `APP_KEY`) serves every tenant. **Without binding, a session cookie from tenant A is accepted on tenant B's host**, and in database-per-tenant mode it resolves to the user with the same ID in tenant B.

Add `BindSessionToTenant` to every route group in the `web` group, central routes included. On a session's first request it records the tenant, or central. On a mismatch it invalidates the session and responds `403`. Order matters: placed before `InitializeTenancy` or `EnsureCentral`, it can't tell which tenant the request is for, so it fails every request with a `500` (`NoTenancyDecision`) rather than protect nothing.

```text
web group (StartSession) → InitializeTenancy / EnsureCentral → BindSessionToTenant → auth → handler
```

```rust
route
    .middleware(InitializeTenancy::new(SubdomainResolver::new(), teams))
    .middleware(BindSessionToTenant)
    .group(|route| { /* tenant routes */ });
```

Binding the session doesn't check that the signed-in user belongs to the tenant. In database-per-tenant mode it doesn't need to, because each tenant's users live in its own database: Laravel's guard fingerprints the session with the user's password hash, and checks remember-me cookies against the user's own token, so a user ID from another tenant doesn't match. In single-database mode, add the two layers in [Keep users inside their tenant](/single-database#keep-users-inside-their-tenant).

Database sessions must be stored on the central connection: see [Pinning central drivers](/database/pinning-central-drivers).

## A session cookie per tenant

The session cookie has one name for every request. With subdomain tenancy and the default host-only cookie, each tenant's host already gets its own cookie. **Under one host**, with path, header or query tenancy, or with a `SESSION_DOMAIN` that covers every subdomain, every tenant reads and overwrites the same cookie. Signing in to a second tenant in the same browser then fails with `403`, and the binding ends the first tenant's session too.

`ScopeSessionCookies` gives each tenant its own cookie. Put it at the start of the `web` group, with the resolver and finder your tenant routes use:

```rust
use laravel_rust_tenancy::middleware::ScopeSessionCookies;
use laravel_rust_tenancy::resolvers::PathResolver;

Application::configure().with_middleware(move |middleware, _config| {
    middleware.web(|web| {
        web.prepend(ScopeSessionCookies::new(PathResolver, teams.clone()));
    });
});
```

- For a request the resolver gives a known tenant's key, `{cookie}_{key}` is passed on under the configured name, and the response's cookie is sent back as `{cookie}_{key}`. `XSRF-TOKEN` is scoped the same way; `.also("name")` adds others.
- An unscoped session cookie sent to a tenant's routes is dropped, so a central session never reaches a tenant.
- A request with no key, an invalid key, or a key no tenant has keeps the configured names. That's how central paths such as `/login` stay central with `PathResolver`.
- It runs before `EncryptCookies`, and the cookies stay encrypted under the configured name, so the framework is unchanged.
- **Keep `BindSessionToTenant`.** Scoping keeps honest browsers' sessions apart. The binding is what refuses a cookie sent under another tenant's name.

The resolver and finder run here as well as in `InitializeTenancy`, so a finder that queries the database runs twice per request. It works the same on every driver and in both modes: it renames cookies and touches no database.

