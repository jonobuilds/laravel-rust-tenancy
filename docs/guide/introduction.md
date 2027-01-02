# Introduction

## Meet laravel-rust-tenancy

`laravel-rust-tenancy` adds multi-tenancy to a [Laravel Rust](https://laravel.com/rust/docs) application. One application serves many customers, called tenants, and each tenant's data stays its own.

Each tenant gets its own database, on PostgreSQL, MySQL or SQLite. A request to `acme.example.com` runs against Acme's database, and a request to `globex.example.com` runs against Globex's. The same goes for queued jobs, console commands and scheduled tasks. Cache, files, sessions, broadcasting, search indexes and log files can be kept per tenant too.

You'd want it when you're building a SaaS application where each customer should see only their own data, and you'd rather the database kept them apart than a `WHERE team_id = ?` you might forget.

## What it looks like

```rust
routing.web(|route| {
    route
        .middleware(InitializeTenancy::new(SubdomainResolver::new(), Teams))
        .group(|route| {
            route.get("/projects", projects);
        });
});

async fn projects() -> laravel::Result<String> {
    let projects = Project::for_tenant()?.get().await?;
    // ...
}
```

`InitializeTenancy` reads the tenant from the subdomain (`acme` from `acme.example.com`) and runs the rest of the request as that tenant. `Project::for_tenant()` then queries Acme's own database. A request for a tenant that doesn't exist gets a `404`.

The [Quick start](./quick-start) builds this application from an empty project.

## Failing closed

The package **fails closed**: when it can't be sure which tenant some work belongs to, it stops with an error instead of guessing.

- Tenant code that runs with no tenant set errors. It never falls back to the central database.
- A tenant connection used outside its tenant's scope is refused when the query runs.
- An unsafe configuration stops the application from booting, with a message that says what to fix.

Some ordinary-looking code errors because of this, such as a streamed response body or a spawned task. [How isolation works](./how-isolation-works#essentials) lists each case and the fix.

## Choosing a database {#drivers-and-modes}

| | PostgreSQL | MySQL | SQLite |
|---|---|---|---|
| **Database per tenant** | Supported. With [a role per tenant](/database/postgresql#a-postgresql-role-per-tenant), the server enforces the boundary | Supported with [a user per tenant](/database/mysql#a-mysql-user-per-tenant). Experimental without | Experimental |
| **Schema per tenant** | [Supported](/database/tenant-schemas), beside tenants with databases | No | No |
| **Single database** | Supported with [row-level security](/database/row-level-security). Experimental without | Experimental | Experimental |

**Database per tenant** gives each tenant its own database. Inside a tenant's scope, the default connection is the tenant's, and every query on a tenant connection is checked when it runs. Use this mode.

**Schema per tenant** is the same mode on PostgreSQL, with a schema in the central database in place of a tenant's own database. You choose for each tenant. See [Schema per tenant](/database/tenant-schemas).

**Single database** keeps every tenant in shared tables with a tenant column. Reads are scoped only where you use `for_tenant()`, and writes are checked by a best-effort guard. See [Single-database mode](/single-database).

### Who enforces the boundary

There are two kinds of isolation, and the difference matters if a tenant's request ever runs SQL you didn't write, through one SQL injection, say.

- **Database-enforced.** The database server itself refuses to let a tenant's connection reach another tenant's data, whatever SQL it's sent. You get this on PostgreSQL with [a role per tenant](/database/postgresql#a-postgresql-role-per-tenant), and on MySQL with [a user per tenant](/database/mysql#a-mysql-user-per-tenant).
- **Application-level.** The package protects every query that goes through it, every model and builder query included, and refuses the raw SQL it recognises as reaching another tenant. It can't prove that a raw query stays inside its tenant.

On PostgreSQL without a role per tenant, the server still keeps each tenant's reads and writes in its own database. Server-wide statements, such as altering another tenant's database, aren't bound the same way: the package refuses them as a backstop, not a boundary. See [What a tenant connection's role can do](/database/postgresql#what-a-tenant-connection-s-role-can-do).

Each driver's page says what it needs and where its limits are: [PostgreSQL](/database/postgresql), [MySQL](/database/mysql), [SQLite](/database/sqlite).

## About this package

`laravel-rust-tenancy` is an unofficial package, not affiliated with or endorsed by Laravel. It's in beta, and each release supports exactly one version of `laravel-rust`: see [Version pairing](/reference/version-pairing).

## Where to go next

- [Installation](./installation): the requirements and the lines for `Cargo.toml`.
- [Quick start](./quick-start): a working application with two tenants.
- [How isolation works](./how-isolation-works): read its [Essentials](./how-isolation-works#essentials) before you write tenant code.
- [The example app](https://github.com/jonobuilds/laravel-rust-tenancy/tree/main/examples/saas): a complete, runnable version of the quick start, with signups, settings and a per-tenant cache.

The design is in [SPEC.md](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/SPEC.md), and findings from the framework's source in [NOTES.md](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/NOTES.md).
