# Rolling migrations

## Introduction

`tenants:migrate` walks every tenant in one console process. That's fine for a handful of tenants. With hundreds, one slow or broken migration can hold up a deploy, and stopping the process partway leaves you to work out where it got to.

`tenants:migrate --rolling` runs the same migrations as a **rollout**: a [workflow](/features/workflows) run, worked by your queue workers, that migrates a canary tenant first, then the rest in batches. If the canary fails, the rollout stops before it touches anyone else. A tenant that fails later is recorded and skipped, and you retry those tenants on their own. You can pause, resume or cancel a rollout from the command line, and a worker that crashes, or a deploy that restarts it, leaves the rollout to carry on where it stopped.

Each tenant migrates exactly as plain `tenants:migrate` migrates it, so nothing about a migration changes. Plain `tenants:migrate` stays as it is.

## Before you start

A rollout is a workflow run on the framework's `database` workflow store, so your application needs:

- **The workflow and queue tables** in the central database. Add a central migration that holds only `laravel::workflow::tables!();`, and one with `laravel::queue::tables!();`, if you don't have them yet: see the framework's [workflow tables](https://laravel.com/rust/docs/workflows#the-workflow-tables).
- **A queue worker**: `cargo run -- queue:work`. The command only starts the rollout; a worker does the migrating.
- **The tenant-aware workflow store**, which `TenancyServiceProvider` sets up for you. See [Workflows](/features/workflows#setting-up-the-store).

Like plain `tenants:migrate`, rolling migrations only run in database-per-tenant mode.

## Starting a rollout

Deploy the new tenant migration, then start the rollout:

```bash
cargo run -- tenants:migrate --rolling --canary-tenant=acme --batch=2 --batch-pause=5
```

```text
Started a rolling migration of 7 tenants: 1 canary, then 3 batches of up to 2 (run 01a24b07-300a-7f46-8d85-cfdea2249425).
A queue worker runs it. Follow it with `tenants:migrate --status`; pause, resume or cancel it with --pause, --resume or --cancel.
```

The command lists every tenant, in your finder's order, and hands the list to a new run. A worker then:

1. migrates the **canary batch**: one tenant by default, `--canary=COUNT` tenants from the start of the list, or the tenants you name with `--canary-tenant=KEY` (repeat it for more). `--canary=0` skips the canary;
2. migrates **the rest in batches** of `--batch=COUNT` tenants (default 10). A batch's tenants migrate at the same time;
3. waits `--batch-pause=SECONDS` (default 0) after each batch, the canary's included, before the next.

The list is fixed when the rollout starts. A tenant created afterwards isn't in it, but it doesn't need to be: [`Tenants::provision`](/database/creating-and-removing-tenants#provisioning) runs every migration for a new tenant.

**Only one rollout runs at a time.** While one is unfinished, a second `--rolling` is refused:

```text
A rolling migration is already running (run 01a24b07-300a-7f46-8d85-cfdea2249425): only one runs at a time. See `tenants:migrate --status`.
```

## Following its progress

```bash
cargo run -- tenants:migrate --status
```

```text
Rolling migration 01a24b07-300a-7f46-8d85-cfdea2249425: completed
7 tenants: 6 done, 1 failed, 0 remaining.
Canary 1, batches of 2, 5 seconds between batches. Started 2026-12-06T11:04:51.978904Z, finished 2026-12-06T11:05:13.376672Z.
┌─────────┬─────────────────────────────────────────────────────────────────────────────┐
│ Tenant  ┆ Error                                                                       │
╞═════════╪═════════════════════════════════════════════════════════════════════════════╡
│ initech ┆ tenant migration `2026_12_08_000001_add_status_to_projects` failed: …       │
└─────────┴─────────────────────────────────────────────────────────────────────────────┘
`tenants:migrate --retry-failed` reruns them.
```

`--status` always shows the latest rollout. Its state is one of `waiting for a worker`, `running`, `waiting between batches`, `paused`, `completed`, `stopped: a canary failed` or `cancelled`. A tenant counts as done when its run finished, including "nothing to migrate".

Add `--json` for a deploy script or a dashboard:

```bash
cargo run -- tenants:migrate --status --json
```

```json
{
  "run": "01a24b07-300a-7f46-8d85-cfdea2249425",
  "kind": "rollout",
  "retry_of": null,
  "status": "completed",
  "state": "completed",
  "tenants": 7,
  "canary": 1,
  "batch_size": 2,
  "batch_pause": 5,
  "done": 6,
  "failed": 1,
  "remaining": 0,
  "failures": [
    {
      "tenant": "initech",
      "error": "tenant migration `2026_12_08_000001_add_status_to_projects` failed: column \"status\" can't be added"
    }
  ],
  "started_at": "2026-12-06T11:04:51.978904Z",
  "finished_at": "2026-12-06T11:05:13.376672Z",
  "error": null
}
```

When no rollout has ever run, `--json` prints `null`. `workflow:show` with the run's ID shows the same run step by step.

## When the canary fails

If any canary tenant fails, the rollout ends there, and no other tenant is touched:

```text
Rolling migration 01a24b07-09af-7e31-a393-915075ec7c27: stopped: a canary failed
7 tenants: 0 done, 1 failed, 6 remaining.
```

Fix the migration, deploy it, and start a new rollout with `--rolling`. Tenants that already migrated report "nothing to migrate" and move on.

## Pausing, resuming and cancelling

```bash
cargo run -- tenants:migrate --pause
cargo run -- tenants:migrate --resume
cargo run -- tenants:migrate --cancel
```

A pause or a cancel takes effect **before the next batch**. The batch that's running finishes first, so no tenant is stopped in the middle of its migration. A paused rollout holds no worker, and stays paused through deploys and restarts until you resume it. A cancelled rollout ends with the tenants it reached migrated and the rest untouched; `--status` shows how many.

Each command fails with exit code 1 when no rollout is running.

::: warning `workflow:cancel` stops a rollout mid-migration.
The framework's `workflow:cancel` ends the run at once, cutting off any tenant that's migrating. Use `tenants:migrate --cancel`, which waits for the batch.
:::

## Retrying failed tenants

A tenant whose migration fails doesn't stop the rollout. Its error is recorded, `--status` lists it, and the rollout carries on with the next tenant. Once the rollout has finished, fix the cause and rerun only those tenants:

```bash
cargo run -- tenants:migrate --retry-failed
```

```text
Started retrying 1 failed tenants (run 01a24b07-d4b8-7634-bdb5-eb7019d64e71).
```

A retry is a rollout of its own, with no canary, so `--batch`, `--batch-pause`, `--status`, `--pause` and `--cancel` all work on it, and its status names the rollout it retries. Running `--retry-failed` again retries the retry's failures, if any.

On MySQL, a migration that fails partway is left [partially applied](/database/mysql#migrations-mysql-can-t-roll-back-schema-changes), because MySQL can't roll schema changes back, and running it again would only fail again. So before a retry reruns a tenant, it checks for a partially applied migration. A tenant that has one is **skipped**, reported with the migration's name and a link to the repair steps, and the rest are retried:

```text
initech: skipped, needs repair: tenant migration `2026_12_08_000001_add_status_to_projects` is partially applied. Repair it by hand, then delete its row from the tenant's `tenant_migrations`: https://jonobuilds.github.io/laravel-rust-tenancy/database/mysql#migrations-mysql-can-t-roll-back-schema-changes
Started retrying 1 failed tenants (run 01a24b0c-…).
```

The command then exits with 1. The retry's `--status` lists the skipped tenant as failed, needing repair, so once you've [repaired it](/database/mysql#migrations-mysql-can-t-roll-back-schema-changes), the next `--retry-failed` picks it up. When every failed tenant needs repair, nothing is started.

## Crashes and deploys

Each tenant is one step of the run, recorded as soon as it finishes. When a worker dies in the middle of a batch, whether it crashed, was killed, or a deploy restarted it, the queue hands the run's job to another worker once its reservation runs out, and the run carries on once its 60-second lease has ended. Tenants that finished aren't migrated again. A tenant that was migrating when the worker died is migrated again: migrations it already finished are skipped, and its interrupted migration was rolled back with its transaction (on MySQL, see the paragraph above). If a run is ever left stranded, `cargo run -- workflow:recover` wakes it.

## Tenants in maintenance, pending databases and other servers

A rollout handles these exactly as plain `tenants:migrate` does, because it migrates each tenant through the same code:

- A tenant in [maintenance](/features/maintenance) is migrated, and stays down afterwards.
- [Pending databases](/database/pending-databases) aren't tenants yet, so a rollout doesn't see them. Each is migrated when a signup claims it.
- A tenant on a [registered database server](/database/database-servers) is migrated on that server.

Every option is listed on [Console commands](/reference/console-commands#creating-and-migrating).

## Under the hood

- **The run.** A rollout is one run of the workflow `tenancy.migrate.rolling`, started by the command inside `tenancy::central`, through the application's tenant-aware workflow store, so the run, its unique key and its tokens are in the central segment. Tenant code can't see, resume or cancel it. The workflow type is private to the package, so only the command starts one. The run's input is the plan: the canary's keys and the rest's, in order.
- **One step per tenant**, named `migrate {key}`, tried once. It calls the same function as plain `tenants:migrate`, which provisions the tenant with migrations only: on the tenant's server, under the per-tenant migration lock, inside the tenant's scope, keeping its maintenance. A failure fails the step with the error, which the run records and moves past. `--status` reads the steps.
- **One at a time.** The run is started with a unique key. A `--rolling` or `--retry-failed` while it's unfinished gets the framework's "existing run" back, and is refused.
- **Pause, resume and cancel** are messages to inboxes the run claims when it starts. Before each batch the run reads its inbox, waiting up to `--batch-pause` seconds, applies what arrived, and while paused waits on the inbox with no timeout, so it's suspended and holds no worker. The framework lets a run read one inbox 1,000 times, so the run moves to a new inbox every 400 batches. Each message goes to every inbox the run may still read, with an ID, so it's applied once. A rollout takes a few hundred pause, resume and cancel commands before that runs out.
- **Finding the latest rollout.** The framework has no public way to list runs, so `--status` reads the IDs from the workflow store's runs table: runs named exactly `tenancy.migrate.rolling` (compared byte for byte, MySQL included, where `=` ignores case) whose row carries the central segment, newest first, a page at a time until it has one. It loads each through the store and keeps it only if the store stamped it central in its own row, so no number of other runs, a tenant's or another workflow's, can hide the rollout. A run from before 0.2.0-beta.6 is never taken for it, whatever its attributes say.
- **Skipping tenants that need repair.** On MySQL only, `--retry-failed` reads each failed tenant's `tenant_migrations` before it starts the retry, entering the tenant as provisioning does (a partially applied tenant isn't ready, so a request couldn't enter it). A tenant with a partially applied migration goes into the retry's input as needing repair, and the run records it as a failed step without touching it. A tenant that can't be checked is retried: the migrator refuses a partially applied migration in any case.
- **The `tenant` log label.** A batch's tenants migrate at once, in one task, so while they overlap the context's `tenant` label names none of them, and once the batch ends it's what it was before. Each tenant's log lines carry its key in the `tenant` [span](/features/logs-and-errors).
- **Tests:** `tests/rolling_migrate.rs`, on PostgreSQL, MySQL and SQLite: a failed canary stopping the rollout, a worker dropped in the middle of a tenant's migration and the run carrying on, pause and resume, cancel, retrying failed tenants, a retry skipping a tenant whose migration is partially applied (MySQL), a second rollout refused while one is unfinished, the rollout found behind more than a page of other runs, old runs never taken for it, and overlapping scopes leaving no label behind.
