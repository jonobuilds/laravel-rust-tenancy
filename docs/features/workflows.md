# Workflows

::: danger Before 0.2.0-beta.6, workflows are not tenant-aware.
In 0.1.0-beta.1 through 0.2.0-beta.5, every tenant shares one set of wait tokens and unique keys, resume and webhook URLs can resume another tenant's run, and workflow steps run on the central database. Upgrade, then follow [the upgrade steps](#upgrading-from-0-2-0-beta-5-or-earlier) for runs that are already in flight.
:::

## Introduction

[Laravel Rust workflows](https://laravel.com/rust/docs/workflows) run long processes as a series of recorded steps that survive sleeps, deploys and restarts. The framework keeps every run in one store, on the central connection, and knows nothing about tenants.

The package wraps that store so each tenant's runs are its own. acme and globex can both wait on `expenses.42.decision` without meeting, a resume reaches only the resuming tenant's runs, and `workflow::find` and `workflow::cancel` see only the tenant's own runs. Runs are held while their tenant is in [maintenance](/features/maintenance), and cancelled and deleted with the tenant.

One thing the store can't do: the framework advances a run on a queue worker without entering its tenant, and has no hook the package could use to enter it. You wrap each step's work in `workflows::as_tenant`, as this page shows.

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

The token and the unique key don't name the tenant: the store keeps them apart. A step not wrapped in `as_tenant` runs with no tenant, so a plain model query there reads the **central** database, and `for_tenant()` fails with `NoTenant`.

`as_tenant` looks the tenant up with your finder on every try. If the finder no longer knows it, the step fails with `TenantNotFound`. Code outside a step also runs with no tenant: `handle` itself, the workflow's `failed` method, and `RunCompleted` and `RunFailed` listeners. Keep tenant queries out of them, or wrap them in `as_tenant` too.

## Resuming a run

Resume from tenant code with the same token:

```rust
workflow::resume(format!("expenses.{expense_id}.decision"), true).await?;
```

The resume reaches only the current tenant's run. `workflow::waiting_for` finds only the tenant's runs, and from central code, only central runs.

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

The framework's own route, `/_workflow/resume`, stays mounted on every host with no middleware, and the package can't remove it. A request there has no tenant scope, so the store treats it as central: it reaches only central runs. A link built with the framework's `workflow::resume_url` inside a tenant finds no run there and answers `404`, so it fails closed rather than resume anything.

## Finding and cancelling runs

Inside a tenant scope, `workflow::find`, `workflow::cancel`, `workflow::retry`, `workflow::waiting_for` and listing see only the tenant's runs. Another tenant's run ID finds nothing and cancels nothing. Central code, including the `workflow:*` commands, sees every run.

Each run records its tenant in the `tenant` attribute, so `workflow:list --attribute tenant=acme` lists acme's runs. The store also writes a reserved attribute, `tenancy.segment`. A run can't change either: the store writes them back over whatever the run sets.

## Maintenance, deprovisioning and deletion

In database-per-tenant mode, a run whose tenant is [down](/features/maintenance) isn't advanced. The store answers that another worker holds it, and the framework tries again 10 seconds later, until `tenants:up`. A run whose tenant the finder no longer knows is cancelled when a worker next picks it up.

`Tenants::deprovision` and `tenants:delete-due` cancel the tenant's unfinished runs and delete all its runs, with their steps, waits and attributes, before anything else. Each cancelled run dispatches `RunCancelled`.

## Starting and resuming inside a transaction

The framework starts and resumes a run after the commit when you call it inside `db::transaction`, in a task of its own that doesn't carry the tenant scope. The store refuses that start or resume with `WorkflowScopeLost` (or, in database-per-tenant mode, `TenantConnectionWithoutTenant`), rather than file the run under central. The transaction has already committed; the error comes back from `db::transaction`.

Start and resume after the transaction instead:

```rust
let expense = db::transaction(async |tx| create_expense(tx).await).await?;

ApproveExpense { tenant: JobTenant::require()?, expense_id: expense.id }.start().await?;
```

The same refusal catches a start or resume from a task spawned without `tenancy::spawn`, and from a step of a tenant's run that isn't wrapped in `as_tenant`.

## Upgrading from 0.2.0-beta.5 or earlier

The store is set up for you; add `workflows::configure(config)` only if your config sets `config.workflow.default` (see [above](#setting-up-the-store)). Rewrite each tenant workflow as [this page shows](#writing-a-tenant-workflow), and mount `workflows::routes` in the tenant group if you send resume or webhook links.

If you followed the workaround from earlier releases, putting the tenant key in tokens and unique keys still works, since the store adds its own segment in front. You can drop the key from them.

### Runs started before the upgrade

Runs started before the store was installed carry no segment, and their tokens and unique keys are stored as they were written. After the upgrade:

- their sleeps and steps continue;
- tenant code can't see, resume or cancel them, and a new run with the same unique key starts beside them;
- links sent for them, through either route, answer `404`;
- only central code can resume their waits, with `workflows::resume_unsegmented`.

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

The store prefixes every token and unique key with the segment of the code that starts or resumes the run: `tenant:{key}:` inside a tenant scope, `central:` outside one. Tenant keys can't contain `:`, so one segment can't name another's tokens. It records the segment in `tenancy.segment` (`tenant:acme` or `central`) and strips the prefix from what it hands back, so `RunInfo::waiting_for` shows the token as the workflow wrote it.

A step's scope can't be entered by the store: the framework's `Advance` job restores only context values, and the package can't add job middleware to it. `as_tenant` is `JobTenant::scope` around the step's future. [UPSTREAM_ISSUE.md](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/UPSTREAM_ISSUE.md) proposes an advance hook that would let the store enter the tenant itself, and a setting to not mount `/_workflow/resume`.

`WorkflowScopeLost` is decided from the context's `tenant` log label: no tenant scope, but the label is set, means a scope ended under work that still belongs to it. The label is a heuristic. Central code that sets `tenant` in the context itself, or calls the framework from a task that copied the context, is refused too; wrap it in `tenancy::central`.

The regression tests are in `tests/workflows.rs`, run on PostgreSQL, MySQL and SQLite. The investigation behind them is in `WORKFLOWS-INVESTIGATION.md`.
