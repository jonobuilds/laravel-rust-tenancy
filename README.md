# laravel-tenancy

Multi-tenancy for [Laravel Rust](https://laravel.com/rust/docs) (`laravel-rust` 0.1.2, beta).

Working title, unreleased, in development. The package **fails closed**: when no tenant is set, tenant-scoped work errors instead of running unscoped. The full design is in [SPEC.md](SPEC.md), and findings from the framework source are in [NOTES.md](NOTES.md).

## Status

| Milestone | State |
|---|---|
| 1. Tenant scope, config, errors, key validation | Done |
| 2. Resolvers and middleware | Done |
| 3. Database per tenant: connections, boot check, database manager, tenant migrator | Done |
| 4. Queued jobs | Done |
| 5–7. Console commands, single-database mode, example app | Not started |

## Requirements

- Rust 1.99 or newer
- `laravel-rust` pinned to `=0.1.2`
- PostgreSQL, for database-per-tenant mode in v0.1

## Essentials

```rust
use laravel_tenancy::{Tenant, tenancy};

#[derive(Clone)]
struct Team { slug: String }

impl Tenant for Team {
    fn tenant_key(&self) -> String { self.slug.clone() }
}

// Inside a request, job or command:
tenancy::run(&team, async {
    // Queries here use the tenant's database connection.
}).await?;
```

- **Tenant keys** must match `[A-Za-z0-9_-]{1,64}`. The package builds connection names, database names and cache keys only from validated keys.
- **Spawned tasks:** raw `tokio::spawn` **and** `laravel::task::spawn` do not carry the tenant. Use `tenancy::spawn`.
- **The `tenant` context value is a log label only.** Laravel shares one context between every task of a request, so never read the tenant from `laravel::context::get("tenant")`. Use `tenancy::current_key()`, `tenancy::require_key()` or `tenancy::current::<T>()`.

## Database per tenant

`tenancy::run` registers the tenant's connection on first use, copied from the `tenant_template` connection with the database name set to `database_prefix` + key (default `tenant_acme`). The future runs with that connection as its default. `tenancy::central` switches back to the central connection.

### Pin framework drivers to the central connection

Inside a tenant scope, every framework driver that uses the *default* connection would follow the tenant. That includes database sessions, cache stores, queues, failed jobs, job batches, feature flags and workflows. Without pinning, sessions and queued jobs would be written into tenant databases. In database-per-tenant mode the application **refuses to boot** until each database-backed driver has an explicit connection. The boot error lists every missing setting, for example `SESSION_CONNECTION`, `DB_CACHE_CONNECTION`, `DB_QUEUE_CONNECTION`, `DB_QUEUE_FAILED_CONNECTION`, `DB_FEATURE_CONNECTION`, `DB_WORKFLOW_CONNECTION`, and `queue.batches.connection` in config.

### `connection_cache_size` bounds idle connections, not open connections

`TenancyConfig::connection_cache_size` (default 100) limits how many **idle** tenant connections stay registered. When the limit is exceeded, the least recently used idle connection is unregistered and its pools close once nothing uses them.

It does **not** limit the total number of open database connections:

- A tenant connection in use by a running scope is never evicted, so under load more than `connection_cache_size` tenant connections can be registered at once.
- Every registered tenant connection has its own pool of up to the template's `max_connections` physical connections.

The worst case is roughly (registered tenant connections) × `max_connections`, plus the central connection's pool. Size `max_connections` on the template, and PostgreSQL's `max_connections`, with that in mind.

### Creating databases and running tenant migrations

- `database::PostgresDatabaseManager` creates, drops and checks tenant databases. `PostgresDatabaseManager::from_config()` **refuses to create or drop any database whose name doesn't start with `database_prefix`**.
- `migrations::TenantMigrations` is a migration set registered explicitly, separate from the application's central migrations. Each migration runs in its own transaction and is recorded in the tenant database's `tenant_migrations` table, and a PostgreSQL advisory lock serialises runs against one tenant.

## Queued jobs

A job carries its tenant in its own data, as a `JobTenant` field captured when the job is built. `TenantAware` re-enters that tenant in the worker:

```rust
#[derive(laravel::queue::Queueable)]
pub struct SendInvoice { tenant: JobTenant, invoice_id: i64 }

#[job(name = "invoices.send")]
impl SendInvoice {
    fn middleware(&self) -> TenantAware<Teams> {
        TenantAware::new(&self.tenant, Teams)
    }

    async fn handle(self) -> laravel::Result<()> { /* runs as the tenant */ Ok(()) }
}

SendInvoice { tenant: JobTenant::require()?, invoice_id: 7 }.dispatch().await?;
```

- `JobTenant::require()` errors outside a tenant scope. `JobTenant::current()` records a central job instead.
- A job for a tenant that no longer exists fails without running.
- The worker reloads model fields before the middleware runs, so outside the tenant scope. In database-per-tenant mode, give tenant jobs model **keys**, not models.

### Custom tenant domains in production

Laravel's `TrustHosts` middleware rejects hosts other than `APP_URL` and its subdomains with `400` outside `local` and `testing`. If you use `DomainResolver` for tenant-owned domains, add them with `middleware.trust_hosts(..)`.

## Testing

```bash
cargo test --all-features
```

Tests that need PostgreSQL read the server from **`TENANCY_TEST_DATABASE_URL` only**, never `DATABASE_URL`. If it's unset, they print `SKIPPED …` and pass locally, and they fail when `CI=true`.

The tests only create, migrate and drop databases named `tenancy_test_*`. Each run first sweeps leftovers with that prefix, and each test drops its databases even when it fails. The test database manager is restricted to the prefix, so it refuses to touch anything else.

### Set up a test role

Use a dedicated, non-superuser role. The tests need only `LOGIN` and `CREATEDB`; needing more would be a package bug. With a local PostgreSQL (for example Laravel Herd's), run this once as an admin:

```sql
CREATE ROLE tenancy_test LOGIN CREATEDB;
```

Then:

```bash
TENANCY_TEST_DATABASE_URL=postgres://tenancy_test@127.0.0.1:5432/postgres cargo test --all-features
```

The example URL assumes local trust authentication. Add a password to the role and the URL if your server needs one.

### Docker

[compose.yaml](compose.yaml) starts PostgreSQL on port 54329:

```bash
docker compose up -d
```

```bash
TENANCY_TEST_DATABASE_URL=postgres://tenancy:tenancy@127.0.0.1:54329/postgres cargo test --all-features
```

CI ([.github/workflows/ci.yml](.github/workflows/ci.yml)) runs the full quality bar against a PostgreSQL service container:

- `fmt --check`
- clippy with `-D warnings`
- tests
- doc tests
- rustdoc with `-D warnings`
- a build check on Rust 1.99

## Licence

MIT. The `LICENSE` file will be added once the copyright holder is confirmed.
