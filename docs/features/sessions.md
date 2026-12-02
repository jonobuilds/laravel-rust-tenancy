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
