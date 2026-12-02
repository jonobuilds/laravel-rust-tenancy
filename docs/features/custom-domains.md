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

See [Resolvers and middleware](./resolvers-and-middleware).
