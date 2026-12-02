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
