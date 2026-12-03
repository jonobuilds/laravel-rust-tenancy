# Resolvers and middleware

A **resolver** reads a tenant key from the request, and a **finder** loads the tenant with that key. `InitializeTenancy` puts the two together and runs the rest of the request as the tenant.

## Route central and tenant requests

`InitializeTenancy` resolves the tenant and runs the rest of the request inside it; an unknown tenant is a 404. `EnsureCentral` keeps central routes on the central domains. Add `BindSessionToTenant` to both groups in the `web` group (see [Sessions](./sessions)):

```rust
routing.web(|route| {
    route.middleware(EnsureCentral).middleware(BindSessionToTenant).group(|route| {
        route.get("/", landing);
    });
    route
        .middleware(InitializeTenancy::new(SubdomainResolver::new(), Teams))
        .middleware(BindSessionToTenant)
        .group(|route| {
            route.get("/projects", projects);
        });
});
```

Laravel Rust has no middleware aliases: middleware is attached by value, so its parameters are checked by the compiler.

## Middleware

| Middleware | What it does |
|---|---|
| `InitializeTenancy::new(resolver, finder)` | Resolves the request's tenant and runs the rest of the stack as that tenant. An invalid key, or one the finder doesn't know, leaves the request unresolved, which responds `404 Not Found` by default |
| `EnsureCentral` | Keeps routes central: responds `404 Not Found` to requests for any host that isn't a central domain, and runs the rest of the stack with tenancy suspended. Fails closed: with no central domains configured, it responds `500` with `NoCentralDomains` |
| `InitializeTenancyFromOrigin::new(lookup, finder)` | Identifies the tenant from the browser's `Origin` header, for an API called from tenants' frontends. Identifies, never authorises, and is never central. See [Identify by Origin](./identify-by-origin) |
| `PreventAccessFromCentralDomains` | Responds `404` to requests for a central domain, so tenant routes aren't reachable there |
| `BindSessionToTenant` | Binds the session to the tenant it started in. See [Sessions](./sessions) |
| `ValidateTenantSignature` | Checks a tenant-signed URL. See [Signed URLs](./signed-urls) |
| `EnsureUserBelongsToTenant::<User>` | Single-database mode only. See [Keep users inside their tenant](/single-database#keep-users-inside-their-tenant) |

What an unresolved request gets is `TenancyConfig::unresolved`: `Unresolved::NotFound` (the default) or `Unresolved::Central`, which continues as the central application with no tenant. Override it for one group with `.unresolved(..)`:

```rust
let middleware = InitializeTenancy::new(
    HeaderResolver::new(),
    find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) }),
)
.unresolved(Unresolved::Central);
```

## Resolvers

| Resolver | Reads the key from |
|---|---|
| `SubdomainResolver::new()` | The subdomain of a central domain: `acme.example.com` is tenant `acme` when `example.com` is a central domain. A central domain itself, a host outside every central domain, and a nested subdomain such as `a.b.example.com` resolve no tenant. `SubdomainResolver::with_central_domains([..])` names the central domains itself, ignoring the config |
| `DomainResolver::new(lookup)` | The request's full host, through a lookup the application supplies, for tenants on their own domains such as `acme.com`. See [Custom domains](./custom-domains) |
| `PathResolver` | The first segment of the path: `/acme/projects` is tenant `acme`. The segment stays in the path, so declare tenant routes under a `{tenant}` prefix |
| `HeaderResolver::new()` | A request header, `X-Tenant` by default, or `HeaderResolver::named("X-Workspace")`. Read [its warning](#headerresolver) first |
| `QueryResolver::new()` | A query parameter of the URL, `tenant` by default (`/projects?tenant=acme`), or `QueryResolver::named("team")`. Read [its notes](#queryresolver) first |

**Hosts are compared in one form.** Every resolver and central-domain check goes through `resolvers::normalize_host`: lowercase, no port, no trailing dot. `example.com.` is the central domain `example.com`, and `acme.example.com.` is the tenant `acme`. `DomainResolver` passes that form to your lookup, so store custom domains the same way.

```rust
let resolver = DomainResolver::new(|host: String| async move {
    Ok(match host.as_str() {
        "acme.com" => Some("acme".to_owned()),
        _ => None,
    })
});
```

### `HeaderResolver`

::: warning `HeaderResolver` trusts a header the client chooses.
Anyone can send `X-Tenant: globex`. Use it only behind authentication that checks the caller may act for that tenant (for example `EnsureUserBelongsToTenant`, or an API token scoped to one tenant), never as the only thing standing between a client and a tenant's data.
:::

With `HeaderResolver`, a URL signed for one tenant opens the same route for another. See [Signed URLs](./signed-urls).

### `QueryResolver`

::: warning `QueryResolver` trusts a parameter the client chooses.
The query parameter is chosen by whoever makes the request: anyone can change `?tenant=acme` to `?tenant=globex`. It must never be the only thing deciding which tenant an authenticated user reaches. Put it behind a check that the user belongs to the tenant it names, such as `EnsureUserBelongsToTenant` or an API token scoped to one tenant.
:::

`QueryResolver` is opt-in. Nothing in the package uses it unless you pass it to `InitializeTenancy` yourself, and no default or configuration value selects it.

- **The parameter is read exactly as the URL carries it.** The name must match byte for byte (`Tenant` and `tenant[]` aren't `tenant`), and the value isn't percent-decoded, so `%61cme` and `ac+me` aren't valid keys and leave the request unresolved. An empty value names no tenant.
- **A parameter given more than once fails the request** with `AmbiguousTenantParameter` (`400`), even where unresolved requests continue centrally: `?tenant=acme&tenant=globex` is never read as either.
- **The parameter is part of the URL**, so Laravel's URL signature covers it: a URL signed for one tenant doesn't open the route for another.
- Links the application builds must carry the parameter themselves: the [tenant URL](./tenant-urls) helpers build URLs on the tenant's host.

## Finders

A finder implements `TenantFinder`. Implement `chunk` too, as a keyset query, so the `tenants:*` commands can walk every tenant:

```rust
impl TenantFinder for Teams {
    type Tenant = Team;

    async fn find(&self, key: &TenantKey) -> laravel::Result<Option<Team>> {
        Team::query().filter(col("slug").eq(key.as_str().to_owned())).first().await
    }

    async fn chunk(&self, after: Option<&TenantKey>, limit: NonZeroUsize) -> laravel::Result<Vec<Team>> {
        let after = after.map_or_else(String::new, |key| key.as_str().to_owned());
        Team::query().filter(col("slug").gt(after)).order_by("slug").limit(limit.get() as u64).get().await
    }
}
```

`chunk` returns up to `limit` tenants whose keys sort after `after`, in ascending key order. The package checks that each chunk is in ascending key order after `after`, and fails with `ChunkOutOfOrder` otherwise rather than loop. Without `chunk`, the commands fail with `NotEnumerable`.

For a finder made from closures, use `find_with`, and add enumeration with `chunk_with`:

```rust
let finder = find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) })
    .chunk_with(|after: Option<TenantKey>, limit: NonZeroUsize| async move {
        Ok(KEYS
            .iter()
            .filter(|key| after.as_ref().is_none_or(|after| **key > after.as_str()))
            .take(limit.get())
            .map(|key| Team((*key).into()))
            .collect())
    });
```
