# Lifecycle events

The package dispatches framework [events](https://github.com/laravel/rust-framework/blob/0.x/docs/events.md) when something happens to a tenant, so your application can send a welcome email, write an audit row or warm a cache without wrapping the package's calls.

| Event | Dispatched when |
|---|---|
| `lifecycle::TenantProvisioned` | Provisioning **made the tenant ready**: `Tenants::provision`, `Tenants::provision_from_pending` (`from_pool` says whether the database came from the [pending pool](/database/pending-databases)), `Tenants::resume_provisioning`, the `ProvisionTenant` job, `tenants:create-database --migrate`, `tenants:migrate`. Not for a tenant that was already ready, and not by `tenants:migrate-fresh` |
| `lifecycle::TenantDeprovisioned` | `Tenants::deprovision` or `tenants:drop-database` cleared the identity and dropped the database (`dropped` is `false` when there was none) |
| `lifecycle::TenantMaintenanceStarted` | `maintenance::down` or `tenants:down`, also when a tenant already down gets a new message |
| `lifecycle::TenantMaintenanceEnded` | `maintenance::up` or `tenants:up` brought a tenant that was down back up |
| `lifecycle::DatabaseAccountRotated` | `tenants:db-users --rotate` (or `--rotate --repair`) gave a tenant's own database account a new password, stored it, and logged in with it. `account` is the account the tenant now connects as: its MySQL user, or on PostgreSQL the [login role](/database/postgresql#a-postgresql-role-per-tenant) the rotation switched to. `repaired` is `true` when the previous password no longer logs in. The password is never in the event |
| `impersonation::ImpersonationStarted`, `ImpersonationEnded` | See [Impersonation](./impersonation#events) |

Every event carries the tenant's key as `tenant`. `TenantProvisioned`, `TenantDeprovisioned` and `DatabaseAccountRotated` also carry `server`: the [registered database server](/database/database-servers) the tenant is on, or `None` for the default. They are database-per-tenant events: single-database mode has no provisioning or maintenance, so only the impersonation events fire there. They work the same on PostgreSQL, MySQL and SQLite (`DatabaseAccountRotated` fires only where tenants have [accounts of their own](/database/mysql#a-mysql-user-per-tenant)).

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
- `StaleLifecycleEvent` when a `TenantProvisioned` event's identity is no longer the tenant's: a queued listener that runs after the tenant was deprovisioned and provisioned again under the same key never touches the new database.

## Listeners run after the locks are released

A listener runs once the operation has let go of everything it held: the tenant's migration lock, the tenant's own lock in the central `tenant_database_user_locks` table (held while its accounts change), and its database server. So a listener can provision the tenant again, run `tenants:db-users` for it, or enter it with `as_tenant`, without waiting on the operation that dispatched it.

With accounts per tenant, `as_tenant` connects as the tenant's own account, as a request does, never as the admin account. On PostgreSQL, after `DatabaseAccountRotated`, a process that registered the tenant before the rotation still connects as the previous login role until `--discard-old` (see [Rotating passwords](/database/postgresql#rotating-passwords)); `account` names the role that's stored now.

## A failing listener never undoes the operation

The events are dispatched **after** the operation has finished: the database is created, migrated, marked ready and its identity stored before `TenantProvisioned`; the identity is cleared, the database dropped and the files deleted before `TenantDeprovisioned`. A listener's error is **reported** (`laravel::report`) and logged, and never returned: `Tenants::provision` still returns its report, `tenants:down` still succeeds. A failing listener can't leave a tenant half-provisioned or half-removed, and no caller retries an operation that already happened.

A listener that panics is not caught, so a panic does leave work half-done: in `tenants:delete-due`, a panicking `TenantDeprovisioned` listener stops the sweep after the database is dropped and before your deletion handler runs, and every retry panics the same way. Return an error instead of panicking; see [Known limits](/project/known-limits) for the recovery.

Work that must happen should run in a **queued** listener (`#[listener(queued)]`), so the queue retries it. The events derive `Queueable`.

The impersonation events are the exception, on purpose: an `ImpersonationStarted` listener that fails **stops the sign-in**, so an audit trail that can't be written blocks impersonation.
