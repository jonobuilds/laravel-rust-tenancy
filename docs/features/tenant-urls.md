# Tenant URLs

Inside a request, the framework builds URLs on the request's host; outside one (a queued job, a console command) on `APP_URL`. Neither is the tenant's host when a job emails a tenant's user a link, or when the central admin panel links to a tenant. `laravel_rust_tenancy::urls` puts a path or a route on the tenant's own host:

```rust no_run
use laravel_rust_tenancy::{Tenant, urls};

async fn dashboard() {}

fn links(team: &impl Tenant) -> laravel::Result<(String, String)> {
    let home = urls::to(team, "/dashboard?tab=billing")?;
    let route = urls::route(team, dashboard, Vec::<(&str, &str)>::new())?;
    Ok((home, route))
}
```

## The tenant's host

- **Its primary domain**, when `Tenant::primary_domain` returns one (a custom domain such as `app.acme.com`). It's normalised, and refused (`TenantUrlUnavailable`) when it's empty, a [central domain](/reference/configuration), not a host name, or **another tenant's subdomain** (`globex.saas.test` for tenant `acme`, where `saas.test` is a central domain or the tenant URL domain; deeper names such as `www.acme.saas.test` count as another's too).
- **Otherwise its subdomain** of `tenant_url_domain` (such as `example.com`, with a port if needed), or of `APP_URL`'s host and port when that's unset: `acme.example.com`. The subdomain is the tenant's validated key.

However the host is made, a URL is never built on a central domain: a tenant whose key is a central domain's first label (`portal`, with `portal.saas.test` central) gets `TenantUrlUnavailable`, not a link to the central application. Reserved and invalid keys get `InvalidKey`.

The scheme is `tenant_url_scheme` (`http` or `https`), or `APP_URL`'s when that's unset. `urls::origin(&tenant)` returns `scheme://host` on its own.

`urls::to` takes a path starting with one `/`, with no scheme, host or backslash; anything else is refused with `InvalidRedirectPath`. `urls::route` builds the route's path and query as `laravel::url::route` does, with named parameters, and puts it on the tenant's host.

## Signed

`urls::signed_route(&tenant, handler, parameters)` is a [tenant-signed URL](/features/signed-urls): it carries the tenant's key as `_tenant`, and `ValidateTenantSignature` accepts it only on that tenant.

The framework signs a URL for the host it builds it on, and has no way to sign one for another host. So a tenant-signed URL can be built where the framework builds the tenant's host itself:

- **in a request on that tenant's host**, for any route; or
- **anywhere, for a route in a domain group**, given the domain's parameter:

```rust no_run
use laravel::routing::{Params, Router};
use laravel_rust_tenancy::signed::ValidateTenantSignature;
use laravel_rust_tenancy::{Tenant, urls};

async fn invoice(Params((tenant, invoice)): Params<(String, u64)>) -> String {
    format!("invoice {invoice} of {tenant}")
}

fn routes(route: &mut Router) {
    // After InitializeTenancy, as for any tenant route.
    route.domain("{tenant}.example.com").group(|route| {
        route.middleware(ValidateTenantSignature).group(|route| {
            route.get("/invoices/{invoice}", invoice);
        });
    });
}

// In a queued job:
fn invoice_link(team: &impl Tenant) -> laravel::Result<String> {
    let key = team.tenant_key();
    urls::signed_route(team, invoice, [("tenant", key.as_str()), ("invoice", "42")])
}
```

Anywhere else (a route without a domain group, built outside a request or in a request on another host) it refuses with `TenantUrlNotSignable` rather than return a URL that wouldn't verify. It also refuses a URL the framework built with another scheme than the tenant's, such as `http` in a request when `APP_URL` says `https`: trust your proxy so the request is seen as `https` (see [Behind a proxy](/features/custom-domains#behind-a-proxy)).

Tenants on custom domains can't get signed links from jobs in this version: a domain group can't match an arbitrary host. Sign those links in a request on the tenant's host.
