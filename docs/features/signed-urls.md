# Signed URLs

## Introduction

A signed URL is a link nobody can alter: an invoice download, an unsubscribe link, an invitation. Laravel's signature covers the URL's scheme, host, path and query, so a signed URL is tied to its tenant only when the tenant is in the URL, as with subdomain, domain, path or query resolution.

With `HeaderResolver`, the tenant isn't in the URL, so **a URL signed for one tenant opens the same route for another**. Tenant-signed URLs close that gap: they sign the tenant's key into the URL, and a middleware accepts them only on that tenant. They work with every resolver, so you can use them everywhere.

## Signing a URL for the current tenant {#signing-a-url-for-the-current-tenant}

Protect the route with `ValidateTenantSignature`, after `InitializeTenancy`:

```rust
use laravel_rust_tenancy::signed::ValidateTenantSignature;

// Inside the tenant routes' group, after InitializeTenancy:
route.middleware(ValidateTenantSignature).group(|route| {
    route.get("/invoices/{invoice}", invoices::download);
});
```

Then sign the URL inside a tenant scope, such as a tenant route's handler:

```rust
use laravel::time::ToSpan;
use laravel_rust_tenancy::signed;

let url = signed::signed_route(invoices::download, [("invoice", "42")])?;

// Or one that stops working after 30 minutes:
let url = signed::temporary_signed_route(invoices::download, 30.minutes(), [("invoice", "42")])?;
```

`signed_route` and `temporary_signed_route` sign the current tenant's key into a `_tenant` query parameter. Outside a tenant scope they fail with `NoTenant`, and a parameter of your own named `_tenant` is refused.

`ValidateTenantSignature` checks the signature itself, so the route doesn't need the framework's `ValidateSignature` too. It responds `403` when the signature is invalid or expired, and when `_tenant` is missing or isn't the resolved tenant.

Don't list `_tenant` in `app.signed_url_ignore`: that would let a client change it, so the middleware refuses to run if you do. [Errors](/reference/errors) lists each failure by name.

::: warning `HeaderResolver` trusts a header the client chooses.
A tenant-signed URL stops a link being reused for another tenant, but any client can still name any tenant in the header. Read [its warning](/features/resolvers-and-middleware#headerresolver) before you use it.
:::

## Signing from a job or command {#signing-from-a-job-or-command}

Outside a request, the framework signs with `APP_URL`'s scheme and host. With subdomain or domain tenants, that host is the central one, not the tenant's.

So sign tenant URLs during a tenant's request, or use `urls::signed_route`, which builds a tenant-signed URL on the tenant's own host for a route in a domain group: see [Signing a tenant's URLs](/features/tenant-urls#signed).

## Behind a proxy that terminates HTTPS {#behind-a-proxy-that-terminates-https}

```rust
// src/app.rs, in Application::configure():
.with_middleware(|middleware, _config| {
    middleware.trust_proxies(["10.0.0.0/8"]); // your load balancer's addresses
})
```

The signature covers the scheme, and the framework signs and checks URLs with the scheme and host the request arrived with. Behind a load balancer or proxy that terminates TLS, such as Laravel Herd after `herd secure`, the application receives plain HTTP.

The proxy says the request came over HTTPS in `X-Forwarded-Proto`, but **the framework drops `X-Forwarded-*` headers from proxies it doesn't trust**. Until you trust the proxy:

- URLs signed during a request say `http://`. They still verify, because the request that follows them is read as HTTP too, but the browser takes a redirect to HTTPS on the way.
- A URL signed for `https://` (by a process that trusts the proxy, or with an `https` `APP_URL` outside a request) fails its check with `403`.

Trusting the proxy, as the framework's deployment guide says for load balancers, fixes both: signed URLs then say `https://` and verify. Links signed before the change, with `http://`, stop verifying.

Locally behind Herd, the proxy is `127.0.0.1`; see [Local development with Herd](/guide/local-development-with-herd#https). The example app reads the list from `TRUSTED_PROXIES`.

Trusting a proxy doesn't change which tenant a request is for: the package reads the `Host` header, so the proxy must pass it through. See [Behind a proxy](/features/custom-domains#behind-a-proxy).
