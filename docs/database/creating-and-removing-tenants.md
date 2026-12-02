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

Validate a new key before you store it: `TenantKey::parse(&input.slug)?` refuses anything that isn't 1 to 64 lowercase ASCII letters, digits, `_` or `-`.

## Provisioning

`Tenants::provision(&tenant)` makes the tenant's database ready:

1. It creates the database if it's missing. On SQLite that's the tenant's file; see [SQLite](/database/sqlite).
2. It marks the database `provisioning`.
3. It runs the tenant migrations, when the application registers a `TenantMigrations` service.
4. It marks the database `ready`.

The whole run holds the tenant's migration lock, so two `provision` calls for one tenant take turns: one creates the database and runs the migrations, and the other finds nothing left to do. It returns a `ProvisionReport` with what it did.

```rust
use laravel::container::Inject;
use laravel_rust_tenancy::Tenants;

// `Team` as above.
async fn signup(tenants: Inject<Tenants>, slug: String, name: String) -> laravel::Result<String> {
    let slug = laravel_rust_tenancy::TenantKey::parse(&slug)?;
    let team = Team::create().slug(slug.to_string()).name(name).await?;
    let report = tenants.provision(&team).await?;
    Ok(report.to_string()) // "created database tenant_acme; migrated …"
}
```

**Provisioning is safe to run again after a partial failure, on every driver.** A database that exists is kept, migrations that ran are skipped, and the tenant stays not ready until a run finishes. On MySQL, a migration that failed part-way is [partially applied](/database/mysql#migrations-mysql-can-t-roll-back-schema-changes) and must be repaired before a run can pass it. Provisioning a tenant that's already ready runs only its pending migrations, and never makes it unready.

In single-database mode there are no tenant databases, and `provision` and `deprovision` fail with `RequiresDatabaseMode`.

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

The job carries only the key and runs centrally, even when dispatched inside a tenant scope. It loads the tenant with the `Tenants` service and provisions it. When the tenant's row is gone, it **fails for good**, without retries. Any other error is retried as the queue is configured, which is safe because provisioning carries on where it stopped.

## Not-ready tenants

Between the row being inserted and provisioning finishing, a request for the tenant fails with **`TenancyError::TenantNotReady`**: `503 Service Unavailable` by default, or `TenancyConfig::not_ready_status`. It fails before any tenant scope is entered, so it never falls through to the central database or another tenant's.

How the package knows, **without a query on every request**:

- Each tenant database has a one-row `tenant_provisioning` table, which provisioning writes `provisioning` to first and `ready` to last.
- A request reads it only when it **registers** the tenant's connection, which happens once per tenant per process (until the connection is evicted from the [cache](/database/connections)). Registration already connects once to check the database is the tenant's. Readiness adds a check that the database exists (a query on the central connection, or a file check on SQLite) and a read of the marker.
- After that the connection is cached and no request for a ready tenant pays anything more. Requests for a tenant that isn't ready pay the check each time, until it's ready.
- In the process that's provisioning, the connection provisioning registers stays not ready until it finishes, so a request there can't slip through early either.

A database with no marker but a `tenant_migrations` table counts as ready: that's a tenant provisioned before 0.1.0-beta.3. A database with neither is not ready. For a database made some other way, such as restored from a backup, call `provisioning::mark_ready` on a connection to it once it's complete.

`verify_tenant_database = false` turns these checks off with the identity check; only tests that never connect use it.

## Removing a tenant

`Tenants::deprovision(&tenant)` closes this process's pools for the tenant and drops its database. It **refuses the central and template connections' databases**, as `tenants:drop-database` does. A request still running for the tenant loses its database: its next query fails, and never reaches another database. Later requests for a tenant whose row remains get `TenantNotReady`. Delete the row too if the tenant is gone for good.

## The console commands

The commands run the same code as the API:

| Command | Runs |
|---|---|
| `tenants:create-database --migrate` | `provision` for each tenant |
| `tenants:create-database` | creates and marks each database `provisioning`, but doesn't migrate: the tenants stay not ready |
| `tenants:migrate` | migrates existing databases and marks them ready |
| `tenants:drop-database --tenant=KEY --force` | `deprovision` |

## The built-in tenant model

Applications that don't want their own tenant model can enable the **`default-tenant`** feature. It adds a central `tenants` table (`id`, a unique `key`, `name`, timestamps), its migration, the `TenantRecord` model and the `TenantRecords` finder. Optionally, a `tenant_domains` table plugs into `DomainResolver`. Both tables are central, and work on every driver and in both modes.

```toml
laravel-rust-tenancy = { version = "0.1.0-beta.3", features = ["default-tenant"] }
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
    tenants.provision(&acme).await?;
    Ok(())
}
```

`find_domain` looks hosts up on the central connection. In production, also trust the custom domains with `middleware.trust_hosts(..)`; see [Custom domains](/features/custom-domains).
