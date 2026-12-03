# Maintenance mode

Take one tenant offline, or all of them, while the rest of the application keeps serving: to restore a backup, run a long migration, or investigate.

```bash
cargo run -- tenants:down --tenant=acme --message="Restoring a backup" --retry=600
cargo run -- tenants:up --tenant=acme
```

Without `--tenant`, both commands walk every tenant the `Tenants` finder knows.

**Database-per-tenant mode only.** The state is kept in each tenant's own database, so single-database mode has nowhere to keep it: the commands and the API refuse with `RequiresDatabaseMode`. It works on PostgreSQL, MySQL and SQLite.

## What happens while a tenant is down

- **Requests** get `503` with `TenancyError::TenantInMaintenance`, before any tenant code runs: `InitializeTenancy` enters the tenant's scope, reads the state, and refuses before the rest of the middleware stack and the handler. It's a different error from `TenantNotReady` (also `503`), which means the tenant isn't provisioned.
- **Queued jobs** that carry the tenant (`TenantAware`) are **released** back onto their queue, neither run nor failed. They wait `--retry` seconds (60 when unset) before they're tried again. A release counts as an attempt in the framework, so give jobs that may wait out a maintenance window enough `tries`, or a `retry_for`.
- **Console commands and your own code** aren't stopped: `tenants:migrate`, `tenancy::run` and so on still reach the tenant, which is what you need to repair it.

`--message` is for operators: it's stored with the state and isn't shown to visitors. `--retry` is the number of seconds clients and released jobs should wait; it's carried on the error as `retry_after`.

## Where the state lives

In the tenant's provisioning marker (`tenant_provisioning`), in the tenant's own database, as `maintenance_since`, `maintenance_message` and `maintenance_retry_after`. Each process reads it **with the rest of the marker**: when it registers the tenant's connection, and at each [revalidation](/database/creating-and-removing-tenants#readiness-is-per-process), every `readiness_revalidate_interval` (30 seconds by default). So:

- `tenants:down` and `tenants:up` take effect **at once in the process that runs them**;
- in **other processes** (your web servers and queue workers), they take effect **within the revalidation interval**, at no cost per request.

If that's too slow, set `check_tenant_maintenance_per_request = true`: every request and job then reads the state with one small query on the tenant's connection, and another process's change is seen on its next request. Shortening `readiness_revalidate_interval` is the middle ground.

The state is read with the readiness marker, so `check_tenant_readiness = false` (for tests that never connect) turns it off too.

`tenants:migrate-fresh` keeps the state: a tenant that was down is down in its new database, with the same message and retry, before it's migrated or seeded, until `tenants:up`.

::: warning Maintenance is a courtesy to a cooperating tenant, not a control over a hostile one
The state lives in the tenant's own database, which code running as the tenant can write. Tenant code with raw SQL or DDL there (its own, or an injection) can clear the state, or add a trigger on `tenant_provisioning` that clears it whenever it's written: `tenants:down` then succeeds, the process that ran it refuses the tenant, and every other process keeps serving it. The same goes for readiness, which lives in the same marker. To suspend a tenant against its will, refuse it centrally (from its row, in your own middleware) rather than with maintenance mode. A tenant can only keep itself up this way; it can't affect another tenant. See [Known limits](/project/known-limits#database-per-tenant).
:::

Markers made by 0.1.0-beta.4 have the columns from the start. An older marker gets them the first time the tenant goes down, or when `tenants:migrate` next marks it; until then it simply isn't down.

## From code

```rust no_run
use laravel_rust_tenancy::maintenance::{self, Maintenance};
use laravel_rust_tenancy::{TenantKey, Tenants};

async fn restore(tenants: &Tenants, key: &TenantKey) -> laravel::Result<()> {
    let tenant = tenants.find(key).await?.expect("a tenant");
    maintenance::down(&tenant, Maintenance::new().message("Restoring").retry_after(600)).await?;
    // … restore it …
    maintenance::up(&tenant).await?;
    Ok(())
}
```

`maintenance::status(&tenant)` returns the current state, or `None`.

A tenant that [stores its database identity](/database/database-identity) is taken down only if its database is its own: an orphan is refused with `DatabaseIdentityMismatch`.
