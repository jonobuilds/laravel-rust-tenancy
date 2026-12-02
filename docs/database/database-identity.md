# Database identity

Every tenant database has a random **identity**, written to its `tenant_provisioning` marker when provisioning starts. Since 0.1.0-beta.4 the application can store that identity on the tenant's row, and the package then serves a tenant only the database that carries it.

That closes two holes that exist when the database is trusted by its name alone:

- **Orphaned databases.** A tenant's row is deleted without deprovisioning it first, and a new tenant takes the same key. Without the identity, a request for the key is served the old tenant's database, and `tenants:create-database --migrate` continues with it. With it, the new row has no identity (or a different one), and the old database is refused with `DatabaseIdentityMismatch`.
- **A tenant provisioned again under the same key.** Another process deprovisions a tenant and provisions it again. A process that had the tenant registered used to keep serving its cached connection until the next [revalidation](/database/creating-and-removing-tenants#readiness-is-per-process), up to 30 seconds, including while the new database was half provisioned. The tenant's row is loaded on every request, so its identity changes as soon as the other process clears or stores it, and the next request checks the database afresh.

## Turning it on

Two pieces, both optional and both off by default:

1. **`Tenant::database_identity`** returns what the row stores, as a `StoredIdentity`.
2. **`TenantFinder::store_database_identity`** writes it. The package calls it when provisioning writes a new database's marker (before the migrations run), with `None` before deprovisioning drops a database, and from `tenants:record-identity`.

With `tenant_finder!`, pass `identity = column` and the macro writes the second one:

```rust no_run
use laravel::model::model;
use laravel_rust_tenancy::{StoredIdentity, Tenant, tenant_finder};

#[model]
pub struct Team {
    pub id: i64,
    pub slug: String,
    pub name: String,
    /// A nullable string column, 64 characters is enough.
    pub database_identity: Option<String>,
}

impl Tenant for Team {
    fn tenant_key(&self) -> String {
        self.slug.clone()
    }

    fn database_identity(&self) -> StoredIdentity {
        StoredIdentity::from_column(self.database_identity.clone())
    }
}

tenant_finder!(
    /// Finds teams by slug, and stores their database identities.
    pub Teams, Team, slug, identity = database_identity
);
```

The built-in tenant model (`default-tenant` feature) does all of this: its `tenants` table gains a `database_identity` column in a new migration, and `TenantRecords` stores it.

A finder written by hand implements `store_database_identity` itself. If it doesn't, provisioning can't store the identity: take it from `ProvisionReport::identity` and store it yourself, and note that the `ProvisionTenant` job and the console commands can't.

## What `StoredIdentity` means

| Value | Meaning | A request is served |
|---|---|---|
| `Untracked` (the default) | The application doesn't track identities | Whatever ready database has the tenant's name, as before beta.4 |
| `NotStored` | Tracked, and the row has none: not provisioned yet, or deprovisioned | Nothing: `TenantNotReady` while no ready database exists, `DatabaseIdentityMismatch` when one does |
| `Stored(id)` | The identity on the row | Only a ready database whose marker carries `id`; otherwise `DatabaseIdentityMismatch` (or `TenantNotReady` while it's being provisioned) |

`DatabaseIdentityMismatch` renders as `500`. It means an operator has something to look at: an orphan to drop, or a database that is this tenant's but whose identity was never recorded.

`StoredIdentity::from_column(Option<String>)` turns a nullable column into `NotStored` or `Stored`.

## Where it's checked

- **Registering a tenant's connection** for a request reads the marker, whatever `check_tenant_readiness` and `verify_tenant_database` say, and compares its identity with the row's.
- **Every scope entry** compares the row's identity with the one the cached connection was registered with. That costs no query. A difference forgets the connection and registers it again, which reads the marker.
- **Every revalidation** (after `readiness_revalidate_interval`, or after a failed query) checks that the marker still carries the registered identity.
- **Provisioning** (`Tenants::resume_provisioning`, the `ProvisionTenant` job, `tenants:create-database`, `tenants:migrate`, `tenants:mark-ready`) compares the row's identity with an existing database's marker before touching it. A different identity is refused. With none stored, a database that is already ready is refused (it was provisioned for someone else, or its identity was never recorded); one whose provisioning stopped part-way is continued, since it's most likely this tenant's own earlier attempt. A database the call creates is always this tenant's.
- **Deprovisioning** clears the row's identity before the database is dropped, so every process refuses the tenant from its next request. If the row can't be written, nothing is dropped.

## Upgrading existing tenants

Tenants that existed before you turned this on have no identity stored, so requests for them are refused with `DatabaseIdentityMismatch` until it's recorded. The error says the identity isn't recorded and names `tenants:record-identity --tenant=KEY`, and `tenants:doctor` lists every tenant whose database exists without one. Run, once, right after migrating the central database:

```bash
cargo run -- tenants:record-identity --all
```

It stores the identity of each tenant's existing, ready database on its row. A tenant whose database has no identity yet (a PostgreSQL tenant from before beta.3) needs `tenants:mark-ready` first.

::: warning `tenants:record-identity` adopts databases
It trusts that each tenant's existing database is its own. Run `tenants:doctor` first and drop any orphan, and don't run it with `--all` later on: a tenant created after its key's previous owner left a database behind would adopt that database too. To repair one tenant, name it with `--tenant=KEY`.
:::

## Applications that don't track identities

Return nothing (the default `Untracked`) and nothing changes from 0.1.0-beta.3: orphaned databases reach the next tenant with their key, and a tenant provisioned again under the same key can be served until the revalidation interval passes. The package logs one warning per process, at the first tenant it registers, that orphan protection is off. See [Orphaned databases](/database/creating-and-removing-tenants#orphaned-databases) for what to do instead.

## What it doesn't cover

- **Changes made outside the package.** A database dropped and recreated by hand, without the row being cleared or updated, is still noticed only at the next revalidation (or on SQLite, at once, by its file). Use `Tenants::deprovision` and `Tenants::provision`.
- **A tenant object loaded before the change.** The check uses the identity of the tenant value you pass to `tenancy::run`. Code that holds a tenant for a long time (a long-running job, say) keeps its identity; load the tenant again when it matters.
- **The marker belongs to the tenant.** Tenant code with raw SQL can change its own database's marker. It can make itself unreachable, but it can't make another database pass as its own: the identity a tenant is served under comes from its row, in the central database.
