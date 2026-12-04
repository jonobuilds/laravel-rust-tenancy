# Identify by Origin

## Introduction

Some applications serve their API from a host of its own, such as `api.example.com`, called from each tenant's frontend on `acme.example.com` or `acme.com`. The API can't tell the tenant from its own `Host`.

`InitializeTenancyFromOrigin` reads the browser's `Origin` header instead, and runs the rest of the request as the tenant it names. You opt in per route group: nothing reads `Origin` unless you attach the middleware.

## Identifying the tenant from `Origin` {#opt-in-per-route-group}

The middleware takes a host lookup, `SubdomainResolver` or `DomainResolver`, and a finder, as `InitializeTenancy` does:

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

### Caching, readiness and drivers {#caching-readiness-and-drivers}

Every response gets `Vary: Origin`, so a shared cache never serves one tenant's answer to another tenant's page.

In database-per-tenant mode the tenant's database must be ready and not in maintenance, as with `InitializeTenancy`: a tenant that isn't ready responds `503`. The middleware works the same on PostgreSQL, MySQL and SQLite, and in both modes, since it only chooses the tenant.

## Authenticating every request {#authenticating-every-request}

::: danger `Origin` identifies. It never authorises.
Browsers set `Origin` and a page's scripts can't change it, but every other client (`curl`, a server, a script outside a browser) sends any `Origin` it likes. Every route behind this middleware must authenticate the caller **and** check they may act for that tenant.
:::

A request that says `Origin: https://acme.example.com` may come from anyone. Check the caller with one of these:

- a session bound with [`BindSessionToTenant`](/features/sessions);
- an API token scoped to one tenant;
- `EnsureUserBelongsToTenant`, in single-database mode.

Treat it exactly like [`HeaderResolver`](/features/resolvers-and-middleware#headerresolver).

## When no tenant is found {#never-central}

A request with no `Origin`, `Origin: null`, a malformed origin, a central origin or an unknown tenant responds `404` (`TenantNotFound`), **whatever `TenancyConfig::unresolved` says**. `Origin` never decides that a request is central: send central API calls to central routes.

More than one `Origin` header responds `400` (`AmbiguousHost`).

## When `Origin` and `Host` disagree {#when-origin-and-host-disagree}

If the request's own `Host` names a tenant through the same lookup, it must be the tenant `Origin` names. A page on `acme.example.com` calling `globex.example.com` is refused with `OriginHostMismatch` (`403`), so a tenant host can't be made to serve another tenant by changing one header. A `Host` that names no tenant (the API host, a central domain) is fine.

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

## Under the hood

### The same checks as a `Host` {#the-same-checks-as-a-host}

The `Origin` host goes through what every resolver uses:

- It must be a serialised origin: `http` or `https`, `://`, a host checked as a `Host` header is, an optional port, and **nothing else** (no path, user, query or fragment). Anything else names no tenant.
- `resolvers::normalize_host`: lowercase, no port, no trailing dot.
- A [central domain](/features/resolvers-and-middleware#resolvers) names no tenant, and never reaches a `DomainResolver` lookup.
- The key is validated as any key is, reserved keys included.
