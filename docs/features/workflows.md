# Workflows

::: danger Workflows are not tenant-aware in any release yet.
Every tenant shares one set of wait tokens and unique keys, resume and webhook URLs can resume another tenant's run, and workflow steps run on the central database, not the tenant's. Until the fix ships, follow [the workaround on this page](#writing-a-workflow-for-a-tenant-today) for every workflow a tenant starts or resumes.
:::

## Introduction

[Laravel Rust workflows](https://laravel.com/rust/docs/workflows) run long processes as a series of recorded steps that survive sleeps, deploys and restarts. The framework keeps every run in one set of tables, on the central connection the [boot check](/database/pinning-central-drivers) pins it to, and it knows nothing about tenants.

That causes three problems in a multi-tenant application. A fix that makes the workflow store tenant-aware is coming in the next release. Until then, write tenant workflows as this page shows.

## What goes wrong

**Tokens and unique keys are shared by every tenant.** Each tenant has its own IDs, so acme and globex can both have an expense 42. When both start a workflow that waits on `expenses.42.decision`:

- the second run fails, because the first owns the token;
- a `workflow::resume("expenses.42.decision", ..)` from either tenant decides whichever run owns it, so acme's manager can approve globex's expense;
- `.unique("expenses.42")` in globex returns acme's run as "already started", and globex's run never starts.

**Resume and webhook URLs can resume another tenant's run.** They carry only the token, and the framework serves them at `/_workflow/resume` on every host with no tenancy middleware. A link built for acme resumes whichever run owns its token, including globex's.

**Steps run on the central database.** A worker advances a run without entering its tenant, before and after every sleep or wait. Inside a step:

- `tenancy::current_key()` is `None`;
- a plain model query or `db::default_connection()` reads and writes the **central** database;
- `Model::for_tenant()` fails with `NoTenant`.

The log label `tenant` is restored, so log lines name the tenant while the queries run centrally. Runs also keep running while their tenant is in [maintenance](/features/maintenance), and after it is deprovisioned or [deleted](/features/scheduled-deletion). `workflow::find` and `workflow::cancel` act on any tenant's run, given its ID.

## Writing a workflow for a tenant today

Store the tenant key in the workflow's input. Put it in every token and unique key, and wrap each step's work in `tenancy::run`:

```rust
// src/workflows/approve_expense.rs
use laravel::queue::Queueable;
use laravel::workflow::{Run, workflow};
use laravel_rust_tenancy::resolvers::TenantFinder as _;
use laravel_rust_tenancy::{TenantKey, tenancy};

use crate::tenants::Teams;

#[derive(Queueable)]
pub struct ApproveExpense {
    pub tenant: String,
    pub expense_id: i64,
}

impl ApproveExpense {
    /// Run `work` as this run's tenant. Call it inside each step.
    async fn as_tenant<T>(
        &self,
        work: impl Future<Output = laravel::Result<T>>,
    ) -> laravel::Result<T> {
        let key = TenantKey::parse(&self.tenant)?;
        let team = Teams
            .find(&key)
            .await?
            .ok_or_else(|| laravel::Error::msg(format!("no tenant `{key}`")))?;

        tenancy::run(&team, work).await?
    }

    async fn ask_manager(&self) -> laravel::Result<()> {
        // Runs as the tenant, on its database connection.
        Ok(())
    }

    async fn pay_out(&self) -> laravel::Result<()> {
        Ok(())
    }
}

#[workflow(name = "expenses.approve")]
impl ApproveExpense {
    async fn handle(self, run: &Run) -> laravel::Result<()> {
        run.step("ask the manager", self.as_tenant(self.ask_manager()))
            .await?;

        let token = format!("{}.expenses.{}.decision", self.tenant, self.expense_id);
        let approved = run.wait_for::<bool>(token).await?;

        if approved {
            run.step("pay out", self.as_tenant(self.pay_out())).await?;
        }

        Ok(())
    }
}
```

Start it from a tenant route, with the key from the tenant scope. Name the tenant in the unique key and in an attribute:

```rust
let tenant = tenancy::require_key()?;

ApproveExpense { tenant: tenant.clone(), expense_id }
    .start()
    .unique(format!("{tenant}.expenses.{expense_id}"))
    .attribute("tenant", &tenant)
    .await?;
```

Resume it the same way, with the key taken from the tenant scope, never from the request:

```rust
let tenant = tenancy::require_key()?;

workflow::resume(format!("{tenant}.expenses.{expense_id}.decision"), true).await?;
```

Then:

- **Build every token from `tenancy::require_key()`**, including the ones in `resume_url` and `webhook_url`. A URL can then only resume a run of the tenant that built it.
- **Don't let tenant code look runs up by ID.** If you keep a run ID on a tenant's model, compare the run's `tenant` attribute with `tenancy::require_key()` before you show or cancel it.
- **Cancel a tenant's runs before you deprovision or delete it**, and while it shouldn't be worked on: `workflow:cancel --attribute tenant=acme --force`.

Code outside a step still runs without the tenant: `handle` itself, the workflow's `failed` method and `RunCompleted` / `RunFailed` listeners. Keep tenant queries out of them, or wrap them the same way.
