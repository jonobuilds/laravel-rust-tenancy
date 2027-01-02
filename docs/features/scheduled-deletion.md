# Scheduled deletion

## Introduction

Scheduled deletion deletes a tenant after a grace period, so a team that closes its account can still be restored for a while. The `deletion` module records when each tenant becomes due, in one central table, and `tenants:delete-due`, run from the scheduler, deletes the due tenants.

It works on PostgreSQL, MySQL and SQLite, in both modes.

## Setting up {#set-up}

Register the migration and run `migrate`. It creates the central `tenant_deletions` table:

```rust
laravel::Application::configure()
    .with_migrations(laravel_rust_tenancy::deletion::migrations());
```

```bash
cargo run -- migrate
```

Then register what deleting a tenant means for your application, and run the sweep every hour:

```rust
use laravel_rust_tenancy::TenantKey;
use laravel_rust_tenancy::deletion::TenantDeletions;
use laravel_rust_tenancy::settings::TenantSetting;

// In `with_services`:
app.instance(TenantDeletions::new(|key: TenantKey| async move {
    TenantSetting::query()
        .filter(TenantSetting::tenant_key.eq(key.to_string()))
        .delete()
        .await?;
    Team::query()
        .filter(Team::slug.eq(key.to_string()))
        .delete()
        .await?;
    Ok(())
}));

// In `with_schedule`:
schedule
    .command("tenants:delete-due")
    .hourly()
    .on_one_runner();
```

The handler runs centrally, outside any tenant scope. Delete everything your application keeps for the tenant centrally: its row, in single-database mode its rows in [shared tables](#delete-rows), its [settings](/features/settings), its files. The records of its [synced copies](/features/resource-syncing) go after it.

### Deleting rows in shared tables {#delete-rows}

```rust
use laravel_rust_tenancy::deletion::delete_rows;

// In the handler, before you delete the team itself:
for deleted in delete_rows(key.as_str()).await? {
    tracing::info!("{}: {} rows", deleted.table, deleted.rows);
}
```

In single-database mode, `deletion::delete_rows` deletes the tenant's rows from every table declared with `belongs_to_tenant!`. It runs in one transaction, so all of them go or none does, and it finds an order the foreign keys allow.

It runs SQL, so no model hook runs. Some rows it doesn't reach:

- **Tables without a tenant column**, such as those declared with `tenant_child!`. Give their foreign key `ON DELETE CASCADE`. Without it, a row still there makes the deletion fail.
- **Tables no model declares.** Delete from them yourself.
- **On MySQL, a table that refers to itself** through a column that can't be `NULL`. MySQL checks each row as it goes, so delete those rows yourself, children first. Where the column can be `NULL`, it's cleared first.
- **Rows written afterwards**, a [synced copy](/features/resource-syncing) that was being written included. Stop the tenant's requests and jobs first.

::: warning The handler may run more than once for one tenant.
A deletion that fails part-way is tried again from the start, so a handler that fails on rows already gone never finishes. Write it so that deleting what's already gone succeeds.
:::

Give anything your handler waits for, such as an HTTP request, a timeout. A run keeps its claim for as long as it works, so a handler that never returns holds up its tenant, and the ones after it, until the process ends.

## Scheduling and cancelling a deletion {#schedule-and-cancel}

```rust
use std::time::Duration;
use laravel_rust_tenancy::deletion;

// Central code, such as the handler of a "close my account" form on the central domain:
let scheduled = deletion::schedule(&tenants, "acme", Duration::from_hours(30 * 24)).await?;
// scheduled.delete_after: when it becomes due.

deletion::cancel("acme").await?;            // true if one was scheduled
deletion::scheduled("acme").await?;         // Option<ScheduledDeletion>
deletion::all().await?;                     // every scheduled deletion, soonest first
```

Or from the command line:

```bash
cargo run -- tenants:schedule-deletion --tenant=acme --days=30
cargo run -- tenants:cancel-deletion --tenant=acme
cargo run -- tenants:delete-due --dry-run
```

- **Until it's due, nothing changes.** The tenant is served, and its data is there to export.
- **Scheduling again moves the time**, sooner or later. `--days` and `--hours` add up; a grace of zero (the default) makes it due at once.
- **Only a tenant the directory knows can be scheduled** (`NoSuchTenant` otherwise).
- **Once the sweep has claimed a deletion**, it can't be cancelled or rescheduled (`DeletionInProgress`, `409`).

### Deleting a tenant now {#delete-now}

To delete a tenant without a grace period, with the same steps:

```bash
cargo run -- tenants:delete --tenant=acme --force
```

Or call `deletion::delete_now(&tenants, &deletions, "acme")` from central code. If it stops part-way, the next `tenants:delete-due` after 15 minutes goes on with it. To go on at once, make sure no run is still at it and add `--resume`, or call `deletion::resume`.

### When the tenant was made again {#withdrawn}

A deletion is of one tenant's database, not of a key. Where tenants [store their database identity](/database/database-identity), a tenant whose database was removed before the deletion was due isn't deleted, whether or not it was provisioned again: its row may be a new tenant's. The deletion is withdrawn, and the run says so (`DeletionReport::withdrawn`). Schedule it again if the tenant should still go.

The package can't tell the two apart when the tenant stored no identity as it was scheduled, or in single-database mode, which has none. **If you remove such a tenant another way, call `deletion::cancel` too**, or a new tenant with its key is deleted when the time comes.

### Letting a team close its own account {#letting-a-team-close-its-own-account}

Every function refuses to run inside a tenant scope (`DeletionInTenantScope`, `500`): tenant code can't schedule, cancel or carry out another tenant's deletion, or its own. A tenant route that lets a team close its own account schedules it with `tenancy::central(..)`, after checking the user may.

## What `tenants:delete-due` does {#what-tenants-delete-due-does}

For each tenant whose time has passed, one at a time, the sweep:

1. **Claims the deletion**, so two runs at once never delete one tenant twice.
2. **In database-per-tenant mode, deprovisions the tenant**, as `Tenants::deprovision` does: every process refuses it from its next request, and its database and any [per-tenant accounts](/database/postgresql#a-postgresql-role-per-tenant) are dropped. Disks in [`delete_storage_on_deprovision`](/features/storage) lose the tenant's directory. Single-database mode has no database to drop.
3. **Calls your handler**, to delete the tenant's row and the rest.
4. **Forgets the tenant's synced copies, then the deletion.**

A step that fails leaves the deletion claimed. The run goes on with the other tenants, reports the failure and exits with `1`, so `schedule:run` reports the task as failed, and the next run after `deletion::CLAIM_TIMEOUT` (15 minutes) tries it again from step 1. Step by step detail is [under the hood](#how-the-sweep-works).

## Limits {#limits}

- **A tenant is served until the sweep deletes it**, even after its time has passed, for up to the sweep's interval. Check `deletion::scheduled` in your own middleware if a closed account must stop sooner.
- **A tenant whose row is deleted before the sweep keeps its database** in database-per-tenant mode: the sweep can't find its connection without the row, so it calls your handler and forgets the deletion. `tenants:doctor` lists the database as an orphan, and `tenants:drop-database --orphan` drops it. Delete tenants through the sweep.
- **Files and anything outside the database** are deleted only if your handler deletes them, or, in database-per-tenant mode, if the disk is in [`delete_storage_on_deprovision`](/features/storage).
- **A [lifecycle listener](/features/lifecycle-events#a-failing-listener-never-undoes-the-operation) that panics** stops that tenant's deletion before your handler runs, on every retry. Return errors from listeners instead.

## Under the hood

### How the sweep works {#how-the-sweep-works}

1. **The claim** is a compare-and-set on the deletion's row. From here it can't be cancelled or rescheduled. The run renews the claim every three minutes while it works, so a slow deletion isn't started twice. If it stalls for longer than `CLAIM_TIMEOUT` and another run takes over, it stops, and it checks the claim before it drops the database, before it forgets the tenant's workflow runs and before it calls your handler: by then the key may be a new tenant's.
2. **Deprovisioning** clears the tenant's stored identity, so every process refuses it from its next request, and drops its database on the tenant's server (the default one, or the [registered server](/database/database-servers) it names). A [pending database](/database/pending-databases) is never touched: only the tenant's own database is dropped. With [a role per tenant](/database/postgresql#a-postgresql-role-per-tenant) or [per-tenant MySQL users](/database/mysql), its accounts go too. If one can't be dropped, the step fails and is retried, before your handler deletes the row.
3. **Your handler** runs centrally.
4. **The records of synced copies, then the deletion's row,** are removed.

A deletion cancelled, rescheduled or claimed by another run after this one read it is left alone.

### What's tested {#whats-tested}

Tested on PostgreSQL, MySQL and SQLite, in both modes: the grace period, cancelling and rescheduling, the refusal inside a tenant scope, a failing handler retried after the claim timeout, two runs at once deleting each tenant exactly once, a run overtaken by another, and a handler that panics for one tenant.

With per-tenant MySQL users and with a PostgreSQL role per tenant: a tenant whose account can't be dropped. Its deletion stays claimed, every run reports it and exits `1`, and the handler is called only on the retry that drops the account.

On PostgreSQL and MySQL, a tenant on a registered server, deleted there with its account. On PostgreSQL and SQLite, a tenant made from a pending database, deleted while the rest of the pool stays.
