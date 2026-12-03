# Lifecycle events

The package dispatches framework [events](https://github.com/laravel/rust-framework/blob/0.x/docs/events.md) when something happens to a tenant, so your application can send a welcome email, write an audit row or warm a cache without wrapping the package's calls.

| Event | Dispatched when |
|---|---|
| `lifecycle::TenantProvisioned` | Provisioning **made the tenant ready**: `Tenants::provision`, `Tenants::resume_provisioning`, the `ProvisionTenant` job, `tenants:create-database --migrate`, `tenants:migrate`. Not for a tenant that was already ready, and not by `tenants:migrate-fresh` |
| `lifecycle::TenantDeprovisioned` | `Tenants::deprovision` or `tenants:drop-database` cleared the identity and dropped the database (`dropped` is `false` when there was none) |
| `lifecycle::TenantMaintenanceStarted` | `maintenance::down` or `tenants:down`, also when a tenant already down gets a new message |
| `lifecycle::TenantMaintenanceEnded` | `maintenance::up` or `tenants:up` brought a tenant that was down back up |
| `lifecycle::MySqlUserRotated` | `tenants:db-users --rotate` set and stored a tenant's new MySQL password. The password is never in the event |
| `impersonation::ImpersonationStarted`, `ImpersonationEnded` | See [Impersonation](./impersonation#events) |

Every event carries the tenant's key as `tenant`. They are database-per-tenant events: single-database mode has no provisioning or maintenance, so only the impersonation events fire there. They work the same on PostgreSQL, MySQL and SQLite (`MySqlUserRotated` only exists where tenants have their own MySQL users).

## Listen

As for any framework event, with `#[listener]` or `events.listen(..)`:

```rust no_run
use laravel::event::{Event, listener};
use laravel_rust_tenancy::lifecycle::{TenantDeprovisioned, TenantProvisioned};

#[listener]
pub async fn note_provisioned(event: Event<TenantProvisioned>) -> laravel::Result<()> {
    tracing::info!(tenant = %event.tenant, database = %event.database, "tenant provisioned");
    Ok(())
}

#[listener]
pub async fn note_deprovisioned(event: Event<TenantDeprovisioned>) -> laravel::Result<()> {
    tracing::info!(tenant = %event.tenant, dropped = event.dropped, "tenant deprovisioned");
    Ok(())
}
```

## Listeners run centrally

Every event is dispatched with tenancy suspended, whoever dispatched it, even from inside a tenant's scope: a listener's queries go to the **central** database, and `tenancy::current` has no tenant. That is where audit rows and billing records belong.

A listener that needs the tenant's own database opts in with `lifecycle::as_tenant`. It loads the tenant through your registered finder and enters its scope with the same checks a request gets: its stored identity must match its database, and the database must be ready.

```rust no_run
use laravel::event::{Event, listener};
use laravel_rust_tenancy::lifecycle::{self, TenantProvisioned};

#[listener]
pub async fn default_settings(event: Event<TenantProvisioned>) -> laravel::Result<()> {
    lifecycle::as_tenant(&*event, async {
        // The tenant's own database.
        laravel::db::default_connection()?
            .query("INSERT INTO settings (name, value) VALUES ('theme', 'light')")
            .statement()
            .await?;
        Ok(())
    })
    .await
}
```

`as_tenant` fails closed:

- `TenantNotFound` when the finder no longer knows the tenant.
- `TenantNotReady` when its database isn't ready, which is always the case after `TenantDeprovisioned`.
- `IdentityConflict` when a `TenantProvisioned` event's identity is no longer the tenant's: a queued listener that runs after the tenant was deprovisioned and provisioned again under the same key never touches the new database.

## A failing listener never undoes the operation

The events are dispatched **after** the operation has finished: the database is created, migrated, marked ready and its identity stored before `TenantProvisioned`; the identity is cleared, the database dropped and the files deleted before `TenantDeprovisioned`. A listener's error is **reported** (`laravel::report`) and logged, and never returned: `Tenants::provision` still returns its report, `tenants:down` still succeeds. A failing listener can't leave a tenant half-provisioned or half-removed, and no caller retries an operation that already happened.

A listener that panics is not caught.

Work that must happen should run in a **queued** listener (`#[listener(queued)]`), so the queue retries it. The events derive `Queueable`.

The impersonation events are the exception, on purpose: an `ImpersonationStarted` listener that fails **stops the sign-in**, so an audit trail that can't be written blocks impersonation.
