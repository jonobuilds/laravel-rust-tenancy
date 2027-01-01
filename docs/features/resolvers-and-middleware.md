# Identifying tenants {#resolvers-and-middleware}

## Introduction

Every tenant request starts by working out which tenant it's for. A request to `acme.example.com` is for Acme, and a request to `example.com` is for nobody: it's your central application, with the landing page and the signup form.

Two pieces do this. A **resolver** reads a tenant key from the request, such as `acme` from the subdomain. A **finder** loads the tenant with that key, such as the `Team` whose `slug` is `acme`. The `InitializeTenancy` middleware puts the two together and runs the rest of the request as that tenant.

## Routing central and tenant requests {#route-central-and-tenant-requests}

```rust
use laravel_rust_tenancy::middleware::{BindSessionToTenant, EnsureCentral, InitializeTenancy};
use laravel_rust_tenancy::resolvers::SubdomainResolver;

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

The first group is central. `EnsureCentral` answers `404` to any host that isn't a central domain, so `acme.example.com/` doesn't show the landing page.

The second group is for tenants. `InitializeTenancy` resolves the tenant from the subdomain and runs `projects` as that tenant, on the tenant's own database. A tenant that doesn't exist gets a `404`.

Add `BindSessionToTenant` to both groups in the `web` group, so a session started for one tenant can't be used for another: see [Sessions](./sessions).

Laravel Rust has no middleware aliases. Middleware is attached by value, so its parameters are checked by the compiler.

## Choosing a resolver {#resolvers}

| Resolver | Reads the key from |
|---|---|
| `SubdomainResolver::new()` | The subdomain of a central domain: `acme.example.com` is tenant `acme` when `example.com` is a central domain. A central domain itself, a host outside every central domain, and a nested subdomain such as `a.b.example.com` resolve no tenant. `SubdomainResolver::with_central_domains([..])` names the central domains itself, ignoring the config |
| `DomainResolver::new(lookup)` | The request's full host, through a lookup the application supplies, for tenants on their own domains such as `acme.com`. See [Custom domains](./custom-domains) |
| `PathResolver` | The first segment of the path: `/acme/projects` is tenant `acme`. The segment stays in the path, so declare tenant routes under a `{tenant}` prefix |
| `HeaderResolver::new()` | A request header, `X-Tenant` by default, or `HeaderResolver::named("X-Workspace")`. Read [its warning](#headerresolver) first |
| `QueryResolver::new()` | A query parameter of the URL, `tenant` by default (`/projects?tenant=acme`), or `QueryResolver::named("team")`. Read [its notes](#queryresolver) first |

Subdomains are the usual choice. Use `DomainResolver` when customers bring their own domains, and `PathResolver` when every tenant shares one host.

Whichever you choose, the key it reads must be a valid tenant key, 1 to 64 lowercase letters, digits, `_` or `-`, and not a [reserved key](/database/creating-and-removing-tenants#reserved-keys) such as `www`. Anything else leaves the request unresolved. See [Tenant keys](/features/running-commands#tenant-keys).

### Matching hosts

```rust
use laravel_rust_tenancy::resolvers::DomainResolver;

let resolver = DomainResolver::new(|host: String| async move {
    Ok(match host.as_str() {
        "acme.com" => Some("acme".to_owned()),
        _ => None,
    })
});
```

**Hosts are compared in one form.** Every resolver and central-domain check goes through `resolvers::normalize_host`: lowercase, no port, no trailing dot. `example.com.` is the central domain `example.com`, and `acme.example.com.` is the tenant `acme`. `DomainResolver` passes that form to your lookup, so store custom domains the same way.

### `HeaderResolver`

::: warning `HeaderResolver` trusts a header the client chooses.
Anyone can send `X-Tenant: globex`. Use it only behind authentication that checks the caller may act for that tenant (for example `EnsureUserBelongsToTenant`, or an API token scoped to one tenant), never as the only thing standing between a client and a tenant's data.
:::

With `HeaderResolver`, a URL signed for one tenant opens the same route for another. See [Signed URLs](./signed-urls).

### `QueryResolver`

::: warning `QueryResolver` trusts a parameter the client chooses.
Anyone can change `?tenant=acme` to `?tenant=globex`, so it must never be the only thing deciding which tenant an authenticated user reaches. Put it behind a check that the user belongs to the tenant it names, such as `EnsureUserBelongsToTenant` or an API token scoped to one tenant.
:::

`QueryResolver` is opt-in. Nothing in the package uses it unless you pass it to `InitializeTenancy` yourself, and no default or configuration value selects it.

- **The parameter is read exactly as the URL carries it.** The name must match byte for byte (`Tenant` and `tenant[]` aren't `tenant`), and the value isn't percent-decoded, so `%61cme` and `ac+me` aren't valid keys and leave the request unresolved. An empty value names no tenant.
- **A parameter given more than once fails the request** with `AmbiguousTenantParameter` (`400`), even where unresolved requests continue centrally: `?tenant=acme&tenant=globex` is never read as either.
- **The parameter is part of the URL**, so Laravel's URL signature covers it: a URL signed for one tenant doesn't open the route for another.
- **Links the application builds must carry the parameter themselves.** The [tenant URL](./tenant-urls) helpers build URLs on the tenant's host.

### `CookieResolver`

```rust
use laravel_rust_tenancy::resolvers::CookieResolver;

InitializeTenancy::new(CookieResolver::named("team"), Teams)
```

It reads the tenant's key from a cookie, `tenant` by default. Like `QueryResolver`, it's opt-in.

::: warning Prefer a resolver that reads the URL.
A cookie says which tenant the browser chose last, not who may act for it. With two tabs open on two tenants, both send the one chosen last, so a form in the first tab saves into the second's tenant.
:::

If you do use it:

- **Check that the user belongs to the tenant**, with [`EnsureUserBelongsToTenant`](/features/sessions#checking-that-the-user-belongs-to-the-tenant), and have each form name the tenant it was made for.
- **Put it after Laravel's `web` group**, which decrypts cookies. Before it, the value isn't a valid key, and the request is unresolved. So it doesn't go with [`sessions_in_tenant_database`](/features/sessions#sessions-in-the-tenant-database).
- **A cookie sent more than once fails the request** with `AmbiguousTenantCookie` (`400`), as when two paths or domains set it.

## Handling requests with no tenant {#handling-requests-with-no-tenant}

```rust
use laravel_rust_tenancy::Unresolved;

let middleware = InitializeTenancy::new(SubdomainResolver::new(), Teams)
    .unresolved(Unresolved::Central);
```

An invalid key, or one the finder doesn't know, leaves the request **unresolved**. What it gets is `TenancyConfig::unresolved`:

- `Unresolved::NotFound`, the default, responds `404 Not Found`.
- `Unresolved::Central` continues as the central application, with no tenant.

`.unresolved(..)` overrides the setting for one group, as above.

## The middleware {#middleware}

| Middleware | What it does |
|---|---|
| `InitializeTenancy::new(resolver, finder)` | Resolves the request's tenant and runs the rest of the stack as that tenant. An unresolved request responds `404 Not Found` by default ([above](#handling-requests-with-no-tenant)) |
| `EnsureCentral` | Keeps routes central: responds `404 Not Found` to requests for any host that isn't a central domain, and runs the rest of the stack with tenancy suspended. Fails closed: with no central domains configured, it responds `500` with `NoCentralDomains` |
| `InitializeTenancyFromOrigin::new(lookup, finder)` | Identifies the tenant from the browser's `Origin` header, for an API called from tenants' frontends. Identifies, never authorises, and is never central. See [Identify by Origin](./identify-by-origin) |
| `PreventAccessFromCentralDomains` | Responds `404` to requests for a central domain, so tenant routes aren't reachable there |
| `BindSessionToTenant` | Binds the session to the tenant it started in. See [Sessions](./sessions) |
| `ScopeSessionCookies::new(resolver, finder)` | Gives each tenant its own session and `XSRF-TOKEN` cookies, by renaming them with the tenant's key. See [Sessions](./sessions) |
| `RedirectToPrimaryDomain::<Team>::new()` | Redirects a tenant's `GET` and `HEAD` requests on its other hosts to its primary domain. See [Custom domains](./custom-domains) |
| `ValidateTenantSignature` | Checks a tenant-signed URL. See [Signed URLs](./signed-urls) |
| `EnsureUserBelongsToTenant::<User>` | Single-database mode only. See [Keep users inside their tenant](/single-database#keep-users-inside-their-tenant) |

## Writing a finder {#finders}

Most applications don't write a finder by hand: [`tenant_finder!`](/database/creating-and-removing-tenants#the-row-and-the-finder) writes `Teams` from one line. Write one yourself when the tenant isn't one row found by one column, such as a soft-deleted row or a key spread over several columns.

A finder implements `TenantFinder`. Implement `chunk` too, as a keyset query, so the `tenants:*` commands can walk every tenant:

```rust
use std::num::NonZeroUsize;

use laravel::db::col;
use laravel_rust_tenancy::TenantKey;
use laravel_rust_tenancy::resolvers::TenantFinder;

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

`chunk` returns up to `limit` tenants whose keys sort after `after`, in ascending key order. The package checks that each chunk is in ascending key order after `after`, and fails with `ChunkOutOfOrder` otherwise rather than loop. Without `chunk`, the commands fail with `NotEnumerable`. Give the key column a [binary collation](/database/creating-and-removing-tenants#the-row-and-the-finder), so the database orders keys as the package does.

For a finder made from closures, use `find_with`, and add enumeration with `chunk_with`:

```rust
use laravel_rust_tenancy::resolvers::find_with;

let finder = find_with(|key: TenantKey| async move {
    Team::query().filter(col("slug").eq(key.as_str().to_owned())).first().await
})
.chunk_with(|after: Option<TenantKey>, limit: NonZeroUsize| async move {
    let after = after.map_or_else(String::new, |key| key.as_str().to_owned());
    Team::query().filter(col("slug").gt(after)).order_by("slug").limit(limit.get() as u64).get().await
});
```

## Remembering tenants between requests {#remember}

```rust
use std::time::Duration;

use laravel_rust_tenancy::resolvers::remember;

let teams = remember(Teams, Duration::from_secs(30));

route
    .middleware(InitializeTenancy::new(SubdomainResolver::new(), teams.clone()))
    .group(|route| {
        // Tenant routes.
    });
```

Every tenant request loads its tenant from the central database. `remember` keeps each tenant it loads in the process's memory for a while, so the next requests skip that query. Pass clones of one `remember`ed finder to every group and middleware, since clones share what they hold.

The cost is that a change to a tenant's row takes up to that long to reach every process. A suspended or deleted team is served until then, and handlers see the old row. After a change, make this process load it again:

```rust
use laravel_rust_tenancy::resolvers::forget;

team.save().await?;
forget(&TenantKey::parse(&team.slug)?);   // after the commit
```

- **Only requests use it.** Queued jobs, commands and the `Tenants` service always load the tenant.
- **Provisioning and deprovisioning forget the tenant** in the process that ran them. In the others, a tenant that [stores its database identity](/database/database-identity) is refused once the process sees that its database has been replaced, within `readiness_revalidate_interval` (30 seconds by default). Until then a key that was given to a new team runs on the new database with the old team's row.
- **Maintenance mode isn't affected**, since it's kept in the tenant's database.
- **A key with no tenant isn't remembered**, so a new team is found at once.
- **A custom domain's lookup isn't remembered**: `DomainResolver` asks your lookup on every request.
