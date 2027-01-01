# URLs {#tenant-urls}

## Introduction

Inside a request, the framework builds URLs on the request's host; outside one (a queued job, a console command) on `APP_URL`. Neither is the tenant's host when a job emails one of `acme`'s users a link, or when the central admin panel links to a tenant.

`laravel_rust_tenancy::urls` puts a path or a route on the tenant's own host, from anywhere: `https://acme.example.com/dashboard`, or the tenant's own domain when it has one.

## Building a tenant's URLs {#building-a-tenant-s-urls}

```rust no_run
use laravel_rust_tenancy::{Tenant, urls};

async fn dashboard() {}

fn links(team: &impl Tenant) -> laravel::Result<(String, String)> {
    let home = urls::to(team, "/dashboard?tab=billing")?;
    let route = urls::route(team, dashboard, Vec::<(&str, &str)>::new())?;
    Ok((home, route))
}
```

- `urls::to` takes a path starting with one `/`, which may carry a query. A path with a scheme, a host, a backslash or a control character is refused with `InvalidRedirectPath`.
- `urls::route` builds the route's path and query as `laravel::url::route` does, with named parameters (those the route doesn't use become query parameters), and puts it on the tenant's host.
- `urls::origin(team)` returns `scheme://host` on its own, with no trailing slash.

### For the tenant in scope {#current}

Inside a tenant's scope you don't need its model. `urls::current`, `urls::current_route` and `urls::current_origin` do the same for the tenant in scope:

```rust no_run
use laravel_rust_tenancy::urls;

// In a job for acme: https://acme.example.com/billing
fn billing_link() -> laravel::Result<String> {
    urls::current("/billing")
}
```

Outside a tenant's scope they fail with `NoTenant`.

## Choosing the tenant's host {#the-tenant-s-host}

```rust no_run
use laravel::Application;
use laravel_rust_tenancy::TenancyConfig;

let app = Application::configure()
    .with_config(|config, _env| {
        let tenancy = config.section_mut::<TenancyConfig>();
        tenancy.tenant_url_domain = Some("example.com".into());
        tenancy.tenant_url_scheme = Some("https".into());
    })
    .create();
```

A tenant's host is:

- **its primary domain**, when `Tenant::primary_domain` returns one: a custom domain such as `app.acme.com`. See [Custom domains](/features/custom-domains#a-tenant-s-primary-domain).
- **otherwise its subdomain** of `tenant_url_domain` (with a port if needed), or of `APP_URL`'s host and port when that's unset: `acme.example.com`. The subdomain is the tenant's validated key.

The scheme is `tenant_url_scheme` (`http` or `https`), or `APP_URL`'s when that's unset. Both settings are in [Configuration](/reference/configuration#tenancyconfig).

### When there's no URL to build {#when-there-s-no-url-to-build}

A URL is never built on a central domain or on another tenant's host. These fail with `TenantUrlUnavailable`:

- a primary domain that's empty, a [central domain](/reference/configuration), or not a host name;
- a primary domain that's **another tenant's subdomain**: `globex.example.com` for tenant `acme`, where `example.com` is a central domain or the tenant URL domain. Deeper names such as `www.acme.example.com` count as another's too;
- a key that is a central domain's first label: tenant `portal`, with `portal.example.com` central, gets an error, not a link to the central application;
- a scheme other than `http` or `https`, or no domain to build on at all.

Reserved and invalid keys fail with `InvalidKey`.

## Signing a tenant's URLs {#signed}

`urls::signed_route(&team, handler, parameters)` is a [tenant-signed URL](/features/signed-urls): it carries the tenant's key as `_tenant`, and `ValidateTenantSignature` accepts it only on that tenant.

The framework signs a URL for the host it builds it on, and has no way to sign one for another host. So a tenant-signed URL can be built only where the framework builds the tenant's host itself:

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

Anywhere else (a route without a domain group, built outside a request or in a request on another host), it refuses with `TenantUrlNotSignable` rather than return a URL that wouldn't verify.

It also refuses a URL the framework built with a scheme other than the tenant's, such as `http` in a request when `APP_URL` says `https`. Trust your proxy so the request is seen as `https`: see [Behind a proxy](/features/custom-domains#behind-a-proxy).

Tenants on custom domains can't get signed links from jobs: a domain group can't match an arbitrary host. Sign those links in a request on the tenant's host. [Known limits](/project/known-limits#both-modes) lists this too.
