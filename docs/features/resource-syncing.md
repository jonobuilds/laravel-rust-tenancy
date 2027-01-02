# Syncing central rows {#syncing-central-rows-into-tenants}

## Introduction

Some rows live centrally but also need a copy in each tenant that uses them. A common case is a user who signs in centrally and belongs to several teams, each with its own `members` table. The `syncing` module keeps those copies in step with the central row.

**The central row is the source of truth.** A copy changed in a tenant is overwritten by the next push, unless you [take the change back](#pull) to the central row.

It works on PostgreSQL, MySQL and SQLite, in both modes.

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

- `find` runs on the central connection, outside any tenant scope, once for each copy that's written.
- `save_copy` and `delete_copy` run **inside the tenant's scope**, as a request for the tenant would. In database-per-tenant mode they write to the tenant's database. In single-database mode they go through the tenant model's checks, so the copy carries the tenant's key and can't touch another tenant's row. With `belongs_to_tenant!`, delete copies one row at a time, as the hooks check each row.
- `NAME` is 1 to 64 bytes, and each resource needs one of its own. `tenants:sync` refuses to run when two share one.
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
syncing::forget_tenant("acme").await?;                         // when you remove a tenant yourself
```

- **`attach`** records the copy first, then writes it. If writing fails, the record stays and `tenants:sync` or another `attach` retries it. It fails if the tenant or the central row doesn't exist, or the row can't be read, and then records nothing new.
- **`push`** writes the central row into each tenant recorded as holding it, one tenant at a time. **When the central row is gone, it deletes the copies instead**, and their records: call it after deleting the central row too. One tenant's failure doesn't stop the others. Each tenant's result is in the returned `TenantResults`.
- **`detach`** deletes the copy first, then the record. If deleting fails, the record stays, so `detach` can be retried.
- **`forget_tenant`** removes every record of a tenant. `Tenants::deprovision`, `tenants:delete` and `tenants:delete-due` do it for you. Call it when you remove a tenant any other way. Until then `push` and `tenants:sync` report it as `NoSuchTenant`, and a new tenant with the same key would get its copies.
- **`tenants_of::<R>(global_id)`** lists the tenants recorded as holding a copy, in key order.

**These functions refuse to run inside a tenant scope**, with `SyncInTenantScope`: they choose their tenants themselves, and tenant code shouldn't write into other tenants. Like [the impersonation check](/features/impersonation#the-tenant-scope-refusal-catches-mistakes-not-deliberate-code), it catches mistakes, not deliberate code: code that calls `tenancy::central` first isn't in a tenant scope.

::: warning Push after the central change is committed.
Another process can't read a change that isn't committed, so it could still copy the old row. Call these functions after the transaction, not inside it.
:::

### When calls overlap {#overlapping-calls}

Two requests may push the same row at once, or one may detach a tenant while another pushes to it. Each copy is written under a lock of its own, and the central row is read again under that lock. So the last push to write a copy writes the newest row, and a detached copy doesn't come back.

A call waits for a copy's lock for at most [`migration_lock_timeout`](/reference/configuration). After that the copy isn't written, and the error says who holds the lock. `tenants:sync` writes it later.

A tenant attached while a `push` or a `pull` is under way gets the new row too.

## Taking a tenant's change back {#pull}

A tenant can't change the central row on its own, since every tenant with a copy sees it. If a resource may be edited in a tenant, say what may go back with `SyncsBack`:

```rust
use laravel_rust_tenancy::TenantKey;
use laravel_rust_tenancy::syncing::{self, SyncsBack};

impl SyncsBack for Accounts {
    type Change = String;                    // what a tenant may change: the name

    async fn read_copy(global_id: &str) -> laravel::Result<Option<String>> {
        let member = Member::for_tenant()?
            .filter(Member::global_id.eq(global_id.to_owned()))
            .first()
            .await?;
        Ok(member.map(|member| member.name))
    }

    async fn save_central(global_id: &str, name: &String, _from: &TenantKey) -> laravel::Result<()> {
        if let Some(mut account) = Accounts::find(global_id).await? {
            account.update().name(name.clone()).await?;
        }
        Ok(())
    }
}

// From central code, after acme's copy changed:
syncing::pull::<Accounts>(&tenants, "u1", "acme").await?;
```

`pull` reads `acme`'s copy, writes the central row, then pushes it to every tenant that holds a copy.

::: warning What `save_central` writes reaches other tenants.
Give `Change` only the fields one tenant may decide for all of them, and never a password or an email address that signs in elsewhere. Return an error to refuse a change: nothing is pushed then.
:::

- Don't push or attach the same row in `save_central`: the tenant's copy is locked until it returns.
- The tenant must be recorded as holding the copy, and the central row must exist. A pull never makes a deleted row again.
- When two tenants change their copies, the last one pulled wins.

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

- **No automatic pushes or pulls.** Call `pull` where your code changes a tenant's copy and `push` where it changes or deletes the central row, or run `tenants:sync` on a schedule.
- **No transaction across databases.** If the process stops between the central change and the push, the copies keep the old row until the next push or `tenants:sync`.

## Under the hood

On PostgreSQL the lock is an advisory lock, and on MySQL a `GET_LOCK`, on a connection of its own to the central database. One `push` opens one connection, whatever the number of tenants, and holds one copy's lock at a time. It needs a session, so connect directly or through a pooler in session mode. On SQLite it's a file beside the central database, `{database}-sync-…`, deleted when it's released (on Windows it stays, empty).

If the lock's connection is lost before the copy is written, the copy is left as it is and the call fails for that tenant. If it's lost while the copy is written, the call fails too, since another process may have written a newer one: run it again.

The lock's name depends on `APP_KEY`. While you change the key, processes with the old one and the new one don't wait for each other, so run `tenants:sync` once every process has the new key.

If the central connection has read replicas, these functions read from the writer, and so does the rest of the request or command. Tests: `tests/review12_syncing.rs`.
