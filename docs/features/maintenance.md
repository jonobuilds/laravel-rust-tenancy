# Maintenance mode

## Introduction

Maintenance mode takes one tenant offline, or all of them, while the rest of the application keeps serving. You'd use it to restore a backup, run a long migration, or investigate a problem with one tenant's data.

While a tenant is down its requests get a `503` and its queued jobs wait, but your console commands can still reach it to repair it.

Maintenance mode is for database-per-tenant mode, on PostgreSQL, MySQL and SQLite. The state is kept in each tenant's own database, so single-database mode has nowhere to keep it: there, the commands and the API refuse with `RequiresDatabaseMode`.

## Taking a tenant down {#taking-a-tenant-down}

```bash
cargo run -- tenants:down --tenant=acme --message="Restoring a backup" --retry=600
cargo run -- tenants:up --tenant=acme
```

Without `--tenant`, both commands walk every tenant your finder knows.

- `--message` is for operators: it's stored with the state and isn't shown to visitors.
- `--retry` is the number of seconds clients and released jobs should wait. It's carried on the error as `retry_after`.

Running `tenants:down` for a tenant that is already down replaces its message and retry.

## What happens while a tenant is down {#what-happens-while-a-tenant-is-down}

- **Requests** get `503` with `TenancyError::TenantInMaintenance`, before any tenant code runs: `InitializeTenancy` enters the tenant's scope, reads the state, and refuses before the rest of the middleware stack and the handler. It's a different error from `TenantNotReady` (also `503`), which means the tenant isn't provisioned.
- **Queued jobs** that carry the tenant (`TenantAware`) are **released** back onto their queue, neither run nor failed. They wait `--retry` seconds (60 when unset) before they're tried again. A release counts as an attempt in the framework, so give jobs that may wait out a maintenance window enough `tries`, or a `retry_for`.
- **Console commands and your own code** aren't stopped: `tenants:migrate`, `tenancy::run` and so on still reach the tenant, which is what you need to repair it.

## Taking a tenant down from code {#from-code}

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

`maintenance::status(&tenant)` returns the current state, or `None`. `maintenance::up` returns whether the tenant was down.

A tenant that [stores its database identity](/database/database-identity) is taken down only if its database is its own: an orphan is refused with `DatabaseIdentityMismatch`.

`maintenance::down` and `maintenance::up` dispatch [lifecycle events](/features/lifecycle-events), `TenantMaintenanceStarted` and `TenantMaintenanceEnded`, as the commands do.

## How quickly other processes see it {#where-the-state-lives}

- `tenants:down` and `tenants:up` take effect **at once in the process that runs them**.
- In **other processes**, your web servers and queue workers, they take effect **within `readiness_revalidate_interval`** (30 seconds by default), at no cost per request.

If that's too slow, set `check_tenant_maintenance_per_request = true`: every request and job then reads the state with one small query on the tenant's connection, and another process's change is seen on its next request. Shortening `readiness_revalidate_interval` is the middle ground. Both are on the [configuration](/reference/configuration) page.

`check_tenant_readiness = false`, for tests that never connect, turns maintenance mode off too.

::: warning Maintenance can't hold down a tenant whose code runs raw SQL.
The state lives in the tenant's own database, so tenant code with raw SQL or DDL there can clear it, and other processes keep serving the tenant. To suspend a tenant against its will, refuse it centrally, from its row in your own middleware; see [Under the hood](#a-hostile-tenant).
:::

## Under the hood

### Where the state is stored {#where-the-state-is-stored}

The state is in the tenant's provisioning marker (`tenant_provisioning`), in the tenant's own database, as `maintenance_since`, `maintenance_message` and `maintenance_retry_after`. Each process reads it **with the rest of the marker**: when it registers the tenant's connection, and at each [revalidation](/database/creating-and-removing-tenants#readiness-is-per-process), every `readiness_revalidate_interval`. That's why it costs nothing per request, and why `check_tenant_readiness = false` turns it off.

A marker made without these columns gets them the first time the tenant goes down, or when `tenants:migrate` next marks it. Until then the tenant simply isn't down.

`tenants:migrate-fresh` keeps the state: a tenant that was down is down in its new database, with the same message and retry, before it's migrated or seeded, until `tenants:up`.

### A tenant that keeps itself up {#a-hostile-tenant}

Maintenance is a courtesy to a cooperating tenant, not a control over a hostile one. Tenant code with raw SQL or DDL in its own database (its own, or an injection) can clear the state, or add a trigger on `tenant_provisioning` that clears it whenever it's written. `tenants:down` then succeeds, the process that ran it refuses the tenant, and every other process keeps serving it. The same goes for readiness, which lives in the same marker.

A tenant can only keep itself up this way; it can't affect another tenant. See [Known limits](/project/known-limits#database-per-tenant).
