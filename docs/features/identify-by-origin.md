# Identify by Origin

An API on its own host, such as `api.example.com`, called from each tenant's frontend (`acme.example.com`, or `acme.com`) can't tell the tenant from its own `Host`. `InitializeTenancyFromOrigin` reads the browser's `Origin` header instead, and runs the rest of the stack as the tenant it names.

::: danger `Origin` identifies. It never authorises.
Browsers set `Origin`, and a page's scripts can't change it. Every other client (`curl`, a server, a script outside a browser) sends any `Origin` it likes. A request that says `Origin: https://acme.example.com` may come from anyone.

Every route behind this middleware must still authenticate the caller **and** check they may act for that tenant: a session bound with `BindSessionToTenant`, an API token scoped to one tenant, or `EnsureUserBelongsToTenant` in single-database mode. Treat it exactly like [`HeaderResolver`](./resolvers-and-middleware#headerresolver).
:::

## Opt in per route group

Nothing reads `Origin` unless you attach the middleware to a group. It takes a host lookup, `SubdomainResolver` or `DomainResolver`, and a finder, as `InitializeTenancy` does:

```rust no_run
use laravel::routing::Router;
use laravel_rust_tenancy::middleware::InitializeTenancyFromOrigin;
use laravel_rust_tenancy::resolvers::{DomainResolver, SubdomainResolver, find_with};
use laravel_rust_tenancy::{Tenant, TenantKey, tenancy};

#[derive(Clone)]
struct Team(String);

impl Tenant for Team {
    fn tenant_key(&self) -> String {
        self.0.clone()
    }
}

fn routes(route: &mut Router) {
    let teams = || find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) });

    // Pages on `acme.example.com` call `api.example.com`: the tenant is `acme`.
    route
        .middleware(InitializeTenancyFromOrigin::new(SubdomainResolver::new(), teams()))
        .group(|route| {
            route.get("/api/whoami", || async { tenancy::require_key() });
        });

    // Tenants on their own domains: the same lookup as `DomainResolver` for hosts.
    let domains = DomainResolver::new(|host: String| async move {
        Ok((host == "acme.com").then(|| "acme".to_owned()))
    });
    route
        .middleware(InitializeTenancyFromOrigin::new(domains, teams()))
        .group(|route| {
            route.get("/api/domains/whoami", || async { tenancy::require_key() });
        });
}
```

Add the API's CORS headers as you would for any cross-origin API: this middleware doesn't send them.

## The same checks as a `Host`

The `Origin` host goes through what every resolver uses:

- It must be a serialised origin: `http` or `https`, `://`, a host checked as a `Host` header is, an optional port, and **nothing else** (no path, user, query or fragment). Anything else names no tenant.
- `resolvers::normalize_host`: lowercase, no port, no trailing dot.
- A [central domain](./resolvers-and-middleware#resolvers) names no tenant, and never reaches a `DomainResolver` lookup.
- The key is validated as any key is, reserved keys included.

## Never central

A request with no `Origin`, `Origin: null`, a malformed origin, a central origin or an unknown tenant responds `404` (`TenancyError::TenantNotFound`), **whatever `TenancyConfig::unresolved` says**. `Origin` never decides that a request is central: send central API calls to central routes.

More than one `Origin` header responds `400` (`TenancyError::AmbiguousHost`).

## When `Origin` and `Host` disagree

If the request's own `Host` names a tenant through the same lookup, it must be the tenant `Origin` names. A page on `acme.example.com` calling `globex.example.com` is refused with `TenancyError::OriginHostMismatch` (`403`), so a tenant host can't be made to serve another tenant by changing one header. A `Host` that names no tenant (the API host, a central domain) is fine.

An application whose tenants' pages call other tenants' hosts on purpose can let `Origin` win, for one group:

```rust no_run
# use laravel_rust_tenancy::middleware::InitializeTenancyFromOrigin;
# use laravel_rust_tenancy::resolvers::{SubdomainResolver, find_with};
# use laravel_rust_tenancy::{Tenant, TenantKey};
# #[derive(Clone)] struct Team(String);
# impl Tenant for Team { fn tenant_key(&self) -> String { self.0.clone() } }
let middleware = InitializeTenancyFromOrigin::new(
    SubdomainResolver::new(),
    find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) }),
)
.allow_host_tenant_mismatch();
```

## Caching, readiness and drivers

- Every response gets `Vary: Origin`, so a shared cache never serves one tenant's answer to another tenant's page.
- In database-per-tenant mode the tenant's database must be ready and not in maintenance, as with `InitializeTenancy`: a tenant that isn't ready responds `503`.
- It works the same on PostgreSQL, MySQL and SQLite, and in both modes: it only chooses the tenant.
