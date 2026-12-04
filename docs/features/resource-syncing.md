# Syncing central rows <Badge type="warning" text="Experimental" /> {#syncing-central-rows-into-tenants}

## Introduction

Some rows live centrally but also need a copy in each tenant that uses them. A common case is a user who signs in centrally and belongs to several teams, each with its own `members` table. The `syncing` module keeps those copies in step with the central row.

**The central row is the source of truth.** Syncing goes one way: a copy changed in a tenant is overwritten by the next push, and a tenant can't change the central row, which other tenants see.

It works on PostgreSQL, MySQL and SQLite, in both modes.

Resource syncing is experimental because it writes into every tenant that holds a copy, and it hasn't had an independent review; its API may change.

## Describing a synced resource {#describe-the-resource}

Implement `SyncedResource` for each kind of central row. It reads the central row, and writes or deletes the current tenant's copy with your own tenant model:

```rust
use laravel_rust_tenancy::models::TenantModel as _;
use laravel_rust_tenancy::syncing::SyncedResource;

struct Accounts;

impl SyncedResource for Accounts {
    const NAME: &'static str = "accounts";   // recorded centrally; keep it stable
    type Row = Account;                      // your central model

    async fn find(global_id: &str) -> laravel::Result<Option<Account>> {
        Account::query().filter(Account::global_id.eq(global_id.to_owned())).first().await
    }

    async fn save_copy(account: &Account) -> laravel::Result<()> {
        let existing = Member::for_tenant()?
            .filter(Member::global_id.eq(account.global_id.clone()))
            .first()
            .await?;
        match existing {
            Some(mut member) => member.update().name(account.name.clone()).await.map(drop),
            None => Member::create()
                .global_id(account.global_id.clone())
                .name(account.name.clone())
                .await
                .map(drop),
        }
    }

    async fn delete_copy(global_id: &str) -> laravel::Result<()> {
        Member::for_tenant()?.filter(Member::global_id.eq(global_id.to_owned())).delete().await?;
        Ok(())
    }
}
```

- `find` runs on the central connection, outside any tenant scope.
- `save_copy` and `delete_copy` run **inside the tenant's scope**, as a request for the tenant would. In database-per-tenant mode they write to the tenant's database. In single-database mode they go through the tenant model's checks, so the copy carries the tenant's key and can't touch another tenant's row. With `belongs_to_tenant!`, delete copies one row at a time, as the hooks check each row.
- The global id is your own stable identifier for the central row, 1 to 191 bytes. A UUID works well.

## Attaching, pushing and detaching copies {#attach-push-and-detach}

Register the migration that creates the central `tenant_resources` table, which records which tenants hold which rows, and run `migrate`:

```rust
Application::configure().with_migrations(laravel_rust_tenancy::syncing::migrations());
```

Then, from central code:

```rust
use laravel_rust_tenancy::syncing;

syncing::attach::<Accounts>(&tenants, "u1", "acme").await?;   // record, then write acme's copy
syncing::push::<Accounts>(&tenants, "u1").await?;             // after the central row changes
syncing::detach::<Accounts>(&tenants, "u1", "acme").await?;   // delete acme's copy, then the record
syncing::forget_tenant("acme").await?;                         // when the tenant is deleted
```

- **`attach`** records the copy first, then writes it. If writing fails, the record stays and `tenants:sync` or another `attach` retries it. It fails if the tenant or the central row doesn't exist, and then records nothing.
- **`push`** writes the central row into each tenant recorded as holding it, one tenant at a time. **When the central row is gone, it deletes the copies instead**, and their records: call it after deleting the central row too. One tenant's failure doesn't stop the others. Each tenant's result is in the returned `TenantResults`.
- **`detach`** deletes the copy first, then the record. If deleting fails, the record stays, so `detach` can be retried.
- **`forget_tenant`** removes every record of a deleted tenant. Until then, `push` and `tenants:sync` report it as `NoSuchTenant`.
- **`tenants_of::<R>(global_id)`** lists the tenants recorded as holding a copy, in key order.

**These functions refuse to run inside a tenant scope**, with `SyncInTenantScope`: they choose their tenants themselves, and tenant code shouldn't write into other tenants. Like [the impersonation check](/features/impersonation#the-tenant-scope-refusal-catches-mistakes-not-deliberate-code), it catches mistakes, not deliberate code: code that calls `tenancy::central` first isn't in a tenant scope.

## Repairing copies with `tenants:sync` {#tenants-sync}

`tenants:sync` pushes every recorded copy again: after a push failed, or to repair copies changed or deleted in a tenant. Register the resources it may push:

```rust
use laravel_rust_tenancy::syncing::SyncedResources;

Application::configure().with_services(|app| {
    app.instance(SyncedResources::new().add::<Accounts>());
});
```

```bash
cargo run -- tenants:sync                                  # every resource, every copy
cargo run -- tenants:sync --resource=accounts --tenant=acme
```

It prints a line for each copy that failed and a summary on stderr, and exits with 1 if any failed. It refuses a `--resource` that isn't registered.

## What it doesn't do {#what-it-doesn-t-do}

- **No syncing back.** A tenant's change to its copy doesn't reach the central row or other tenants. Let users change the central row, then push.
- **No automatic pushes.** Call `push` where your code changes or deletes the central row, or run `tenants:sync` on a schedule.
- **Pushes for one row aren't serialised.** A push that read the central row before a change can finish after one that read it later, leaving a copy one change behind. Run `tenants:sync` to bring it up to date.
