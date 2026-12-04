# Lifecycle events

## Introduction

The package dispatches framework [events](https://github.com/laravel/rust-framework/blob/0.x/docs/events.md) when something happens to a tenant: it's provisioned, deprovisioned, taken down for maintenance or brought back up. Your application listens for them to send a welcome email, write an audit row or warm a cache, without wrapping the package's calls.

Listeners run in the central database by default, and a listener can step into the tenant's own database when it needs to.

## Listening for an event {#listen}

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

## The events {#the-events}

| Event | Dispatched when |
|---|---|
| `lifecycle::TenantProvisioned` | Provisioning **made the tenant ready**: `Tenants::provision`, `Tenants::provision_from_pending` (`from_pool` says whether the database came from the [pending pool](/database/pending-databases)), `Tenants::resume_provisioning`, the `ProvisionTenant` job, `tenants:create-database --migrate`, `tenants:migrate`. Not for a tenant that was already ready, and not by `tenants:migrate-fresh` |
| `lifecycle::TenantDeprovisioned` | `Tenants::deprovision` or `tenants:drop-database` cleared the identity and dropped the database (`dropped` is `false` when there was none) |
| `lifecycle::TenantMaintenanceStarted` | `maintenance::down` or `tenants:down`, also when a tenant already down gets a new message |
| `lifecycle::TenantMaintenanceEnded` | `maintenance::up` or `tenants:up` brought a tenant that was down back up |
| `lifecycle::DatabaseAccountRotated` | `tenants:db-users --rotate` (or `--rotate --repair`) gave a tenant's own database account a new password, stored it, and logged in with it. `account` is the account the tenant now connects as: its MySQL user, or on PostgreSQL the [login role](/database/postgresql#a-postgresql-role-per-tenant) the rotation switched to. `repaired` is `true` when the previous password no longer logs in. The password is never in the event |
| `impersonation::ImpersonationStarted`, `ImpersonationEnded` | See [Impersonation](./impersonation#events) |

Every event carries the tenant's key as `tenant`. `TenantProvisioned`, `TenantDeprovisioned` and `DatabaseAccountRotated` also carry `server`: the [registered database server](/database/database-servers) the tenant is on, or `None` for the default.

These are database-per-tenant events. Single-database mode has no provisioning or maintenance, so only the impersonation events fire there. They work the same on PostgreSQL, MySQL and SQLite, and `DatabaseAccountRotated` fires only where tenants have [accounts of their own](/database/mysql#a-mysql-user-per-tenant).

## Using the tenant's database in a listener {#listeners-run-centrally}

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

Every event is dispatched with tenancy suspended, whoever dispatched it, even from inside a tenant's scope. A listener's queries go to the **central** database, and `tenancy::current` has no tenant. That is where audit rows and billing records belong.

A listener that needs the tenant's own database opts in with `lifecycle::as_tenant`, as above. It loads the tenant through your registered finder and enters its scope with the same checks a request gets: its stored identity must match its database, and the database must be ready. It fails closed:

- `TenantNotFound` when the finder no longer knows the tenant.
- `TenantNotReady` when its database isn't ready, which is always the case after `TenantDeprovisioned`.
- `StaleLifecycleEvent` when a `TenantProvisioned` event's identity is no longer the tenant's: a queued listener that runs after the tenant was deprovisioned and provisioned again under the same key never touches the new database.

With accounts per tenant, `as_tenant` connects as the tenant's own account, as a request does, never as the admin account.

## Making sure a listener's work happens {#a-failing-listener-never-undoes-the-operation}

Events are dispatched **after** the operation has finished, and a listener's error is **reported** (`laravel::report`) and logged, never returned. `Tenants::provision` still returns its report, and `tenants:down` still succeeds. So a failing listener can't leave a tenant half-provisioned or half-removed, and no caller retries an operation that already happened.

Work that must happen should run in a **queued** listener (`#[listener(queued)]`), so the queue retries it. The events derive `Queueable`.

::: warning A panicking listener leaves work half-done.
A panic isn't caught: in `tenants:delete-due`, a panicking `TenantDeprovisioned` listener stops the sweep after the database is dropped and before your deletion handler runs, and every retry panics the same way. Return an error instead of panicking; see [Known limits](/project/known-limits) for the recovery.
:::

The impersonation events are the exception, on purpose: an `ImpersonationStarted` listener that fails **stops the sign-in**, so an audit trail that can't be written blocks impersonation.

## Under the hood

### What is finished before an event {#what-is-finished-before-an-event}

The database is created, migrated, marked ready and its identity stored before `TenantProvisioned`. The identity is cleared, the database dropped and the files deleted before `TenantDeprovisioned`.

### Listeners run after the locks are released {#listeners-run-after-the-locks-are-released}

A listener runs once the operation has let go of everything it held: the tenant's migration lock, the tenant's own lock in the central `tenant_database_user_locks` table (held while its accounts change), and its database server. So a listener can provision the tenant again, run `tenants:db-users` for it, or enter it with `as_tenant`, without waiting on the operation that dispatched it.

On PostgreSQL, after `DatabaseAccountRotated`, a process that registered the tenant before the rotation still connects as the previous login role until `--discard-old` (see [Rotating passwords](/database/postgresql#rotating-passwords)). `account` names the role that's stored now.
