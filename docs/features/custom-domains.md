# Custom tenant domains in production

Laravel's `TrustHosts` middleware rejects hosts other than `APP_URL` and its subdomains with `400` outside `local` and `testing`. If you use `DomainResolver` for tenant-owned domains, add them with `middleware.trust_hosts(..)`.

`DomainResolver` passes the request's host to your lookup in one normalised form: lowercase, no port, no trailing dot. Store custom domains the same way.

```rust
let resolver = DomainResolver::new(|host: String| async move {
    Ok(match host.as_str() {
        "acme.com" => Some("acme".to_owned()),
        _ => None,
    })
});
```

With the `default-tenant` feature, the optional `tenant_domains` table holds the domains, `TenantDomain::attach` stores them normalised, and `default_tenant::find_domain` is the lookup: `DomainResolver::new(default_tenant::find_domain)`. See [The built-in tenant model](/database/creating-and-removing-tenants#the-built-in-tenant-model).

**Domains are stored and matched as lower-case ASCII only.** `TenantDomain::attach` refuses a host with anything but ASCII letters, digits, `.` and `-` with `DomainNotAllowed` (`422`): attach an internationalised domain in its punycode form (`xn--…`), which is also what browsers send as `Host`. The `domain` column has a binary collation (`utf8mb4_bin` on MySQL, `C` on PostgreSQL; SQLite compares bytes), and `find_domain` checks the row it gets back holds the host byte for byte. Without that, MySQL's default collation, which ignores case and accents, would let a tenant that stored `àcmé.test` receive every request for `acme.test`.

`attach` also refuses another tenant's subdomain of a central domain or of the tenant URL domain (`globex.saas.test` for tenant `acme`), which `SubdomainResolver` would send to that tenant.

A lookup you write yourself should do the same: compare the host exactly, and on MySQL give the column a binary collation.

## A tenant's primary domain

A tenant can have several domains. One of them may be its **primary domain**, the host [tenant URLs](/features/tenant-urls) are built on, through `Tenant::primary_domain`. Without one, its URLs use its subdomain. Every attached domain still resolves to the tenant, whichever is primary.

With the `default-tenant` feature, `tenants.primary_domain` holds it, and `TenantRecord` returns it:

```rust
use laravel_rust_tenancy::default_tenant::{self, TenantDomain};

TenantDomain::attach("app.acme.com", "acme").await?;
TenantDomain::attach("www.acme.com", "acme").await?;
TenantDomain::make_primary("app.acme.com", "acme").await?;   // URLs: https://app.acme.com/…

default_tenant::domains_of("acme").await?;                    // both rows, in domain order
TenantDomain::detach("app.acme.com", "acme").await?;          // also clears the primary domain
default_tenant::clear_primary_domain("acme").await?;          // back to the subdomain, domains kept
```

- **`make_primary` only takes one of the tenant's own domains.** Another tenant's domain, or one nobody has attached, fails with `DomainNotAttached` (`422`) and changes nothing.
- **`detach` clears the primary domain in the same transaction**, so a tenant is never left with a primary domain that isn't attached.
- **Two tenants can't share a primary domain.** The column is unique.
- **A primary domain left stale can't reach another tenant.** If a `tenant_domains` row is deleted outside these helpers, the tenant's URLs point at a host that resolves to no tenant. `attach` then refuses that host for any other tenant, with `DomainNotAllowed`, until the stale tenant gets it back or its primary domain is cleared.

There's no foreign key from `tenants.primary_domain` to `tenant_domains`. One would make MySQL refuse to delete a tenant that has a primary domain. Write primary domains through these helpers.

**Run `migrate` when you upgrade**: `default_tenant::migrations()` adds the `primary_domain` column, and `TenantRecord` reads it. Until it exists, finding a tenant fails.

### Redirecting to the primary domain

To serve every page of a tenant from one host, add `RedirectToPrimaryDomain` among the tenant routes, after `InitializeTenancy`, naming your tenant type:

```rust
use laravel::routing::Router;
use laravel_rust_tenancy::default_tenant::{TenantRecord, TenantRecords};
use laravel_rust_tenancy::middleware::{InitializeTenancy, RedirectToPrimaryDomain};
use laravel_rust_tenancy::resolvers::SubdomainResolver;

fn routes(route: &mut Router) {
    route
        .middleware(InitializeTenancy::new(SubdomainResolver::new(), TenantRecords))
        .middleware(RedirectToPrimaryDomain::<TenantRecord>::new().except("/.well-known/"))
        .group(|route| {
            route.get("/dashboard", || async { "Dashboard" });
        });
}
```

| Request | What happens |
|---|---|
| `GET` or `HEAD` on another of the tenant's hosts, or its subdomain | Redirected to the same path and query on the primary domain: `302 Found`, or `301 Moved Permanently` after `.permanent()` |
| Already on the primary domain (any case, trailing dot or port) | Served |
| Any other method (`POST`, `PUT`, `PATCH`, `DELETE`) | Served where it is, so a form's body is never lost to a redirect |
| A path starting with an `.except(prefix)` | Served where it is, such as `/.well-known/` for certificate challenges on every domain |
| A tenant without a primary domain | Served where it is |
| A primary domain the package refuses (a central domain, another tenant's subdomain, not a host name) | Served on the host that resolved the tenant, with a warning logged: a primary domain that can't be used never redirects anywhere else |

The target is built by [`urls::origin`](/features/tenant-urls), the same scheme and port as every tenant URL. Browsers keep a `301` even after the primary domain changes, so use `.permanent()` only for a domain that won't. Outside a tenant scope the middleware fails with `NoTenant`, and with a tenant of another type with `WrongTenantType` (both `500`): it never serves or redirects a request it can't place. It works the same in both modes and on every driver, as it reads only the tenant.

## Behind a proxy

Every resolver and central-domain check (`SubdomainResolver`, `DomainResolver`, `PreventAccessFromCentralDomains`, `EnsureCentral`) reads the host the same way, through `resolvers::request_host`. Use it in your own resolvers too.

**By default the host is the request's `Host` header**, and `X-Forwarded-Host` is ignored, even when the application trusts a proxy. `middleware.trust_proxies(..)` is for the scheme: it makes `X-Forwarded-Proto` count, so URLs, redirects, secure cookies and [signed URLs](/features/signed-urls#behind-a-proxy-that-terminates-https) say `https` behind a proxy that terminates TLS. It also makes the framework's `Request::host()` follow `X-Forwarded-Host`, which many proxies pass through from the client untouched, so the package doesn't use it to choose a tenant.

So **the proxy must pass `Host` through** unchanged:

- **nginx**: `proxy_pass` sends the upstream's address as `Host` unless told otherwise. Set it:

  ```nginx
  location / {
      proxy_pass http://127.0.0.1:8000;
      proxy_set_header Host $host;
      proxy_set_header X-Forwarded-Proto $scheme;
      proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
  }
  ```

- **A load balancer** (AWS's Application Load Balancer, Google Cloud's, DigitalOcean's, Caddy's `reverse_proxy`): they pass the client's `Host` through by default. Don't configure a host rewrite. Trust the balancer's addresses with `trust_proxies(..)` so `X-Forwarded-Proto` counts.
- **Laravel Herd** passes `Host` through. See [Local development with Herd](/guide/local-development-with-herd#https).

A client that reaches the application directly, not through the proxy, can send any `Host`, so keep the application listening where only the proxy reaches it.

### Resolving from the forwarded host

If your proxy rewrites `Host` (to an internal name) and puts the public host in `X-Forwarded-Host`, opt in:

```rust
use laravel_rust_tenancy::{HostSource, TenancyConfig};

config.section_mut::<TenancyConfig>().host_source = HostSource::ForwardedHost;
```

Then the host is the forwarded one, from a proxy the application trusts (from any other address the framework drops the header, and `Host` is used). **Every proxy in front of the application must overwrite `X-Forwarded-Host`**, never pass the client's through; in nginx, `proxy_set_header X-Forwarded-Host $host;`. A request carrying more than one forwarded-host value, in one comma-separated header or several, is refused with `AmbiguousHost` (`400`): a proxy that appends instead of overwriting leaves the client's value first.

See [Resolvers and middleware](./resolvers-and-middleware).
