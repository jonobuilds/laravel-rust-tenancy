# Signed URLs

Laravel's URL signature covers the scheme, host, path and query, so a signed URL is tied to its tenant only when the tenant is in the URL (subdomain, domain or path resolution). With `HeaderResolver`, **a URL signed for one tenant opens the same route for another**. Sign tenant URLs with `signed::signed_route` (or `signed::temporary_signed_route`), which signs the tenant key into a `_tenant` query parameter, and protect the route with `ValidateTenantSignature` after `InitializeTenancy`. It checks the signature itself and returns `403` when `_tenant` is missing or isn't the resolved tenant:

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
