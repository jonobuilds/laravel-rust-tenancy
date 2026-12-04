# Database identity

Every tenant database has a random **identity**, written to its `tenant_provisioning` marker when provisioning starts: 32 letters and digits from `laravel::str::random`, which draws from the operating system's cryptographically secure generator. (Earlier releases hashed a counter, the time and the process ID with the standard library's randomly keyed hasher; identities they made stay valid.) Since 0.1.0-beta.4 the application can store that identity on the tenant's row, and the package then serves a tenant only the database that carries it.

The row is the authority, not the database. The marker is a row in the tenant's own database, which tenant code with raw SQL can change, so nothing it says (its status, its identity, or that it's missing) is ever a reason to hand a database to a tenant.

That closes two holes that exist when the database is trusted by its name alone:

- **Orphaned databases.** A tenant's row is deleted without deprovisioning it first, and a new tenant takes the same key. Without the identity, a request for the key is served the old tenant's database, and `tenants:create-database --migrate` continues with it. With it, the new row has no identity (or a different one), and the old database is refused with `DatabaseIdentityMismatch`.
- **A tenant provisioned again under the same key.** Another process deprovisions a tenant and provisions it again. A process that had the tenant registered used to keep serving its cached connection until the next [revalidation](/database/creating-and-removing-tenants#readiness-is-per-process), up to 30 seconds, including while the new database was half provisioned. The tenant's row is loaded on every request, so its identity changes as soon as the other process clears or stores it, and the next request checks the database afresh.

## Turning it on

Two pieces, both optional and both off by default:

1. **`Tenant::database_identity`** returns what the row stores, as a `StoredIdentity`.
2. **`TenantFinder::store_database_identity`** writes it, by [compare-and-set](#the-compare-and-set-contract). The package calls it with a new database's identity **before it creates the database**, with `None` before deprovisioning drops a database, and from `tenants:record-identity`. If storing fails or finds the row changed, no database is created and none is dropped.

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

A finder written by hand implements `store_database_identity` itself, keeping the contract below. If it doesn't, provisioning can't store the identity: take it from `ProvisionReport::identity` and store it yourself. Until it's stored, every path but `tenants:record-identity` refuses the database, so the `ProvisionTenant` job and the console commands can't continue a run that stopped part-way, and two runs for one tenant aren't kept apart.

## The compare-and-set contract

`store_database_identity(key, expected, identity)` writes `identity` (or clears it, for `None`) **only if the row still holds `expected`**, and says which happened:

- **One conditional statement.** `UPDATE … SET identity = $new WHERE key = $key AND identity = $expected`, or `AND identity IS NULL` when `expected` is `None`. Never read the row and then write it: two runs can interleave between the two.
- **Byte-for-byte comparison.** `COLLATE "C"` on PostgreSQL, `CAST(… AS BINARY)` on MySQL. A case-insensitive collation would match a different identity.
- **Report the outcome.** `IdentityWrite::Written` when the statement changed the row, `IdentityWrite::Conflict` when it matched none. `IdentityWrite::from_rows(n)` turns the affected-row count into one. Don't retry or overwrite on a conflict.

The package never asks to write the value the row is expected to hold already, so "changed" and "matched" are the same count on every driver. After `Written` it loads the tenant again with `find` and checks, in Rust, that `Tenant::database_identity` returns exactly the new value. After `Conflict`, provisioning fails with `TenancyError::IdentityConflict` before creating anything, and deprovisioning before dropping anything.

The same store, with the same contract, is used everywhere an identity is written:

- **A claim from the [pending pool](/database/pending-databases)** stores the new identity before the candidate is renamed. When another run stored first, the claim takes nothing: the candidate goes back to the pool, nothing is renamed, and with a role per tenant no role or account is made.
- **A tenant on a [registered server](/database/database-servers)** has its identity stored in the central row before anything is made on its server, so a losing run leaves no database and no account there.
- **With a role per tenant or a MySQL user per tenant**, a losing run makes no role, user or grant. Ordinary provisioning stores the identity before it creates anything; a claim stores it while holding the tenant's lock in the central lock table, and on a conflict releases that lock having renamed nothing.

### When another run got there first

`IdentityConflict` (`409`) means the run left nothing of its own behind: if it had already created the database when it found the row changed (a deprovision cleared the identity meanwhile, or the finder answered `Ignored` for a tenant that tracks identities), it dropped that database again, after checking its marker carries the run's own identity. The other run owns whatever database is there. Retry with `resume_provisioning`, or treat it as "already being set up":

```rust no_run
use laravel_rust_tenancy::{TenancyError, Tenant, Tenants};

async fn provision_once<T: Tenant>(tenants: &Tenants, tenant: &T) -> laravel::Result<()> {
    match tenants.provision(tenant).await {
        Ok(_) => Ok(()),
        // Another run is creating this tenant's database: it will finish the job.
        Err(error) if matches!(error.downcast_ref(), Some(TenancyError::IdentityConflict { .. })) => Ok(()),
        Err(error) => Err(error),
    }
}
```

### A finder written by hand

On PostgreSQL:

```rust no_run
use laravel::db::{self, col};
use laravel_rust_tenancy::resolvers::{IdentityWrite, TenantFinder};
use laravel_rust_tenancy::{StoredIdentity, Tenant, TenantKey};

#[derive(Clone, db::FromRow)]
struct Shop {
    slug: String,
    database_identity: Option<String>,
}

impl Tenant for Shop {
    fn tenant_key(&self) -> String {
        self.slug.clone()
    }

    fn database_identity(&self) -> StoredIdentity {
        StoredIdentity::from_column(self.database_identity.clone())
    }
}

struct Shops;

impl TenantFinder for Shops {
    type Tenant = Shop;

    async fn find(&self, key: &TenantKey) -> laravel::Result<Option<Shop>> {
        db::table("shops")
            .filter(col("slug").eq(key.as_str().to_owned()))
            .first()
            .await
    }

    async fn store_database_identity(
        &self,
        key: &TenantKey,
        expected: Option<&str>,
        identity: Option<String>,
    ) -> laravel::Result<IdentityWrite> {
        let holds = match expected {
            Some(expected) => {
                let expected = expected.to_owned();
                db::raw!("database_identity COLLATE \"C\" = {expected}")
            }
            None => db::raw!("database_identity IS NULL"),
        };
        let changed = db::table("shops")
            .filter(col("slug").eq(key.as_str().to_owned()))
            .filter(holds)
            .update(db::values! { database_identity: identity })
            .await?;
        Ok(IdentityWrite::from_rows(changed))
    }
}
```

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
- **Creating a database** (`Tenants::provision`, `resume_provisioning`, the `ProvisionTenant` job, `tenants:create-database`, `tenants:migrate-fresh`, `testing::with_tenant_database`) makes a new identity, stores it on the row, and only then creates the database and writes the same identity to its marker.
- **Continuing an existing database** (the same paths, plus `tenants:migrate`, `tenants:mark-ready`, `tenants:seed`, `tenants:down` and `tenants:up`) requires its marker to carry the identity stored on the row. With none stored, every existing database is refused, whatever its marker says: ready, `provisioning`, no identity, or no marker at all. A marker's identity is read as untrusted input: anything but 1 to 64 ASCII letters and digits counts as none.
- **`tenants:record-identity`** is the one exception, because an operator names the tenant: see below.
- **Deprovisioning** clears the row's identity before the database is dropped, so every process refuses the tenant from its next request. If the row can't be written, nothing is dropped.

## Upgrading existing tenants

Tenants that existed before you turned this on have no identity stored, so requests for them are refused with `DatabaseIdentityMismatch` until it's recorded. The error says the identity isn't recorded and names `tenants:record-identity --tenant=KEY`, and `tenants:doctor` lists every tenant whose database exists without one. Run, once, right after migrating the central database:

```bash
cargo run -- tenants:doctor
cargo run -- tenants:record-identity --all --dry-run
cargo run -- tenants:record-identity --all
```

`--dry-run` prints, for each tenant, what the command would do, and changes nothing: record the identity its database's marker already carries; write a new identity to a marker that has none, and record it; do nothing, because the identity is already recorded; or refuse, and why. It exits with 1 if any tenant would be refused. Without `--dry-run`, each line says the same as it acts. A marker without an identity is expected once, on the upgrade; at any other time it's what an orphan whose marker was tampered with looks like, so read those lines before running it for real.

It **adopts** each tenant's existing database: for a tenant with no identity stored and a ready database, it stores the marker's identity on the row. A ready database whose marker has no identity, including a PostgreSQL tenant from before beta.3 with no marker at all (ready because its tenant migrations are all applied), gets one first. A database that isn't ready is refused: if it's the tenant's own unfinished provisioning, drop it and provision again. A tenant with an identity stored is only checked.

::: warning `tenants:record-identity` adopts databases
It trusts that each tenant's existing database is its own. Run `tenants:doctor` first and drop any orphan, and don't run it with `--all` later on: a tenant created after its key's previous owner left a database behind would adopt that database too. To repair one tenant, name it with `--tenant=KEY`.
:::

## Applications that don't track identities

Return nothing (the default `Untracked`) and nothing changes from 0.1.0-beta.3: orphaned databases reach the next tenant with their key, and a tenant provisioned again under the same key can be served until the revalidation interval passes. The package logs one warning per process, at the first tenant it registers, that orphan protection is off. See [Orphaned databases](/database/creating-and-removing-tenants#orphaned-databases) for what to do instead.

## What it doesn't cover

- **Changes made outside the package.** A database dropped and recreated by hand, without the row being cleared or updated, is still noticed only at the next revalidation (or on SQLite, at once, by its file). Use `Tenants::deprovision` and `Tenants::provision`.
- **A tenant object loaded before the change.** The check uses the identity of the tenant value you pass to `tenancy::run`. Code that holds a tenant for a long time (a long-running job, say) keeps its identity; load the tenant again when it matters.
- **The marker belongs to the tenant.** Tenant code with raw SQL can change its own database's marker. It can make itself unreachable, but it can't make another database pass as its own: the identity a tenant is served under comes from its row, in the central database. Nor can it make its own database pass to the next tenant with its key: a tenant with no identity stored never continues an existing database, and `tenants:record-identity` is run by an operator who has checked `tenants:doctor`.
