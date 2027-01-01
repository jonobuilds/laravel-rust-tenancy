---
name: laravel-rust-tenancy
description: Writes multi-tenant code with laravel-rust-tenancy, a database per tenant. Use when adding tenant or central routes, tenant models and migrations, jobs, workflows, streamed responses or spawned tasks that touch tenant data, users and sessions on tenant domains, the cache, or `tenants:*` commands.
---

<!-- Written by `tenancy:install` from laravel-rust-tenancy {version}. Edit freely; it's never overwritten. -->

# Multi-tenancy (laravel-rust-tenancy {version})

Each tenant is a row in a central table, found by its key (`src/tenancy.rs`), with its own database. Requests on a tenant's host run in that tenant's scope, where the default connection is the tenant's. Everything here fails closed: code that loses its tenant gets an error, not the central database. Full documentation: https://jonobuilds.github.io/laravel-rust-tenancy/

## Routes

- Tenant routes go in a group with `InitializeTenancy` then `BindSessionToTenant`; central routes in a group with `EnsureCentral` then `BindSessionToTenant`. Authentication comes after both.
- A path used by both, such as `/`, needs the central group on its host: `route.domain("example.com")`. The router refuses the same path twice otherwise.
- Add `inertia::middleware(HandleInertiaRequests)` to each group, after the tenancy middleware, never to the whole `web` group: there it runs before the tenant is known.

```rust
route
    .middleware(InitializeTenancy::new(SubdomainResolver::new(), Teams))
    .middleware(BindSessionToTenant)
    .middleware(inertia::middleware(HandleInertiaRequests))
    .group(|route| {
        route.middleware(Authenticate).group(|route| {
            route.get("/dashboard", dashboard::show);
        });
    });
```

## Tenant data

- Declare tenant models with `tenant_model!(Project)` and query them with `Project::for_tenant()?`, which fails outside a tenant and can't reach the central database.
- Tenant migrations live in `database/tenant_migrations/` and are registered in `tenant_migrations()` in `src/tenancy.rs`; write one with `cargo run -- make:tenant-migration create_projects_table`, and run them with `cargo run -- tenants:migrate`. Central migrations stay in `database/migrations/` and run with `migrate`.
- Never give a central table the same name as a tenant table. Tables reached only through raw SQL go in `TenancyConfig::tenant_tables`.
- Validation `unique`/`exists` and route model binding run on the tenant's connection inside the scope; nothing extra is needed.

## Leaving the request

The scope doesn't follow work that leaves the handler:

- Streamed bodies (`Streamed`, `JsonStream`, `EventStream`, `Download::stream`): wrap in `tenancy::stream(..)`.
- AI agents: `laravel_rust_tenancy::ai::stream(prompt)` in place of `prompt.stream()` or `prompt.broadcast(..)`, which lose the tenant (needs the package's `ai` feature). An awaited prompt keeps it. The conversation tables go in a tenant migration.
- Spawned tasks: `tenancy::spawn(..)`, never `tokio::spawn` or `laravel::task::spawn`.
- Jobs: give tenant jobs a `JobTenant` field and the `TenantAware` job middleware, and carry `TenantRef<M>`, not model fields.
- Workflows: give tenant workflows a `JobTenant` field, wrap each step's work in `workflows::as_tenant(&self.tenant, &Teams, async { .. })`, start and resume outside `db::transaction`, and build links with `workflows::resume_url` / `workflows::webhook_url`. Central workflow code runs inside `tenancy::central` (its links: `workflows::central_resume_url`); with no scope at all the store refuses. Don't name an attribute `tenant` or `tenancy.segment`. See https://jonobuilds.github.io/laravel-rust-tenancy/features/workflows
- Language: `lang::set_locale` inside a tenant's scope ends with it. Set a tenant's language in a middleware after `InitializeTenancy`, or first thing inside `tenancy::run` or a job.
- Read the tenant with `tenancy::current_key()` or `tenancy::current::<Team>()`, never from the `tenant` context value.

```rust
async fn export() -> Streamed {
    Streamed::new(tenancy::stream(stream! {
        // Runs as the tenant, on its connection, on every poll.
        yield "rows".to_owned();
    }))
}

let handle = tenancy::spawn(async move { rebuild_search_index().await });
```

## Central data from tenant code

- Pin central models to the central connection: `#[model(connection = "postgres")]`.
- For anything else, `tenancy::central(async { .. }).await` runs a block on the central side.
- Per-tenant settings (app name, mail sender, anything that would be config): `settings::get`, `settings::set`, `settings::app_name()`, inside the scope.

## Users and sessions

- Users belong in each tenant's database (`tenancy:install --users`): the same email can sign up on two tenants, and each account signs in on its own tenant only.
- A central users table means one account signs in on every tenant: the package doesn't check membership in database-per-tenant mode.
- `BindSessionToTenant` refuses a session from another tenant with `403`. Sessions are stored centrally (`SESSION_CONNECTION`).
- API routes with `stateful_api()` need `BindSessionToTenant` too; the application refuses to boot without it. Requests with a bearer token pass through it.
- Personal access tokens (`laravel::auth::tokens_table!()`) and two-factor columns go in a tenant migration. Prune tokens with `tenants:run auth:prune-tokens`.
- `impersonation::consume` asks for no two-factor code. `handoff::consume` does, unless the token was made with `two_factor_confirmed()`.
- Laravel limits login attempts itself, per tenant: don't count them with `rate_limit`.

## Cache

- Build rate-limit keys from `request.ip_network()`, not `request.ip()`.
- The default store is per tenant (`tenancy-database` or `tenancy-redis`): password reset tokens, rate limits and locks are kept apart per tenant and survive a restart. Tests use the in-memory store.
- Inside a tenant, `flush` is refused; flush from central code. For another store, wrap it: `TenantCache::store("redis")?`.

## Commands

- `tenants:create-database --migrate`: provision every tenant that has no database yet.
- `tenants:migrate`, `tenants:seed`: for every tenant, `--tenant=acme` for one, or `--skip-tenant=acme` for the others.
- `tenants:run COMMAND -- ARGS`: one of your own commands, registered with `TenantCommands`, in each tenant's scope.
- `tenants:list`, `tenants:doctor`: what exists, and what's wrong (such as a tenant table that also exists centrally).

## Testing

Use the package's `testing` feature in dev-dependencies: `testing::as_tenant` runs a test as a tenant, `testing::with_tenant_database` gives it a database. Tenant routes need the tenant's host; a request to the central host gets `404`. https://jonobuilds.github.io/laravel-rust-tenancy/features/testing

## More

- How isolation works, and its Essentials: https://jonobuilds.github.io/laravel-rust-tenancy/guide/how-isolation-works
- Starting from a starter kit: https://jonobuilds.github.io/laravel-rust-tenancy/guide/starter-kits
- Errors and what they mean: https://jonobuilds.github.io/laravel-rust-tenancy/reference/errors
