# Starting from a Laravel starter kit {#starter-kits}

## Introduction

Laravel publishes three Rust starter kits: the default one that `laravel new --rust` makes, a Flux React one with registration, login and password reset, and a Laravel Cloud one. This page takes you from a fresh clone of one to two tenants, `acme` and `globex`, each with its own users signed in on its own subdomain.

It walks through the Flux React starter, because it has the most to change: its auth pages, its Inertia middleware and its users table. The other two need a subset of the same steps, listed [at the end](#the-default-and-cloud-starters).

You don't need the Laravel CLI: every `laravel` command in a starter's README has a `cargo run --` equivalent, used below.

::: danger A central users table signs one account in on every tenant
The starters keep users in one `users` table. Left central, an account that signs up on Acme can sign in on Globex: the package doesn't check membership against a central users table in database-per-tenant mode. Run the installer with `--users`, as below, to give each tenant its own users table, so each account signs in on its own tenant only.
:::

## Which package line suits which starter {#which-package-line}

| Starter | Framework today | Package line |
|---|---|---|
| [`laravel/rust`](https://github.com/laravel/rust), branch `0.x` (`laravel new --rust`) | `laravel-rust` 0.5 | 0.5: add the package and go |
| [`laravel/cloud-starter-laravel-rust`](https://github.com/laravel/cloud-starter-laravel-rust) | `laravel-rust` 0.4 | 0.5, after changing the starter's `laravel-rust` line to `version = "0.5"` |
| [`laravel/laravel-rust-flux-react`](https://github.com/laravel/laravel-rust-flux-react) | `laravel-rust` 0.1 | 0.5, after [three edits](#moving-a-starter-to-framework-0-5) |

On a starter with an older framework, `cargo add laravel-rust-tenancy` picks the 0.5 line, which brings a second copy of the framework, and the first build that uses the package fails with:

```text
note: there are multiple different versions of crate `laravel` in the dependency graph
```

You can stay on 0.1 with `laravel-rust-tenancy = "0.1.0-beta.10"`, which builds against the starter's framework. It has no `tenancy:install`, gets no further releases, and lacks later security fixes: see [Version pairing](/reference/version-pairing#starter-kits). Moving the starter to 0.5 is three edits, so that's the path this page takes.

## Moving a starter to framework 0.5 {#moving-a-starter-to-framework-0-5}

<a id="moving-a-starter-to-framework-0-4"></a>
<a id="moving-a-starter-to-framework-0-3"></a>
<a id="moving-a-starter-to-framework-0-2"></a>

Clone the starter, then make three edits. In `Cargo.toml`, the framework's version:

```toml
laravel-rust = { version = "0.5", features = ["database-postgres", "redis", "sqs"] }
```

In `src/app.rs`, the migrations move to the module level, where 0.2 and later want them:

```rust
laravel::db::migrations!(fn migrations = "database/migrations");

pub fn configure() -> ApplicationBuilder {
    Application::configure()
        .with_migrations(migrations())
        // … the rest as it was
}
```

Without the second edit, the build stops with "declare migrations at module level".

In the starter's users migration, `database/migrations/0001_01_01_000000_create_users_table.rs`, `AnyTransaction` becomes `Transaction`, as 0.3 renamed it (the other two migrations are `tables!()` macros and need no change):

```rust
use laravel::db::Transaction;

pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
```

The starter has no other code that 0.3, 0.4 or 0.5 broke: no `419` handling, no `sqlx`, no `one_of`/`contains` validation rules, no `Ulid`, no `load_where`, no `RequestGuard`, no `JobId` and no `retry_on_lost_connection`. Its login throttle builds a key from `request().ip()`: change that to `ip_network()`, so an IPv6 client can't get a new count from each of its addresses. This move was checked by reading the starter at commit `83ece10` against the framework's upgrade guides; the full walk-through below was run on framework 0.2.

## Adding the package {#adding-the-package}

```bash
cargo add laravel-rust-tenancy
```

That's the only `Cargo.toml` line you need. The starter's `laravel-rust` line is already the framework, and its library is already called `laravel`, so skip the `laravel = { package = "laravel-rust", … }` line the [Installation](./installation) page shows for other applications. The package's default feature is PostgreSQL, which is what the starters use.

## Running the installer {#running-the-installer}

Register the installer's provider in `src/app.rs`, for now:

```rust
Application::configure()
    .with_providers(|providers| {
        providers.add(laravel_rust_tenancy::install::Installer);
    })
    .with_migrations(migrations())
```

Then create the `.env` file, point `DATABASE_URL` at an empty central database (the one that holds the teams and everything else that belongs to no tenant), generate a key, and run the installer with `--users`:

```bash
cp .env.example .env
cargo run -- key:generate
cargo run -- tenancy:install --users
```

It writes, and edits nothing of the starter's:

- `src/tenancy.rs`: the `Team` model, its `Teams` finder and the configuration;
- the central migration for the `teams` table;
- with `--users`, the tenant migration for each tenant's `users` table, registered in `src/tenancy.rs`;
- `.agents/skills/laravel-rust-tenancy/SKILL.md`, the [agent skill](./installation#the-agent-skill), beside the starter's own skills.

It recognises the starter and prints each change below for your files, with the `.env` lines worked out from your `.env`.

### Why the cache store is persistent {#why-the-cache-store-is-persistent}

The starter's password reset keeps its tokens in the default cache store, and its login rate limits count there too. The installer makes that store `tenancy-database`: each tenant's entries are rows in the central `cache` table that the starter's own migration creates, kept apart per tenant. A reset link emailed before a restart or a deploy still works after it, and works on whichever server takes the click. An in-memory store would lose every token on a restart and give each server its own. If the application's default cache store is Redis, the installer picks [`tenancy-redis`](/features/cache#using-redis) instead. Tests, under `APP_ENV=testing`, use the in-memory store.

## Wiring it in {#wiring-it-in}

The starter is a library called `app` with a thin `main.rs`, so the module goes in `src/lib.rs`:

```rust
pub mod tenancy;
```

In `src/app.rs`, take out the `.with_providers(..)` you added, and pass the builder to `tenancy::configure`:

```rust
crate::tenancy::configure(Application::configure())
    .with_migrations(migrations())
    // … the rest as it was
```

## Setting up the environment {#setting-up-the-environment}

Database-per-tenant mode refuses to boot until the framework's database-backed drivers name the central connection, `postgres`. The starter's `.env` already has four of the lines, empty:

```dotenv
SESSION_CONNECTION=postgres
DB_CACHE_CONNECTION=postgres
DB_QUEUE_CONNECTION=postgres
DB_QUEUE_FAILED_CONNECTION=postgres
```

**Change those four where they are.** The first assignment in `.env` is the one that counts, so the same lines added at the end are ignored and the application still refuses to boot. Then add the two it doesn't have, and the tenant databases' prefix:

```dotenv
DB_FEATURE_CONNECTION=postgres
DB_WORKFLOW_CONNECTION=postgres
TENANCY_DATABASE_PREFIX=tenant_
```

See [Pinning central drivers](/database/pinning-central-drivers) for what each line protects.

## Giving each tenant its own users {#giving-each-tenant-its-own-users}

Inside a tenant's routes the default connection is the tenant's, so the starter's `User` model, its validation and its password broker all read the tenant's database. With a `users` table in each tenant's database, nothing in the starter's handlers changes. `tenancy:install --users` has done most of it:

- `database/tenant_migrations/{date}_create_users_table.rs` creates the starter's `users` table in each tenant's database;
- `tenant_migrations()` in `src/tenancy.rs` registers it;
- the configuration declares `users` a tenant table, so the [central-connection rule](/database/tenant-tables#the-central-connection-rule) refuses a query on it that lost its tenant.

One edit is left, which the installer prints: the starter's first migration still creates a central `users` table. `database/migrations/0001_01_01_000000_create_users_table.rs` keeps only `sessions`, which stay central:

```rust
use laravel::db::Transaction;

pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.schema()
        .create("sessions", |table| {
            table.string("id").primary();
            table.big_integer("user_id").nullable().index();
            table.string("ip_address").length(45).nullable();
            table.text("user_agent").nullable();
            table.long_text("payload");
            table.timestamp("last_activity").index();
        })
        .await
}
```

What the installer registered looks like this, with the date it ran:

```rust
pub fn tenant_migrations() -> TenantMigrations {
    TenantMigrations::new().add(
        "2026_12_05_101500_create_users_table",
        laravel_rust_tenancy::tenant_migration!(create_users_table::migrate),
    )
}
```

The same email can now sign up on both tenants, and each account signs in on its own tenant only. [Keeping one central users table](#keeping-one-central-users-table) below covers the other choice, and why it is riskier.

## Routing central and tenant requests {#routing-central-and-tenant-requests}

Replace `src/routes/web.rs`. The welcome page stays central; the auth pages and the dashboard become tenant routes:

```rust
use laravel::auth::{Authenticate, RedirectIfAuthenticated};
use laravel::inertia;
use laravel::prelude::*;
use laravel_rust_tenancy::middleware::{BindSessionToTenant, EnsureCentral, InitializeTenancy};
use laravel_rust_tenancy::resolvers::SubdomainResolver;

use crate::http::handlers::auth::{password_reset_links, password_resets, registrations, sessions};
use crate::http::handlers::{dashboard, welcome};
use crate::http::middleware::HandleInertiaRequests;
use crate::tenancy::Teams;

pub fn routes(route: &mut Router) {
    // localhost: the central application.
    route
        .domain("localhost")
        .middleware(EnsureCentral)
        .middleware(BindSessionToTenant)
        .middleware(inertia::middleware(HandleInertiaRequests))
        .group(|route| {
            route.get("/", welcome::show);
        });

    // acme.localhost, globex.localhost: each team's application.
    route
        .middleware(InitializeTenancy::new(SubdomainResolver::new(), Teams))
        .middleware(BindSessionToTenant)
        .middleware(inertia::middleware(HandleInertiaRequests))
        .group(|route| {
            route.middleware(RedirectIfAuthenticated).group(|route| {
                route.get("/register", registrations::create);
                route.post("/register", registrations::store);

                route.get("/login", sessions::create);
                route.post("/login", sessions::store);

                route.get("/forgot-password", password_reset_links::create);
                route.post("/forgot-password", password_reset_links::store);

                route.get("/reset-password/{token}", password_resets::create);
                route.post("/reset-password", password_resets::store);
            });

            route.middleware(Authenticate).group(|route| {
                route.get("/dashboard", dashboard::show);
                route.post("/logout", sessions::destroy);
            });
        });

    route.fallback(async || laravel::abort(404));
}
```

`InitializeTenancy` finds the team from the subdomain and runs the rest of the request as that team; an unknown team is a `404`. `BindSessionToTenant` ties each session to the tenant it started on, so Acme's session cookie is refused on Globex: see [Sessions](/features/sessions).

**The central group is a `domain` group.** The router refuses the same path in two groups ("`GET /` is registered twice"), unless one of them is on a host. A domain group takes precedence over routes without one, so `localhost/` is the welcome page and every other host falls through to the tenant group. List each central host this way; a domain group adds no route parameters, so the tenant handlers' `Params` are unchanged.

## Moving the Inertia middleware {#moving-the-inertia-middleware}

The starter adds `HandleInertiaRequests` to the whole `web` group in `src/app.rs`. That group runs before `InitializeTenancy`, so its `share()` runs with no tenant: `request.user()` there reads the central database, and nothing tenant-specific can be shared. The routes above add it to each group instead, after the tenant is decided. Take it out of `src/app.rs`:

```rust
.with_middleware(|middleware, _| {
    middleware.web(|web| {
        web.append(example_middleware);
    });
})
```

`share()` now runs as the tenant, so it can read the tenant and its [settings](/features/settings):

```rust
// src/http/middleware/handle_inertia_requests.rs, in share()
let team = laravel_rust_tenancy::tenancy::current_key();
let app_name = match &team {
    Some(_) => laravel_rust_tenancy::settings::app_name().await?,
    None => laravel::config().app.name.clone(),
};

Ok(props! {
    name => app_name,
    team => team,
    // … the starter's auth and status props
})
```

`settings::app_name()` needs the settings table: add `.with_migrations(laravel_rust_tenancy::settings::migrations())` to the builder.

## Creating the teams and trying it out {#creating-the-teams-and-trying-it-out}

Run the central migrations, add the two teams, and create their databases:

```bash
cargo run -- migrate
psql -d app_central -c "INSERT INTO teams (slug, name) VALUES ('acme', 'Acme'), ('globex', 'Globex')"
cargo run -- tenants:create-database --migrate
```

```text
acme: created database tenant_acme; migrated 2026_12_05_101500_create_users_table
globex: created database tenant_globex; migrated 2026_12_05_101500_create_users_table
Prepared 2 tenants, 0 failed.
```

Build the frontend and start the application, with its queue worker for the password reset emails:

```bash
npm install
npm run build
cargo run
```

```bash
cargo run -- queue:work
```

Open `http://acme.localhost:8000/register` and sign up, then `http://globex.localhost:8000/register` and sign up there. Each dashboard shows its own user. Signing in on Acme doesn't sign you in on Globex, Acme's credentials don't work on Globex, and a password reset link from Acme points at `acme.localhost`. `npm run dev` runs the server, the worker and Vite together, as in the starter's README.

The built assets are served from `/build` on every host, so tenants need nothing extra for them.

## Keeping one central users table instead {#keeping-one-central-users-table}

If an account should exist once, for every tenant, run the installer without `--users`, keep the starter's `users` migration as it is, and pin the model to the central connection:

```rust
// src/models/user.rs
#[model(connection = "postgres")]
#[derive(Authenticatable)]
pub struct User {
    // … as the starter has it
}
```

Registration, login and password reset then work on every tenant's subdomain against the one table, and `BindSessionToTenant` still keeps each session on the tenant it started on. But nothing says which tenants a user belongs to: **an account signed up on Acme can sign in on Globex.** The package doesn't yet check membership against a central users table in database-per-tenant mode (`EnsureUserBelongsToTenant` covers single-database mode only), so add your own check after `Authenticate`, or give each tenant its own users as above.

## Updating the starter's tests {#updating-the-starter-s-tests}

The starter's auth tests request `/register`, `/dashboard` and the rest on the central host, so once those are tenant routes they get `404` ("no tenant matches this request"). Run them as a tenant instead: see [Testing](/features/testing).

## The default and Cloud starters {#the-default-and-cloud-starters}

Both have only a welcome page, so they need fewer steps:

- **The default starter** is on framework 0.5 already: add the package, run the installer, wire it in, set up `.env`, and add tenant routes. The `domain` group matters as soon as a tenant route uses `/`.
- **The Cloud starter** is on 0.4 (checked on 22nd December 2026, commit `e1b3e6a`). Change its `laravel-rust` line to `version = "0.5"`, then follow the default starter's steps. It has no code that 0.5 changed.

Neither signs users in, so the users table and the Inertia middleware only matter once you add auth or tenant pages that use Inertia.

## Under the hood

### What was run

This page was run end to end on the Flux React starter (commit `83ece10`, moved to framework 0.2) against PostgreSQL, and the routing, environment and installer steps on the default (`1f0686d`) and Cloud (`12cf9c6`) starters, with package 0.2. On 0.5, `scripts/install-check.sh postgres starter` repeats the default starter's run (tag `v0.5.0`), in CI too: it clones the starter at a pinned commit, runs `tenancy:install`, makes the edits it prints, and serves a central and a tenant route on `/`.

### What the session and password reset do {#session-and-password-reset}

- A session cookie from Acme sent to Globex or to the central host gets `403`, and `BindSessionToTenant` invalidates that session, so it is signed out on Acme too.
- The password broker keeps reset tokens in the default cache store, which the installer makes `tenancy-database` ([why](#why-the-cache-store-is-persistent)). A token made on Acme doesn't work on Globex, and a reset requested before a server restart completes after it: that was run on the Flux React starter, restarting the server between the email and the reset.
- A reset link is built from the request's host, so it points at the tenant's subdomain. The email's header link uses `APP_URL`, the central host. A successful reset deletes the user's stored sessions, as the framework documents.
