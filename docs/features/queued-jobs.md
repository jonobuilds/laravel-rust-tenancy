# Queued jobs

A job carries its tenant in its own data, as a `JobTenant` field captured when the job is built. `TenantAware` re-enters that tenant in the worker:

```rust
#[derive(laravel::queue::Queueable)]
pub struct SendInvoice { tenant: JobTenant, invoice_id: i64 }

#[job(name = "invoices.send")]
impl SendInvoice {
    fn middleware(&self) -> TenantAware<Teams> {
        TenantAware::new(&self.tenant, Teams)
    }

    async fn handle(self) -> laravel::Result<()> { /* runs as the tenant */ Ok(()) }
}

SendInvoice { tenant: JobTenant::require()?, invoice_id: 7 }.dispatch().await?;
```

::: warning Queued mail and notifications can't be made tenant-aware in Laravel Rust 0.2.0. Send them from a `TenantAware` job.
`laravel::mail::queue(..)` and `laravel::notification::to(..).queue(..)` push framework-built delivery jobs (`laravel.mail.deliver.v1`, and one per notification channel). Those jobs carry no `JobTenant` and accept no job middleware, so on the worker they run **with no tenant, on the central connection**, and the package can't change that. The message is rendered when it's queued, so data read while building it comes from the right tenant, but everything at delivery time doesn't: a notification channel whose `send` reads or writes data, delivery failures, retries and anything they log. Instead, dispatch your own job with a `JobTenant` and `TenantAware`, and send inline from its `handle` with `laravel::mail::to(..).send(..)` or `laravel::notification::to(..).send(..)`:

```rust
#[job(name = "invoices.mail")]
impl MailInvoice {
    fn middleware(&self) -> TenantAware<Teams> { TenantAware::new(&self.tenant, Teams) }
    async fn handle(self) -> laravel::Result<()> {
        let invoice = self.invoice.load().await?;                 // as the tenant
        laravel::mail::to(&invoice.email).send(InvoiceMail::from(&invoice)).await?;
        Ok(())
    }
}
```

Queued *listeners* are different: they can declare `middleware(event)` returning `TenantAware` (see [`tests/suspicions.rs`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/tests/suspicions.rs)). See [`UPSTREAM_ISSUE.md`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/UPSTREAM_ISSUE.md), issue 5.
:::

- `JobTenant::require()` errors outside a tenant scope. `JobTenant::current()` records a central job instead, except when the default connection is a tenant's but no tenant is in scope (a `laravel::task::spawn` task inside a tenant scope): then it errors rather than send tenant work to central.
- **`failed` hooks and batch or chain callbacks run outside the tenant.** Laravel doesn't run job middleware around them. Re-enter the tenant explicitly from the stored key, and give callbacks a `JobTenant` field:

  ```rust
  async fn failed(self, _error: &laravel::Error) -> laravel::Result<()> {
      self.tenant.scope(&Teams, async { /* as the tenant */ Ok(()) }).await?
  }
  ```
- A job for a tenant that no longer exists fails without running.
- **Debounced jobs dispatched inside a tenant scope aren't debounced** when the default cache store is a tenant store, as database-per-tenant mode requires. The framework writes the debounce key through the default store at dispatch (the tenant's segment) and checks it on the worker before any job middleware runs (the central segment), so every dispatch runs. Nothing crosses tenants. Dispatch debounced jobs from central code, or deduplicate in the job.

## Model fields: use `TenantRef<M>`

::: danger Model fields in tenant jobs fail silently in database-per-tenant mode.
The worker reloads a job's model fields *before* any job middleware runs, so on the **central** connection, outside the tenant scope. If the central database happens to have a row with the same key, the job runs with that **wrong row**, with no error. If it doesn't, the job is **deleted** as "missing models", again with no error (unless it sets `fail_when_missing_models`). The package can't detect or prevent either (see [`UPSTREAM_ISSUE.md`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/UPSTREAM_ISSUE.md), issue 2). A test demonstrates the wrong-row case.
:::

**Use `TenantRef<M>` instead of a model field.** It stores only the key, and the queue treats it as plain JSON, not as a model. `.load().await` reads the row inside the job's tenant scope, and fails with `NoTenant` outside one:

```rust
#[derive(laravel::queue::Queueable)]
pub struct SendInvoice { tenant: JobTenant, invoice: TenantRef<Invoice> }   // not `invoice: Invoice`

// dispatch:  SendInvoice { tenant: JobTenant::require()?, invoice: TenantRef::from_key(invoice.id) }
// handle:    let invoice = self.invoice.load().await?;
```

`Invoice` implements `TenantModel`, with `tenant_model!(Invoice)` or `belongs_to_tenant!(Invoice, tenant_id)`.

## Jobs run inline

Jobs run inline (`dispatch_sync`, the `sync` queue connection, queued listeners, mail and notifications on `sync`) run in a fresh framework context, which resets the connection but not the package's scope. Tenant helpers there fail with `ScopeConnectionMismatch`. Give tenant jobs `TenantAware`, which re-enters the tenant properly.

The queue's tables must be on the central connection: see [Pinning central drivers](/database/pinning-central-drivers).
