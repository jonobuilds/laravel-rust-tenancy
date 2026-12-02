# Local development with Herd

[Laravel Herd](https://herd.laravel.com) serves Laravel Rust applications as well as PHP ones: it runs the app with `cargo run` when a request first arrives, and proxies `*.test` hosts to it. This page is what we observed running the [example app](https://github.com/jonobuilds/laravel-rust-tenancy/tree/main/examples/saas) behind Herd 2.3 at `saas.test`, with tenants at `acme.saas.test` and `globex.saas.test`.

## Set it up

1. **Link the application**, from its own directory, so Herd serves it at `saas.test`:

   ```bash
   cd examples/saas
   herd link saas
   ```

   Herd serves every subdomain of a linked site too, so `acme.saas.test` and `globex.saas.test` reach the same app with no extra configuration.

2. **Point the `.env` at Herd's PostgreSQL** and make `saas.test` the central domain. For the example:

   ```ini
   APP_URL=http://saas.test
   APP_KEY=   # `cargo run -- key:generate`; signed URLs need it
   DATABASE_URL=postgres://tenancy_test@127.0.0.1:5432/tenancy_example
   TENANCY_DATABASE_PREFIX=example_tenant_
   TENANCY_CENTRAL_DOMAINS=saas.test
   ```

   The example has its own central database, `tenancy_example`, and its own prefix, `example_tenant_`, so its tenants are `example_tenant_acme` and so on. Keep them apart from any other application's databases on the same server, and from the package's test databases (`tenancy_test_…`), which the test suites drop. The role needs `LOGIN CREATEDB`; create the central database once with `createdb -h 127.0.0.1 -U tenancy_test tenancy_example`.

   Copy the rest from `.env.example`: database-per-tenant mode won't boot without the central connection settings it lists.

3. **Create the central database, migrate, and provision the tenants.** Herd starts the app, but runs no migrations:

   ```bash
   cargo run -- migrate
   cargo run -- tenants:create-database --migrate
   ```

4. **Open `http://saas.test`.** The landing page links to `http://acme.saas.test/projects` and `http://globex.saas.test/projects`, and the signup route creates and provisions new teams at `<slug>.saas.test`.

## What the application receives

- **The `Host` header is passed through unchanged**: `saas.test`, `acme.saas.test` and `globex.saas.test` reach the app as they are, so `SubdomainResolver` resolves `acme.saas.test` to `acme` with the central domain set to `saas.test`.
- Herd adds **`X-Real-IP`**, and **`X-Forwarded-For`, `X-Forwarded-Proto` and `X-Forwarded-Host`**. The framework drops the `X-Forwarded-*` headers before your code sees them, because it trusts no proxy until you tell it to (see [HTTPS](#https)). Requests come from `127.0.0.1`.
- The package chooses the tenant from the `Host` header, never from `X-Forwarded-Host`, whether or not Herd is trusted. Herd's nginx sets `proxy_set_header Host $host;`, so that's the host the browser asked for.
- Herd's nginx answers hosts it doesn't serve with its own `404`, so they never reach the app.
- **`www.saas.test` reaches the app too**, as a subdomain like any other. `www` is one of the package's [reserved keys](/database/creating-and-removing-tenants#reserved-keys), so it never resolves as a tenant: it's a `404`. Add it to `TENANCY_CENTRAL_DOMAINS` if you want it central.

## Trusted hosts

- With `APP_ENV=local` the framework's `TrustHosts` checks nothing.
- With `APP_ENV=production`, it trusts `APP_URL`'s host and its subdomains. `APP_URL=http://saas.test` is enough for `saas.test` and every tenant subdomain; any other host gets `400` from the app. Tenants on custom domains need `middleware.trust_hosts(..)`, as in production; see [Custom domains](/features/custom-domains).

## HTTPS

`herd secure saas` issues a locally trusted certificate for **`saas.test` and `*.saas.test`**, so tenant subdomains work over HTTPS too, and plain HTTP gets a `301` to HTTPS.

Herd terminates TLS in nginx and talks to the app over plain HTTP from `127.0.0.1`, with `X-Forwarded-Proto: https`. The framework ignores that header from a proxy it doesn't trust, so until you trust Herd the app sees every request as HTTP. Set `APP_URL=https://saas.test` when the site is secured, so URLs the application builds from `APP_URL` use `https`, and **trust Herd's proxy**, which is the framework's supported way:

```rust
.with_middleware(|middleware, _config| {
    middleware.trust_proxies(["127.0.0.1"]);
})
```

The example app does this when `TRUSTED_PROXIES=127.0.0.1` is in its `.env`. Trust `127.0.0.1` only where the app listens on the loopback address behind Herd; in production, trust your load balancer's addresses instead.

Trusting the proxy is for the scheme. It doesn't change which tenant a request is for: the package reads the `Host` header, which Herd passes through. Leave `TenancyConfig::host_source` at its default. In production the proxy must pass `Host` through as Herd does; see [Behind a proxy](/features/custom-domains#behind-a-proxy) for nginx and load balancers.

### Tenant signed URLs over HTTPS

This is what we observed with the example's `/share` and `/shared` routes at `https://acme.saas.test`, an `https` `APP_URL` and an `APP_KEY` set:

| | Herd not trusted | `TRUSTED_PROXIES=127.0.0.1` |
|---|---|---|
| The link `/share` signs | `http://acme.saas.test/shared?_tenant=acme&signature=…` | `https://acme.saas.test/shared?_tenant=acme&signature=…` |
| Opening it | `200`, after Herd's `301` from `http` to `https` | `200` |
| The other kind of link | an `https` link fails with `403` | an `http` link, signed before, fails with `403` |
| The link on `globex.saas.test` | `403` | `403` |

Either way a link works only for the tenant it was signed for. Trusting the proxy makes links say `https` and saves the redirect; links signed before the change stop working. See [Signed URLs](/features/signed-urls#behind-a-proxy-that-terminates-https).

`herd unsecure saas` goes back to HTTP.

## Rebuilds

- **Herd doesn't watch your files.** After a change, the running app keeps serving the old build. Restart it with `herd processes:stop app`; the next request starts it again with `cargo run`, which rebuilds first.
- **A short rebuild holds the request**: the browser waits a few seconds, then gets the page.
- **A long build**, such as the first one or one after `cargo clean`, shows Herd's **"saas is starting."** page with the compiler's output, served with status `503`, which reloads itself once the app is up. That's the same status the package gives a tenant that isn't [ready](/database/creating-and-removing-tenants#not-ready-tenants), so look at the page, not only the status.
- `herd processes` shows whether the app is running, and `herd processes:output app` shows its output.
- Herd's own help says it stops an app that has had no requests for a few minutes; the next request starts it again.

## When it won't start

- **A missing or incomplete `.env`.** In database-per-tenant mode the package's boot check refuses to start the app until the framework's database-backed drivers name the central connection. Herd shows its **"saas could not start."** page (status `500`) with the app's output, including the boot check's message: `booting laravel_rust_tenancy::provider::TenancyServiceProvider failed: database-per-tenant mode needs these framework drivers pinned to a central connection…`, followed by each missing setting. Copy them from `.env.example` and reload.
- **The repository root.** If `~/Herd` is a parked directory and this repository is in it, Herd also serves the repository itself at `laravel-rust-tenancy.test`, and shows "could not start" there with `error: a bin target must be available for cargo run`. That's expected: the repository root is the package, a library with no binary. Serve the example, `examples/saas`, instead.
