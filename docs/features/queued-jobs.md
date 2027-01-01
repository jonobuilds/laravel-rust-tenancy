# Queues {#queued-jobs}

## Introduction

A job dispatched for a tenant runs as that tenant on the worker, on the tenant's database connection, retries included. The job carries its tenant in its own data, as a `JobTenant` field captured when the job is built, and the `TenantAware` job middleware enters that tenant before `handle` runs.

A tenant job differs from an ordinary one in three ways: it has a `JobTenant` field and `TenantAware` middleware, it holds a tenant model as a `TenantRef<M>` rather than a model field, and it sends mail and notifications itself rather than queueing them. This page shows each.

## Writing a tenant job {#writing-a-tenant-job}

```rust
// src/jobs.rs
use laravel::queue::job;
use laravel_rust_tenancy::jobs::{JobTenant, TenantAware};

use crate::tenants::Teams;

#[derive(laravel::queue::Queueable)]
pub struct ArchiveProject {
    tenant: JobTenant,
    project_id: i64,
}

#[job(name = "projects.archive")]
impl ArchiveProject {
    fn middleware(&self) -> TenantAware<Teams> {
        TenantAware::new(&self.tenant, Teams)
    }

    async fn handle(self) -> laravel::Result<()> {
        // Runs as the tenant, on its database connection.
        Ok(())
    }
}
```

Dispatch it from inside a tenant scope, such as a tenant route's handler:

```rust
ArchiveProject { tenant: JobTenant::require()?, project_id: 7 }.dispatch().await?;
```

`TenantAware` looks the tenant up with your finder on the worker, then runs the job inside that tenant's scope.

- **`JobTenant::require()`** captures the current tenant, and fails with `NoTenant` outside a tenant scope. Use it for jobs that must never run centrally.
- **`JobTenant::current()`** records a central job when there's no tenant, and `TenantAware` then runs the job centrally. It still errors when the default connection is a tenant's but no tenant is in scope (in a `laravel::task::spawn` task inside a tenant scope, say), rather than send tenant work to central.
- **A job for a tenant that no longer exists** fails for good with `TenantNotFound`, without running and without retries.
- **A job for a tenant in [maintenance](/features/maintenance)** is released back onto its queue for the maintenance's `retry_after` (60 seconds when unset), without running or failing. A release counts as an attempt.

## Holding tenant models: `TenantRef<M>` {#model-fields-use-tenantref-m}

<a id="model-fields-use-tenantref"></a>

::: warning Model fields in tenant jobs fail on the worker.
In database-per-tenant mode, the worker reloads a job's model fields before `TenantAware` runs, outside the tenant's scope, so the job fails. Hold a `TenantRef<M>` instead of the model. (Before `laravel-rust` 0.3, the reload read the central database and could silently give the job a central row with the same key.)
:::

```rust
use laravel_rust_tenancy::jobs::JobTenant;
use laravel_rust_tenancy::models::TenantRef;

use crate::models::Project;

#[derive(laravel::queue::Queueable)]
pub struct ArchiveProject {
    tenant: JobTenant,
    project: TenantRef<Project>,   // not `project: Project`
}

// Dispatching:
ArchiveProject { tenant: JobTenant::require()?, project: TenantRef::from_key(project.id) }
    .dispatch()
    .await?;

// In `handle`:
let project = self.project.load().await?;
```

`TenantRef` stores only the key, and the queue treats it as plain JSON, not as a model. `.load().await` reads the row inside the job's tenant scope, and fails with `NoTenant` outside one.

The model must be a tenant model: `Project` is, through `tenant_model!(Project)`. In single-database mode, `belongs_to_tenant!(Project, tenant_id)` makes it one.

## Running `failed` hooks and callbacks as the tenant {#failed-hooks-and-callbacks}

Laravel doesn't run job middleware around a job's `failed` hook, or around batch and chain callbacks (`then`, `catch`, `finally`), so they run outside the tenant, on the central connection. Re-enter the tenant from the stored key with `JobTenant::scope`:

```rust
async fn failed(self, _error: &laravel::Error) -> laravel::Result<()> {
    self.tenant.scope(&Teams, async {
        // Runs as the tenant, on its database.
        Ok(())
    })
    .await?
}
```

Give callbacks a `JobTenant` field too, and call `scope` the same way. For a central job, `scope` runs the code centrally.

They also run in the language the job was dispatched in, not one its `handle` changed to: see [Each tenant's language](/features/running-commands#language).

## Sending mail and notifications from a job {#sending-mail-and-notifications}

::: warning Queued mail and notifications run with no tenant, on the central connection.
`laravel::mail::queue(..)` and `laravel::notification::to(..).queue(..)` push the framework's own delivery jobs, which carry no tenant and take no job middleware. Send from a `TenantAware` job of your own instead.
:::

```rust
#[job(name = "projects.mail-report")]
impl MailProjectReport {
    fn middleware(&self) -> TenantAware<Teams> {
        TenantAware::new(&self.tenant, Teams)
    }

    async fn handle(self) -> laravel::Result<()> {
        let project = self.project.load().await?;   // as the tenant
        laravel::mail::to(&self.email).send(ProjectReport::from(&project)).await?;
        Ok(())
    }
}
```

Inside the job, send inline: `laravel::mail::to(..).send(..)` or `laravel::notification::to(..).send(..)`.

A queued message is rendered when it's queued, so data read while building it comes from the right tenant. Everything at delivery time doesn't: a notification channel whose `send` reads or writes data, delivery failures, retries, and anything they log. That's why the delivery has to happen inside your job.

Queued *listeners* are different: they can declare `middleware(event)` returning `TenantAware`, and then run as the tenant.

## Unique jobs {#unique-jobs}

A unique job (`#[job(unique)]` or `#[job(unique_for = ..)]`) dispatched inside a tenant scope is unique **within that tenant**: while it waits or runs, the same job with the same `unique_id` is ignored when the same tenant dispatches it again, but not when another tenant or central code does. Once it finishes or fails for good, the next dispatch is queued.

```rust
#[job(name = "projects.reindex", unique)]
impl ReindexProject {
    fn unique_id(&self) -> i64 {
        self.project_id
    }

    fn middleware(&self) -> TenantAware<Teams> {
        TenantAware::new(&self.tenant, Teams)
    }

    async fn handle(self) -> laravel::Result<()> {
        // ...
        Ok(())
    }
}
```

As the framework requires, every dispatcher and worker must share the default cache store: `tenancy-database` or `tenancy-redis`, not `tenancy-memory`. `queue:retry` takes a retried job's lock centrally: see [Retrying a unique job](#retrying-a-unique-job). So does a unique job after a chain's first link: see [Unique jobs in chains](#unique-jobs-in-chains).

## Debounced jobs {#debounced-jobs}

Debounced jobs dispatched inside a tenant scope aren't debounced when the default cache store is a [tenant store](/features/cache), as database-per-tenant mode requires: every dispatch runs. Nothing crosses tenants. Dispatch debounced jobs from central code, or deduplicate in the job.

## Jobs run inline {#jobs-run-inline}

Jobs run inline (`dispatch_sync`, the `sync` queue connection, queued listeners, mail and notifications on `sync`) start in a fresh framework context, where tenant helpers fail with `ScopeConnectionMismatch`. Give tenant jobs `TenantAware`, which re-enters the tenant properly; see [Essentials](/guide/how-isolation-works#essentials).

## Keeping the queue's tables central {#keeping-the-queue-s-tables-central}

The queue's tables must be on the central connection, or jobs are written into whichever tenant's database is active. See [Pinning central drivers](/database/pinning-central-drivers).

## Under the hood

### Why the tenant travels in the job's data {#why-the-tenant-travels-in-the-job-s-data}

The tenant isn't put in the job's context payload: Laravel shares one context between every task of a request, so a request that dispatches jobs for several tenants at once could stamp a job with another scope's tenant. `TenantAware` loads the tenant with the finder on the central connection, then runs the job inside `tenancy::run`, or a central job inside `tenancy::central`.

### Model fields {#model-fields}

The worker reads a job's model fields from the database before any job middleware runs, so outside the tenant scope. Since `laravel-rust` 0.3, a model field records the connection it was loaded on, so a tenant model is reloaded on the tenant's connection, which the package refuses outside the tenant's scope (`TenantConnectionOutsideScope`): the job fails, and is retried and recorded as failed like any other. It never runs with another database's row. `tenant_ref_loads_the_tenants_row_where_a_model_field_fails` in `tests/tenant_ref.rs` shows it.

Under `laravel-rust` 0.2 the reload ran on the central connection: a central row with the same key was loaded silently, and without one the job was deleted as "missing models" (see [`UPSTREAM_ISSUE.md`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/UPSTREAM_ISSUE.md), issue 2). Jobs dispatched by 0.2 and still queued carry no connection, and are reloaded that way.

### Queued mail and notifications {#queued-mail-and-notifications}

A queued email that only needs the tenant's sender can be queued directly, with [`mail::from_tenant`](/features/settings#sending).

The framework's delivery jobs are `laravel.mail.deliver.v1` for mail, and one per notification channel for notifications. They carry no `JobTenant` and accept no job middleware, so on the worker they run with no tenant, on the central connection, and the package can't change that in this framework version (see [`UPSTREAM_ISSUE.md`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/UPSTREAM_ISSUE.md), issue 5). The listener case is tested in [`tests/suspicions.rs`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/tests/suspicions.rs) (`a_queued_listener_on_a_worker_runs_centrally_unless_it_uses_tenant_aware`).

### Unique locks {#unique-locks}

The framework takes a unique job's lock (`laravel:unique:…`) through the default store when the job is dispatched, inside the tenant's scope, so in the tenant's segment. The worker releases it after the job finishes or fails for good, outside every job middleware, so outside the tenant's scope, and in another process. `TenantStore` records which tenant took each lock in the shared store, under the lock's owner token, and the worker's release reads that record and frees the tenant's lock: see [Locks released outside the scope](/features/cache#locks-released-outside-the-scope).

Until 0.4.0-beta.1 the package kept that record in the process's memory. Unique jobs are new in Laravel Rust 0.4, and with the record in memory, a worker in another process would release in the central segment and leave the tenant's lock held: for good with `unique` (whose lock has no expiry), until `unique_for` passed otherwise, with every later dispatch of that job by that tenant skipped without an error. Keeping the record in the shared store is what prevents that. `tests/unique_jobs.rs` covers `unique`, `unique_for`, a job that fails for good, two tenants dispatching the same job and unique ID, and `tenancy-redis`.

### Retrying a unique job {#retrying-a-unique-job}

`queue:retry` pushes the failed job's payload again from a console command, with no tenant scope, so the store takes the lock in the central segment. It can't tell the tenant there: the tenant travels in the job's data, which the store never sees. While the retried job waits, the tenant's own dispatches of it aren't held back, and another tenant's `queue:retry` of the same job and unique ID is refused ("another dispatch … holds its unique lock", and the job stays failed) until it finishes. The lock is released when the retried job finishes, as any central lock is. `known_limit_queue_retry_takes_a_tenants_unique_lock_centrally` in `tests/unique_jobs.rs` shows it.

### Retrying a job from your own code {#retrying-from-code}

`laravel::queue::retry(id)` inside a tenant scope takes the unique lock of the tenant in scope, unlike the `queue:retry` command, and the worker releases it there. While the tenant's own dispatch of that job waits, the retry is refused.

It finds the failed job by its ID alone, whoever's it is. If `globex` retries `acme`'s job, the job still runs as `acme`, but holds `globex`'s lock. So if the ID comes from a request, look the failed job up first, and check that it's the current tenant's. `queue_retry_in_a_scope_takes_that_tenants_unique_lock` in `tests/unique_jobs.rs` shows both.

### Unique jobs in chains {#unique-jobs-in-chains}

A chain's first job is dispatched inside your tenant scope, so its unique lock is the tenant's. The worker pushes each later job after the job before it finished, outside `TenantAware`, so a unique job later in a chain takes its lock in the central segment. Two tenants' chains that reach the same unique job with the same unique ID while the other's waits share that one lock: the second tenant's job, and the rest of its chain, is dropped without an error, as the framework drops any duplicate unique dispatch. The lock is released when the job finishes, as any central lock is.

Put the tenant's key in the unique ID of a unique job you chain after the first link, so each tenant's lock has its own name:

```rust
fn unique_id(&self) -> String {
    format!("{}:{}", self.tenant_key, self.report_id)  // `tenant_key` set at dispatch from `tenancy::require_key()`
}
```

`known_limit_a_unique_job_later_in_a_chain_takes_its_lock_centrally` in `tests/unique_jobs.rs` shows the limit and the workaround.

### Debouncing {#debouncing}

The framework writes the debounce key through the default store when the job is dispatched, in the tenant's segment, and checks it on the worker before any job middleware runs, in the central segment. The two never meet, so every dispatch runs (`debounce_fails_open_for_jobs_dispatched_inside_a_tenant_scope` in `tests/review3_suspicions.rs`).
