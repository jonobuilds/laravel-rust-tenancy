# Local development with Herd

## Introduction

[Laravel Herd](https://herd.laravel.com) serves Laravel Rust applications as well as PHP ones. It starts your app with `cargo run` when the first request arrives, and proxies `*.test` hosts to it. Every subdomain of a linked site reaches the same app, so tenant subdomains work with no extra setup.

This page walks through serving the [example app](https://github.com/jonobuilds/laravel-rust-tenancy/tree/main/examples/saas) at `saas.test`, with tenants at `acme.saas.test` and `globex.saas.test`. The same steps work for your own application: swap in its directory, site name and database.

## Serving the example app {#set-it-up}

1. **Link the application** from its own directory, so Herd serves it at `saas.test`:

   ```bash
   cd examples/saas
   herd link saas
   ```

   Herd serves every subdomain of a linked site too, so `acme.saas.test` and `globex.saas.test` reach the same app.

2. **Create the central database.** The example uses Herd's PostgreSQL, with a role that has `LOGIN CREATEDB`, and a central database of its own, `tenancy_example`:

   ```bash
   psql -h 127.0.0.1 -U tenancy_test -d postgres -c "CREATE DATABASE tenancy_example"
   ```

   Herd puts `psql` on your `PATH`, but not `createdb`.

3. **Write the `.env`.** Copy `.env.example`, then point it at Herd's PostgreSQL and make `saas.test` the central domain:

   ```dotenv
   APP_URL=http://saas.test
   APP_KEY=   # `cargo run -- key:generate`; signed URLs need it
   DATABASE_URL=postgres://tenancy_test@127.0.0.1:5432/tenancy_example
   TENANCY_DATABASE_PREFIX=example_tenant_
   TENANCY_CENTRAL_DOMAINS=saas.test
   ```

   Keep the rest of `.env.example`: database-per-tenant mode won't boot without the central connection settings it lists (see [Pinning central drivers](/database/pinning-central-drivers)).

   The prefix `example_tenant_` names the tenants' databases `example_tenant_acme` and so on. Keep them apart from any other application's databases on the same server, and from the package's test databases (`tenancy_test_…`), which the test suites drop.

4. **Migrate and provision the tenants.** Herd starts the app, but runs no migrations:

   ```bash
   cargo run -- migrate
   cargo run -- tenants:create-database --migrate
   ```

5. **Open `http://saas.test`.** The landing page links to `http://acme.saas.test/projects` and `http://globex.saas.test/projects`, and the signup route creates and provisions new teams at `<slug>.saas.test`.

## Serving it over HTTPS {#https}

```bash
herd secure saas
```

This issues a locally trusted certificate for **`saas.test` and `*.saas.test`**, so tenant subdomains work over HTTPS too, and plain HTTP gets a `301` to HTTPS. `herd unsecure saas` goes back to HTTP.

Then set `APP_URL=https://saas.test`, so URLs the application builds from `APP_URL` use `https`, and trust Herd's proxy:

```rust
.with_middleware(|middleware, _config| {
    middleware.trust_proxies(["127.0.0.1"]);
})
```

The example app does this when `TRUSTED_PROXIES=127.0.0.1` is in its `.env`.

Herd ends TLS in nginx and talks to the app over plain HTTP from `127.0.0.1`, with `X-Forwarded-Proto: https`. The framework ignores that header from a proxy it doesn't trust, so until you trust Herd the app sees every request as HTTP. Trusting the proxy is the framework's supported way to fix that.

Trust `127.0.0.1` only where the app listens on the loopback address behind Herd. In production, trust your load balancer's addresses instead.

Trusting the proxy changes the scheme, not the tenant. The package reads the tenant from the `Host` header, which Herd passes through, so leave `TenancyConfig::host_source` at its default. In production the proxy must pass `Host` through as Herd does: see [Behind a proxy](/features/custom-domains#behind-a-proxy) for nginx and load balancers.

### Tenant signed URLs over HTTPS

Here is what the example's `/share` and `/shared` routes do at `https://acme.saas.test`, with an `https` `APP_URL` and an `APP_KEY` set:

| | Herd not trusted | `TRUSTED_PROXIES=127.0.0.1` |
|---|---|---|
| The link `/share` signs | `http://acme.saas.test/shared?_tenant=acme&signature=…` | `https://acme.saas.test/shared?_tenant=acme&signature=…` |
| Opening it | `200`, after Herd's `301` from `http` to `https` | `200` |
| The other kind of link | an `https` link fails with `403` | an `http` link, signed before, fails with `403` |
| The link on `globex.saas.test` | `403` | `403` |

Either way, a link works only for the tenant it was signed for. Trusting the proxy makes links say `https` and saves the redirect, but links signed before the change stop working. See [Signed URLs](/features/signed-urls#behind-a-proxy-that-terminates-https).

## Picking up code changes {#rebuilds}

```bash
herd processes:stop app
```

**Herd doesn't watch your files.** After a change, the running app keeps serving the old build. Stop it as above, and the next request starts it again with `cargo run`, which rebuilds first.

- **A short rebuild holds the request**: the browser waits a few seconds, then gets the page.
- **A long build**, such as the first one or one after `cargo clean`, shows Herd's **"saas is starting."** page with the compiler's output. It's served with status `503` and reloads itself once the app is up. That's the same status the package gives a tenant that isn't [ready](/database/creating-and-removing-tenants#not-ready-tenants), so look at the page, not only the status.
- `herd processes` shows whether the app is running, and `herd processes:output app` shows its output.
- Herd's own help says it stops an app that has had no requests for a few minutes. The next request starts it again.

## How requests reach the app {#what-the-application-receives}

This is what we observed running the example app behind Herd 2.3.

- **The `Host` header is passed through unchanged.** `saas.test`, `acme.saas.test` and `globex.saas.test` reach the app as they are, so with the central domain set to `saas.test`, `SubdomainResolver` resolves `acme.saas.test` to `acme`.
- Herd adds **`X-Real-IP`**, and **`X-Forwarded-For`, `X-Forwarded-Proto` and `X-Forwarded-Host`**. The framework drops the `X-Forwarded-*` headers before your code sees them, because it trusts no proxy until you tell it to (see [Serving it over HTTPS](#https)). Requests come from `127.0.0.1`.
- The package chooses the tenant from the `Host` header, never from `X-Forwarded-Host`, whether or not Herd is trusted. Herd's nginx sets `proxy_set_header Host $host;`, so that's the host the browser asked for.
- Herd's nginx answers hosts it doesn't serve with its own `404`, so they never reach the app.
- **`www.saas.test` reaches the app too**, as a subdomain like any other. `www` is one of the package's [reserved keys](/database/creating-and-removing-tenants#reserved-keys), so it never resolves as a tenant: it's a `404`. Add it to `TENANCY_CENTRAL_DOMAINS` if you want it central.

## Trusting hosts {#trusted-hosts}

- With `APP_ENV=local`, the framework's `TrustHosts` checks nothing.
- With `APP_ENV=production`, it trusts `APP_URL`'s host and its subdomains. `APP_URL=http://saas.test` is enough for `saas.test` and every tenant subdomain, and any other host gets `400` from the app. Tenants on custom domains need `middleware.trust_hosts(..)`, as in production: see [Custom domains](/features/custom-domains).

## Fixing an app that won't start {#when-it-won-t-start}

**A missing or incomplete `.env`.** In database-per-tenant mode, the package's boot check refuses to start the app until the framework's database-backed drivers name the central connection. Herd shows its **"saas could not start."** page (status `500`) with the app's output, including the boot check's message and each missing setting:

```text
booting laravel_rust_tenancy::provider::TenancyServiceProvider failed: database-per-tenant mode needs these framework drivers pinned to a central connection…
```

Copy the missing settings from `.env.example` and reload.

**The repository root.** If `~/Herd` is a parked directory and this repository is in it, Herd also serves the repository itself at `laravel-rust-tenancy.test`, and shows "could not start" there with `error: a bin target must be available for cargo run`. That's expected: the repository root is the package, a library with no binary. Serve the example, `examples/saas`, instead.
