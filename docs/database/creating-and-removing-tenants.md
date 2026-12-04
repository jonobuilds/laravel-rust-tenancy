# Creating and removing tenants

A tenant has two parts: **a row** in the central database, which says the tenant exists, and in database-per-tenant mode **its own database**, which holds its data. This page covers both, from signup to removal.

## The row and the finder

The row is yours: any model that implements `Tenant`. The package finds it through the `TenantFinder` you register with `Tenants::new(..)` and pass to `InitializeTenancy`.

For the common case, a model whose tenant key is one column, `tenant_finder!` writes the finder:

```rust
use laravel::model::model;
use laravel_rust_tenancy::{Tenant, tenant_finder};

#[model]
pub struct Team {
    pub id: i64,
    pub slug: String,
    pub name: String,
}

impl Tenant for Team {
    fn tenant_key(&self) -> String {
        self.slug.clone()
    }
}

tenant_finder!(
    /// Finds teams by slug.
    pub Teams, Team, slug
);
```

`Teams` finds a team by `slug`, and walks teams in `slug` order with a keyset query, as the console commands need. Implement `TenantFinder` by hand for anything else, such as a soft-deleted row or a key spread over several columns.

Validate a new key before you store it: `TenantKey::parse(&input.slug)?` refuses anything that isn't 1 to 64 lowercase ASCII letters, digits, `_` or `-`, and a [reserved key](#reserved-keys).

**Give the key column a binary collation** (`C` on PostgreSQL, `utf8mb4_bin` on MySQL; SQLite's default compares bytes). Keys may hold `-` and `_`, which linguistic collations order differently from their bytes. `tenant_finder!` compares and orders by bytes whatever the column's collation, and the package checks every chunk is in byte order; a hand-written finder must do the same, or `ChunkOutOfOrder` stops every command that walks tenants. The `default-tenant` feature's `tenants.key` is declared that way.

### Reserved keys

`TenancyConfig::reserved_keys` lists keys that are never tenants: by default `www`, `api`, `admin`, `app`, `mail`, `ftp`, `static`, `assets`, `cdn`, `status`, `docs` and `central`. Inside the application `TenantKey::parse` refuses them with `ReservedKey` (`404`), and every key the package uses passes through it, so a reserved key never resolves as a tenant, can't be entered and can't be provisioned. Add your own names, such as `billing`, to the list; a signup route should answer a reserved slug with a validation error, as the example's does.

## Provisioning

There are two entry points, one for each situation:

- **`Tenants::provision(&tenant)` provisions a new tenant.** It creates the tenant's database, marks it `provisioning` with a random identity, runs the tenant migrations (when the application registers a `TenantMigrations` service), and marks it `ready`. **The database must not exist**: when it does, `provision` fails with `TenancyError::DatabaseExists` (`409`) and leaves it alone. A new tenant never adopts an existing database, or the data in it.
- **`Tenants::resume_provisioning(&tenant, if_ready)` continues or repairs an existing tenant's provisioning**: it creates the database if it's missing, runs the pending migrations and marks it ready. A database that's already marked `ready` is refused with `AlreadyProvisioned` unless `if_ready` is `IfReady::Migrate`: only the caller knows whether a ready database belongs to this tenant or was left behind by an earlier owner of the key. For a tenant that [tracks database identities](/database/database-identity), an existing database is continued only when its marker carries the identity stored on the row, whatever `if_ready` says.

- **`Tenants::provision_from_pending(&tenant)` provisions a new tenant from the [pending pool](/database/pending-databases)** on PostgreSQL and SQLite: a database made and migrated ahead of time, renamed to the tenant's. With the pool off or empty it's `provision`, and the report's `from_pool` is `false`. It refuses an existing database just as `provision` does.

On SQLite the database is the tenant's file; see [SQLite](/database/sqlite). Each run holds the tenant's migration lock, so runs for one tenant take turns. Both return a `ProvisionReport` with what they did.

```rust
use laravel::container::Inject;
use laravel_rust_tenancy::{TenancyError, Tenants};

// `Team` as above.
async fn signup(tenants: Inject<Tenants>, slug: String, name: String) -> laravel::Result<String> {
    let slug = laravel_rust_tenancy::TenantKey::parse(&slug)?;
    let team = Team::create().slug(slug.to_string()).name(name).await?;
    match tenants.provision(&team).await {
        Ok(report) => Ok(report.to_string()), // "created database tenant_acme; migrated …"
        Err(error) if matches!(error.downcast_ref(), Some(TenancyError::DatabaseExists { .. })) => {
            // An earlier tenant's database is still there: don't hand it to this one.
            Team::query().filter(Team::id.eq(team.id)).delete().await?;
            Err(laravel::abort_with(409, "that name can't be used yet"))
        }
        Err(error) => Err(error),
    }
}
```

**Resuming is safe after a partial failure, on every driver.** A database that exists is kept, migrations that ran are skipped, and the tenant stays not ready until a run finishes. On MySQL, a migration that failed part-way is [partially applied](/database/mysql#migrations-mysql-can-t-roll-back-schema-changes) and must be repaired before a run can pass it. A ready tenant is never made unready, and a ready tenant whose later migration fails stays ready and is served: `tenants:migrate` reports the failure.

In single-database mode there are no tenant databases, and `provision`, `resume_provisioning` and `deprovision` fail with `RequiresDatabaseMode`.

### Two runs for one tenant at once

Runs for one tenant take turns on its migration lock, but a tenant that [stores its database identity](/database/database-identity) stores a new identity on its row **before** it creates the database, outside the lock. That store is a **compare-and-set**: it writes only if the row still holds what the run loaded the tenant with. Of two runs started together for a tenant with no database (a signup route and a `ProvisionTenant` job, say), the first to store its identity creates the database; the other finds the row changed, creates nothing, and fails with **`TenancyError::IdentityConflict`** (`409`). The tenant ends up with one database, carrying the identity on its row.

`IdentityConflict` is safe to retry: load the tenant again and call `resume_provisioning`, which continues the other run's database once its marker carries the identity the row now holds. The queue retries the `ProvisionTenant` job on it: the retry continues the other run's database, or stops with `AlreadyProvisioned` if that run has already made it ready. A signup route can treat it as "already being set up" (see [Database identity](/database/database-identity#when-another-run-got-there-first) for an example).

This needs a finder whose `store_database_identity` keeps the [compare-and-set contract](/database/database-identity#the-compare-and-set-contract). `tenant_finder!(.., identity = column)` and the built-in model do. A finder that doesn't store identities at all (the default, which returns `IdentityWrite::Ignored`) gets no protection here: in releases up to 0.1.0-beta.5, two runs could leave such a tenant's row holding the losing run's identity, refused on every path with `DatabaseIdentityMismatch`. If a tenant ever ends up that way (from an older release, or a hand-written finder that doesn't compare), recover by either:

- **Starting again**, if the database holds nothing yet: `tenants:drop-database --tenant=KEY --force`, then provision the tenant again.
- **Keeping the database**: clear the row's identity (`UPDATE tenants SET database_identity = NULL WHERE "key" = 'KEY'` with the built-in model; on MySQL quote `key` with backticks), check with `tenants:record-identity --tenant=KEY --dry-run` that it would record the marker's identity, then run it without `--dry-run`. Do this only for a tenant you've just seen fail this way.

### From a queued job

A busy signup route shouldn't wait for a database to be created. Dispatch the `ProvisionTenant` job instead, after inserting the row:

```rust
use laravel_rust_tenancy::TenantKey;
use laravel_rust_tenancy::provisioning::ProvisionTenant;

async fn after_signup(key: &TenantKey) -> laravel::Result<()> {
    ProvisionTenant::new(key).dispatch().await?;
    Ok(())
}
```

The job carries only the key and runs centrally, even when dispatched inside a tenant scope. It loads the tenant with the `Tenants` service and calls `resume_provisioning` with `IfReady::Refuse`. When the tenant's row is gone, it **fails for good**, without retries. Any other error is retried as the queue is configured, which is safe because provisioning carries on where it stopped. A database already marked ready (left behind by an earlier tenant with the key) is refused, never adopted.

## Not-ready tenants

Between the row being inserted and provisioning finishing, a request for the tenant fails with **`TenancyError::TenantNotReady`**: `503 Service Unavailable` by default, or `TenancyConfig::not_ready_status`. It fails before any tenant scope is entered, so it never falls through to the central database or another tenant's.

How the package knows, **without a query on every request**:

- Each tenant database has a one-row `tenant_provisioning` table, which provisioning writes `provisioning` to first, with a random **identity** for that database, and `ready` to last.
- A request reads it when it **registers** the tenant's connection. Registration already connects once to check the database is the tenant's. Readiness adds a check that the database exists (a query on the central connection, or a file check on SQLite) and a read of the marker; the identity is recorded.
- After that the connection is cached, and a request for a ready tenant pays nothing more until the next [check](#readiness-is-per-process). Requests for a tenant that isn't ready pay the check each time, until it's ready.
- In the process that's provisioning, the connection provisioning registers stays not ready until it finishes, so a request there can't slip through early either.

A database with no marker isn't ready, with one exception for upgrades: on PostgreSQL, a tenant provisioned before 0.1.0-beta.3 has no marker, and counts as ready while every registered tenant migration is recorded as applied. Run `tenants:mark-ready` once after upgrading to give those tenants a marker (see the [upgrade guide](/project/upgrade-guide)). For a database made some other way, such as restored from a backup, run `tenants:mark-ready --tenant=KEY`, which checks its migrations first, or call `provisioning::mark_ready` on a connection to it once it's complete. For a tenant that [tracks database identities](/database/database-identity), use `tenants:record-identity --tenant=KEY` instead: `tenants:mark-ready` refuses a database whose identity isn't the one stored for the tenant.

The checks need a connection to the tenant's database. `check_tenant_readiness = false` turns them off, and `verify_tenant_database = false` turns off the check that the server reports the tenant's database; each is independent, and only tests that never connect turn them off.

### Readiness is per process

Each process (each web server, queue worker or command) keeps its own record of which tenants are ready. Another process may drop a tenant's database and create it again, so a registered connection is **checked again**, with a fresh connection, at the first scope entry after `readiness_revalidate_interval` (30 seconds by default), and at the first entry after a query on it failed: the database must still be ready, with the identity registered. If not, the connection is forgotten and registered afresh, which fails with `TenantNotReady` until the new database is provisioned. Within the interval a process can still enter a tenant whose database was just dropped. Its queries fail only while the database is missing or lacks what they ask for; they never reach the central database or another tenant's. **Within the interval, a tenant re-provisioned under the same key can be served mid-provisioning.** If another process drops the database and starts provisioning a new one, a process that has the tenant registered serves the new database as soon as it has the tables a query asks for, while its marker still says `provisioning`. On MySQL a pooled session survives the drop and keeps using the new database; on PostgreSQL this happens when the process holds no open connection to the tenant. The data is that key's new database, never another key's. **A tenant that [stores its database identity](/database/database-identity) closes this:** deprovisioning clears the row's identity and provisioning stores the new one, the row is loaded on every request, and a process whose cached connection carries another identity checks the database afresh at once. Without it, set `readiness_revalidate_interval` to zero if your application reuses keys, which checks on every entry. On SQLite every scope entry also re-runs the path check and compares the file's device and inode, so a dropped and recreated file is never served from an old connection; see [SQLite](/database/sqlite#more-than-one-process).

## Removing a tenant

**Deprovision first, then delete the row.**

`Tenants::deprovision(&tenant)` closes this process's pools for the tenant and drops its database. It **refuses the central and template connections' databases**, as `tenants:drop-database` does. A request still running for the tenant loses its database: its next query fails, and never reaches another database. Later requests for a tenant whose row remains get `TenantNotReady`. Then delete the row.

Before it changes anything, `Tenants::deprovision` checks that the database under the tenant's name is the tenant's: its marker must carry the identity stored for the tenant (any marker that isn't pending for a tenant that doesn't track identities). Otherwise it fails with `DatabaseNotOwned`, having changed nothing. Then, in order:

1. The database's marker says `dropping`, under its migration lock. From then on requests get `TenantNotReady`, and provisioning, `tenants:migrate` and `tenants:mark-ready` refuse it.
2. The tenant's [stored database identity](/database/database-identity) is cleared, through the finder, so every process refuses the tenant from its next request. If the row can't be written, nothing is dropped.
3. The database is dropped, then the tenant's accounts and files.

**A deprovision that stops part-way is finished by running it again.** After step 1 or 2 the database is intact and refused everywhere. Run `Tenants::deprovision` (or `tenants:drop-database --tenant=KEY --force`) again: a database whose marker says `dropping` is accepted with no identity stored, since only a deprovision that had checked it writes that, and the drop completes.

Deleting the row first leaves an **orphaned database**. `provision` refuses it for the next tenant that takes the key (`DatabaseExists`). What happens next depends on whether your tenants store their database identity. See [Orphaned databases](#orphaned-databases).

### Orphaned databases

**With a [stored database identity](/database/database-identity)** (the built-in tenant model, and any tenant that returns one from `Tenant::database_identity`), the next tenant with the key never gets the orphan. Its row has no identity, or another one, so requests for it are refused with `DatabaseIdentityMismatch` (`500`), and `tenants:create-database`, `tenants:migrate`, `tenants:mark-ready` and the `ProvisionTenant` job refuse the database too. An operator checks the orphan's data and drops it with `tenants:drop-database --tenant=KEY --force --orphan`; the new tenant can then be provisioned.

**Without one** (`StoredIdentity::Untracked`, the default), a database left behind after its tenant's row is deleted is served to the next tenant created with that key. Readiness then belongs to the database, not to the row: as soon as a new row with the key exists, a request for it finds the old database, reads `ready`, and is served the previous owner's data, whether `provision` was refused or never called. `tenants:create-database --migrate` and `tenants:migrate` continue with it too. The package logs a warning once per process that orphan protection is off. In that case:

- **Deprovision before deleting the row**, every time. Never delete a tenant's row on its own.
- **Run `tenants:doctor`** in your deploy checks or on a schedule. It lists every database under the tenant prefix whose key has no tenant row, and exits with 1 when it finds one. Check an orphan's data, then drop it with `tenants:drop-database --tenant=KEY --orphan --force`.
- If your application lets a key be reused (a team slug, say), check that no database exists for it before inserting the new row, and refuse or clean up first, as the example's signup does.

## The console commands

The commands run the same code as the API:

| Command | Runs |
|---|---|
| `tenants:create-database --migrate` | `resume_provisioning` with `IfReady::Migrate` for each tenant: creates a missing database, and continues with one that exists |
| `tenants:create-database` | creates and marks each database `provisioning`, but doesn't migrate: the tenants stay not ready |
| `tenants:migrate` | migrates existing databases and marks them ready |
| `tenants:mark-ready` | marks fully migrated databases ready, for upgrades and restored databases |
| `tenants:record-identity --tenant=KEY` or `--all` | stores existing databases' identities on their rows, for upgrades to beta.4; see [Database identity](/database/database-identity#upgrading-existing-tenants) |
| `tenants:drop-database --tenant=KEY --force` | `deprovision` |

The commands work on tenants the finder knows, so they continue with existing databases (`IfReady::Migrate`).

## The built-in tenant model

Applications that don't want their own tenant model can enable the **`default-tenant`** feature. It adds a central `tenants` table (`id`, a unique `key`, `name`, the database identity, an optional [primary domain](/features/custom-domains#a-tenant-s-primary-domain), timestamps), its migrations, the `TenantRecord` model and the `TenantRecords` finder. Optionally, a `tenant_domains` table plugs into `DomainResolver`. Both tables are central, and work on every driver and in both modes.

```toml
laravel-rust-tenancy = { version = "0.2.0-beta.3", features = ["default-tenant"] }
```

```rust
use laravel::Application;
use laravel_rust_tenancy::default_tenant::{self, TenantRecords};
use laravel_rust_tenancy::middleware::InitializeTenancy;
use laravel_rust_tenancy::resolvers::DomainResolver;
use laravel_rust_tenancy::{TenancyServiceProvider, Tenants};

fn app() -> Application {
    Application::configure()
        .with_providers(|providers| {
            providers.add(TenancyServiceProvider);
        })
        .with_migrations(default_tenant::migrations())
        .with_migrations(default_tenant::domain_migrations()) // optional
        .with_services(|app| {
            app.instance(Tenants::new(TenantRecords));
        })
        .with_routing(|routing, _config| {
            routing.routes(|route| {
                route
                    .middleware(InitializeTenancy::new(
                        DomainResolver::new(default_tenant::find_domain),
                        TenantRecords,
                    ))
                    .group(|route| {
                        route.get("/", || async { "a tenant's page" });
                    });
            });
        })
        .create()
}
```

The central `migrate` command creates the tables. Then:

```rust
use laravel_rust_tenancy::Tenants;
use laravel_rust_tenancy::default_tenant::{TenantDomain, TenantRecord};

async fn onboard(tenants: &Tenants) -> laravel::Result<()> {
    let acme = TenantRecord::register("acme", "Acme").await?; // validates the key
    TenantDomain::attach("acme.example.com", "acme").await?; // stored normalised
    tenants.provision(&acme).await?; // a new tenant: its database must not exist
    Ok(())
}
```

`attach` refuses an empty host and the [central domains](/reference/configuration) (`DomainNotAllowed`), and `find_domain` never resolves them, whatever the table holds. `find_domain` looks hosts up on the central connection. In production, also trust the custom domains with `middleware.trust_hosts(..)`; see [Custom domains](/features/custom-domains).
