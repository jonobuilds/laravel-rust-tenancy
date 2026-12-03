# Signed URLs

Laravel's URL signature covers the scheme, host, path and query, so a signed URL is tied to its tenant only when the tenant is in the URL (subdomain, domain, path or query resolution). With `HeaderResolver`, **a URL signed for one tenant opens the same route for another**. Sign tenant URLs with `signed::signed_route` (or `signed::temporary_signed_route`), which signs the tenant key into a `_tenant` query parameter, and protect the route with `ValidateTenantSignature` after `InitializeTenancy`. It checks the signature itself and returns `403` when `_tenant` is missing or isn't the resolved tenant:

```rust
route.middleware(ValidateTenantSignature).group(|route| {
    route.get("/invoices/{invoice}", invoices::download);
});

let url = signed::signed_route(invoices::download, [("invoice", "42")])?;
```

Don't list `_tenant` in `app.signed_url_ignore`: the middleware refuses to run if you do.

::: warning `HeaderResolver` trusts a header the client chooses.
See [its warning](./resolvers-and-middleware#headerresolver).
:::

## Behind a proxy that terminates HTTPS

The signature covers the scheme, and the framework signs and checks URLs with the scheme and host the request arrived with. Behind a load balancer or proxy that terminates TLS, such as Laravel Herd after `herd secure`, the application receives plain HTTP. The proxy says the request came over HTTPS in `X-Forwarded-Proto`, but **the framework drops `X-Forwarded-*` headers from proxies it doesn't trust**, so until you trust the proxy:

- URLs signed during a request say `http://`. They still verify, because the request that follows them is read as HTTP too, but the browser takes a redirect to HTTPS on the way.
- A URL signed for `https://` (by a process that trusts the proxy, or with an `https` `APP_URL` outside a request) fails its check with `403`.

The framework's way to fix it is to trust the proxy, as its deployment guide says for load balancers:

```rust
.with_middleware(|middleware, _config| {
    middleware.trust_proxies(["10.0.0.0/8"]); // your load balancer's addresses
})
```

Then signed URLs say `https://` and verify. Links signed before the change, with `http://`, stop verifying. Locally behind Herd the proxy is `127.0.0.1`; see [Local development with Herd](/guide/local-development-with-herd#https). The example app reads the list from `TRUSTED_PROXIES`. Trusting a proxy doesn't change which tenant a request is for: the package reads the `Host` header, so the proxy must pass it through. See [Behind a proxy](/features/custom-domains#behind-a-proxy).

Outside a request (a queued job, a command), the framework signs with `APP_URL`'s scheme and host. With subdomain or domain tenants that host is the central one, not the tenant's, so sign tenant URLs during a tenant's request.
