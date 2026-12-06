# Workflows

::: danger Before 0.2.0-beta.6, workflows are not tenant-aware.
In 0.1.0-beta.1 through 0.2.0-beta.5, every tenant shares one set of wait tokens and unique keys, resume and webhook URLs can resume another tenant's run, and workflow steps run on the central database. Upgrade, then follow [the upgrade steps](#upgrading-from-0-2-0-beta-5-or-earlier) for runs that are already in flight.
:::

## Introduction

[Laravel Rust workflows](https://laravel.com/rust/docs/workflows) run long processes as a series of recorded steps that survive sleeps, deploys and restarts. The framework keeps every run in one store, on the central connection, and knows nothing about tenants.

The package wraps that store so each tenant's runs are its own. acme and globex can both wait on `expenses.42.decision` without meeting, a resume reaches only the resuming tenant's runs, and `workflow::find` and `workflow::cancel` see only the tenant's own runs. In database-per-tenant mode a run isn't picked up while its tenant is in [maintenance](/features/maintenance), and `Tenants::deprovision` and `tenants:delete-due` cancel and delete the tenant's runs. Both have limits, set out [below](#maintenance-deprovisioning-and-deletion).

Two things to know first:

- **The store never treats a missing scope as central.** Central code that starts, resumes, finds or cancels a run says so, with `tenancy::central` or a route behind `EnsureCentral`. See [Central workflows](#central-workflows).
- **The framework advances a run on a queue worker without entering its tenant**, and has no hook the package could use to enter it. You wrap each step's work in `workflows::as_tenant`, as this page shows.

## Setting up the store

There's nothing to add. `TenancyServiceProvider` makes the default workflow store tenant-aware before your own config runs: it adds a store named `tenancy`, using the package's `tenancy` driver, wrapping the store `WORKFLOW_STORE` chose, and makes it the default. That's the framework's `database` store, or its `memory` store under `APP_ENV=testing`. The `database` store still needs its tables (the framework's `workflow::tables!()` migration) and, in database-per-tenant mode, its central connection (`DB_WORKFLOW_CONNECTION`, see [Pinning central drivers](/database/pinning-central-drivers)).

If your own config sets `config.workflow.default`, call `configure` after that line, so the new default is wrapped too:

```rust
// src/tenancy.rs or src/config.rs, inside .with_config(|config, env| { … })
config.workflow.default = "database".into();
laravel_rust_tenancy::workflows::configure(config);
```

The application refuses to boot with any other default workflow store, in both modes, with `WorkflowStoreNotTenantAware`, whose message names that line. To wrap a framework store of your choosing, configure the `tenancy` store yourself:

```rust
use laravel::config::workflow::StoreConfig;
use laravel_rust_tenancy::workflows::{self, WorkflowStoreSettings};

config.workflow.add_store(
    "tenancy",
    StoreConfig::custom(workflows::DRIVER).settings(WorkflowStoreSettings::wrapping("database")),
);
config.workflow.default = "tenancy".into();
```

It wraps only a `database` store whose connection isn't the tenant template, or a `memory` store.

## Writing a tenant workflow

Keep the tenant in the workflow's input as a `JobTenant`, and wrap each step's work in `as_tenant`:

```rust
// src/workflows/approve_expense.rs
use laravel::queue::Queueable;
use laravel::workflow::{Run, workflow};
use laravel_rust_tenancy::jobs::JobTenant;
use laravel_rust_tenancy::workflows::as_tenant;

use crate::tenancy::Teams;

#[derive(Queueable)]
pub struct ApproveExpense {
    pub tenant: JobTenant,
    pub expense_id: i64,
}

#[workflow(name = "expenses.approve")]
impl ApproveExpense {
    async fn handle(self, run: &Run) -> laravel::Result<()> {
        run.step("ask the manager", as_tenant(&self.tenant, &Teams, async {
            // Runs as the tenant: its database, `for_tenant()`, its cache.
            Ok(())
        }))
        .await?;

        let token = format!("expenses.{}.decision", self.expense_id);
        let approved = run.wait_for::<bool>(token).await?;

        if approved {
            run.step("pay out", as_tenant(&self.tenant, &Teams, async {
                Ok(())
            }))
            .await?;
        }

        Ok(())
    }
}
```

Start it from tenant code, such as a tenant route's handler. `JobTenant::require()` takes the tenant from the scope:

```rust
ApproveExpense { tenant: JobTenant::require()?, expense_id }
    .start()
    .unique(format!("expenses.{expense_id}"))
    .await?;
```

The token and the unique key don't name the tenant: the store keeps them apart. The store adds up to 72 characters in front of each (`tenant:` and the key), and the framework's columns hold 255, so a token or unique key over 183 characters can fail to save on PostgreSQL and strict MySQL.

A step not wrapped in `as_tenant` runs with no tenant, so a plain model query there reads the **central** database, `for_tenant()` fails with `NoTenant`, and a `workflow::start`, `resume`, `find` or `cancel` there is refused.

`as_tenant` looks the tenant up with your finder on every try. If the finder no longer knows it, the step fails with `TenantNotFound`. `as_tenant` trusts the `JobTenant` in the input, not the run's segment: a run started from central code with a tenant's `JobTenant` is a central run doing that tenant's work, so it isn't held in the tenant's maintenance or deleted with it. Start a tenant's runs inside its scope.

Code outside a step also runs with no tenant: `handle` itself, the workflow's `failed` method, and `RunCompleted` and `RunFailed` listeners. Keep tenant queries out of them, or wrap them in `as_tenant` too.

### Attributes

A run's attributes are labels you can list runs by. Two names are the store's: `tenancy.segment` and `tenant`. A start or `run.set_attribute` with either name in any letter case is refused with `ReservedWorkflowAttribute` (MySQL's default collation treats `Tenant` and `tenant` as one name), and so is a name or value longer than the attributes table's 255 characters, with `WorkflowAttributeTooLong`, before anything is written. A refused start returns the error; a refused `set_attribute` fails the advance, which the queue retries like any store error until the code changes.

The run's tenant doesn't depend on its attributes. The store writes it into the run's own row, as a hidden context value, in the statement that creates the run. A run counts as central only on that evidence: a run from before 0.2.0-beta.6, or one whose context was purged after it finished, is never central, whatever its attributes say. If an attribute write fails anyway (the framework deletes a run's attributes before it writes the new set), the run is still its tenant's: seen only by it, held in its maintenance, and deleted with it.

## Resuming a run

Resume from tenant code with the same token:

```rust
workflow::resume(format!("expenses.{expense_id}.decision"), true).await?;
```

The resume reaches only the current tenant's run. `workflow::waiting_for` finds only the tenant's runs, and from central code (inside `tenancy::central`), only central runs.

### Resume and webhook URLs

Mount the package's resume route inside your tenant route group, after `InitializeTenancy`:

```rust
route
    .middleware(InitializeTenancy::new(SubdomainResolver::new(), Teams))
    .group(|route| {
        laravel_rust_tenancy::workflows::routes(route);
        // the tenant's other routes
    });
```

Build links with the package's helpers, not the framework's:

```rust
use laravel::time::ToSpan as _;
use laravel_rust_tenancy::workflows;

let approve = workflows::resume_url(format!("expenses.{expense_id}.decision"), true)?
    .expires(7.days())
    .to_string();
let scanned = workflows::webhook_url(format!("receipts.{receipt_id}.scanned"))?.to_string();
```

Each link points at `/_tenancy/workflows/resume` on the tenant's own host and carries the tenant's key, signed. On another tenant's host it's refused with `403` before anything is resumed. It answers `202` when a run took the value and `404` when no run of the tenant waits on the token. Both helpers need a tenant scope and a request on the tenant's host, as [`urls::signed_route`](/features/tenant-urls#signed) does.

The framework's own route, `/_workflow/resume`, stays mounted on every host with no middleware, and the package can't remove it. A request there has no scope, and the store never treats a missing scope as central, so it resumes nothing and answers `404`. That covers every link built with the framework's `workflow::resume_url` or `webhook_url`, including links sent before you upgraded and a tenant's link for a token a central run also waits on. Build tenants' links with the package's helpers above. [UPSTREAM_ISSUE.md](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/UPSTREAM_ISSUE.md) (draft 10) asks the framework for a setting to not mount the route at all.

## Finding and cancelling runs

Inside a tenant scope, `workflow::find`, `workflow::cancel`, `workflow::waiting_for` and listing see only the tenant's runs, and so does the store's retry, which the `workflow:retry` command uses. Another tenant's run ID finds nothing and cancels nothing. Central code sees every run: code inside `tenancy::central`, and the `workflow:*` commands.

Each tenant's run carries its key in the `tenant` attribute, so `workflow:list --attribute tenant=acme` lists acme's runs. See [Attributes](#attributes).

## Central workflows

A central workflow (the platform billing its tenants, say) runs in the central segment, apart from every tenant's. Central code says it's central: the store refuses a start, resume, `find`, `cancel`, `waiting_for` or listing with no scope at all, with `WorkflowWithoutScope`, rather than file it as central.

```rust
use laravel_rust_tenancy::{jobs::JobTenant, tenancy};

tenancy::central(async {
    BillTenants { tenant: JobTenant::central(), month }.start().await
})
.await?;
```

A central route behind `EnsureCentral` is already inside `tenancy::central`. So is nothing else: a central route without it, your own console commands, scheduled closures, and a central workflow's own steps, which run on a worker with no scope. Wrap a step that starts, resumes, finds or cancels runs in `tenancy::central` too. The framework's `workflow:*` commands are the exception: they look runs up as central code.

Central runs' links go through the package's central route, mounted with your central routes, and its helpers:

```rust
use laravel_rust_tenancy::workflows;

workflows::central_routes(route);

// In central code:
let paid = workflows::central_resume_url(format!("invoices.{id}.paid"), true)?.to_string();
let callback = workflows::central_webhook_url(format!("invoices.{id}.charged"))?.to_string();
```

The route is `/_tenancy/workflows/central/resume`, behind `EnsureCentral`: it answers `404` on any host that isn't a central domain. Building a central link inside a tenant scope fails with `CentralWorkflowLinkInTenant`.

## Maintenance, deprovisioning and deletion

Both need your `Tenants` registered as a service, as `tenancy:install` does. Without it, the store does neither, silently.

In database-per-tenant mode, a run whose tenant is [down](/features/maintenance) isn't picked up. The store answers that another worker holds it, and the framework tries again 10 seconds later, until `tenants:up`. The check is made when a worker claims the run, not before each step: an advance that was already running when the tenant went down runs its remaining steps, up to its next sleep or wait, as the tenant. Let in-flight advances finish (or stop the workers) before `tenants:migrate` on a tenant you've just put down.

A run whose tenant the finder no longer knows is cancelled for good when a worker next claims it. A finder that hides suspended tenants (returns `None` for them) gets their runs cancelled that way. A run waiting on a token with no timeout is never claimed, so it isn't cancelled until something deletes it.

`Tenants::deprovision` and `tenants:delete-due` cancel the tenant's unfinished runs and delete all its runs, with their steps, waits and attributes, before anything else. Each cancelled run dispatches `RunCancelled`. Single-database mode has no `deprovision`, so there only `tenants:delete-due` deletes a tenant's runs. If you remove tenants another way, their runs stay, and a new tenant given a freed key sees and resumes them: schedule the deletion with `deletion::schedule` instead, or don't reuse keys.

## Starting and resuming inside a transaction

The framework starts and resumes a run after the commit when you call it inside `db::transaction`, in a task of its own that carries no scope, tenant or central. The store refuses that start or resume with `WorkflowWithoutScope` or `WorkflowScopeLost` (or, in database-per-tenant mode, `TenantConnectionWithoutTenant`), rather than file the run under central. That holds whoever opened the transaction, central code included. The transaction has already committed; the error comes back from `db::transaction`.

Start and resume after the transaction instead:

```rust
let expense = db::transaction(async |tx| create_expense(tx).await).await?;

ApproveExpense { tenant: JobTenant::require()?, expense_id: expense.id }.start().await?;
```

The same refusal catches a start, resume, `find` or `cancel` from a task spawned without `tenancy::spawn`, and from a step of a tenant's run that isn't wrapped in `as_tenant`.

## Upgrading from 0.2.0-beta.5 or earlier

The store is set up for you; add `workflows::configure(config)` only if your config sets `config.workflow.default` (see [above](#setting-up-the-store)). Rewrite each tenant workflow as [this page shows](#writing-a-tenant-workflow), and mount `workflows::routes` in the tenant group if you send resume or webhook links.

If you run central workflows, wrap the code that starts, resumes, finds or cancels them in `tenancy::central`, and send their links with `workflows::central_resume_url` through `workflows::central_routes`: see [Central workflows](#central-workflows). Links built with the framework's helpers, including those already sent, now answer `404`. Rename any attribute called `tenant` or `tenancy.segment`, in any letter case.

If you followed the workaround from earlier releases, putting the tenant key in tokens and unique keys still works, since the store adds its own segment in front. You can drop the key from them.

### Runs started before the upgrade

Runs started before the store was installed carry no segment, and their tokens and unique keys are stored as they were written. After the upgrade:

- their sleeps and steps continue;
- tenant code can't see or cancel them, and a new run with the same unique key starts beside them;
- links sent for them, through either route, answer `404`;
- central code resumes their waits, with `workflows::resume_unsegmented`. Tenant code can't, with one exception: an old run whose token itself reads `tenant:{key}:…` is reached by tenant `{key}`'s resume of the rest of the token, since old and new tokens share one column.

So **drain or cancel in-flight runs before you deploy**, while the old version is still running and every unfinished run is an old one. Each `workflow:cancel` selects at most `--limit` runs (50 by default), so repeat it until `workflow:list` shows none:

```bash
cargo run -- workflow:cancel --status waiting --limit 500 --force
```

Do the same for `pending` and `running`.

To finish one whose wait you can still answer:

```rust
tenancy::central(workflows::resume_unsegmented("expenses.42.decision", true)).await?;
```

Its steps still run without a scope unless you deploy the rewritten workflow first.

## Under the hood

The store prefixes every token and unique key with the segment of the code that starts or resumes the run: `tenant:{key}:` inside a tenant scope, `central:` inside `tenancy::central`. Tenant keys can't contain `:`, so one segment can't name another's tokens. It records the segment in the run's context, as the hidden value `tenancy.segment` (`tenant:acme` or `central`), and in the attribute of the same name, and strips the prefix from what it hands back, so `RunInfo::waiting_for` shows the token as the workflow wrote it. A finished run whose data was purged keeps only the attribute.

A step's scope can't be entered by the store: the framework's `Advance` job restores only context values, and the package can't add job middleware to it. `as_tenant` is `JobTenant::scope` around the step's future. [UPSTREAM_ISSUE.md](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/UPSTREAM_ISSUE.md) proposes an advance hook that would let the store enter the tenant itself, and a setting to not mount `/_workflow/resume`.

With no scope at all, the store refuses. It picks `WorkflowScopeLost` over `WorkflowWithoutScope` when the context's `tenant` log label is set, which suggests a tenant scope ended under the work; the label only chooses the message. The label names a tenant only while that tenant's scope runs on its own, so after scopes that overlapped, as a batch's do, have ended, a call with no scope gets `WorkflowWithoutScope`. Two framework paths run with no scope and are let through: lookups from a console command (the framework sets the command's `Invoker` on its context, and a queued job runs in a context of its own without it), so the `workflow:*` commands work; and the advance's lookup of a run the store has just held for maintenance. A command can't tell the store which command it is, so a lookup from any command, yours included, is central; starts and resumes from a command still need `tenancy::central`.

The regression tests are in `tests/workflows.rs`, run on PostgreSQL, MySQL and SQLite. The investigation behind them is in `WORKFLOWS-INVESTIGATION.md`.
