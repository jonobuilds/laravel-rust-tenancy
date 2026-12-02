# Seeding and starting over

Two console commands for development and for setting tenants up: `tenants:seed` runs tenant seeders, and `tenants:migrate-fresh` drops each tenant's database and builds it again.

## Tenant seeders

The framework's `#[seeder]` functions seed the **central** database with `db:seed`. Tenant seeders are registered separately, as a `TenantSeeders` service, so a central seeder never runs in a tenant's database by accident:

```rust no_run
use laravel::Application;
use laravel_rust_tenancy::seeders::TenantSeeders;

/// Runs inside the tenant's scope, on its connection.
async fn welcome_project() -> laravel::Result<()> {
    laravel::db::default_connection()?
        .query("INSERT INTO projects (name) VALUES ('Welcome')")
        .statement()
        .await?;
    Ok(())
}

let app = Application::configure()
    .with_services(|app| {
        app.instance(TenantSeeders::new().add("welcome_project", welcome_project));
    })
    .create();
```

Seeders run in the order they're added. Each runs inside `tenancy::run` for the tenant: in database-per-tenant mode on the tenant's own database, and in single-database mode with the tenant in scope, so `for_tenant()` and the write guard apply.

```bash
cargo run -- tenants:seed                        # every seeder, every tenant
cargo run -- tenants:seed --tenant=acme          # one tenant
cargo run -- tenants:seed --seeder=welcome_project
```

A seeder name that isn't registered fails before any tenant is touched. In production (`APP_ENV=production`) it needs `--force`, as `db:seed` does. A tenant that isn't ready, or whose [database identity](/database/database-identity) doesn't match, fails on its own line and the others carry on; the command exits with 1.

## Starting over: `tenants:migrate-fresh`

```bash
cargo run -- tenants:migrate-fresh --tenant=acme --force --seed
```

For each selected tenant, it drops the tenant's database, creates it again, runs every tenant migration and marks it ready, then with `--seed` runs the tenant seeders. **Everything in the tenant's database is lost.** It's for development, demos and tests.

It refuses:

- **without `--force`**, doing nothing;
- **outside the `local` and `testing` environments** (`APP_ENV`), unless `--production` is given as well;
- **the central and template connections' databases**, by name and as the server sees them, as `tenants:drop-database` does;
- **a database that isn't the tenant's own**: when the tenant [stores its database identity](/database/database-identity) and the database carries another (or the tenant has none stored), it's refused with `DatabaseIdentityMismatch` and left alone;
- **in single-database mode**, with `RequiresDatabaseMode`: there's no tenant database to recreate.

The recreated database has a new identity, which is stored through the finder as provisioning always does. Files on disks are kept, whatever `delete_storage_on_deprovision` says. A tenant that was [down for maintenance](/features/maintenance) stays down in the new database, with its message and retry, until `tenants:up`. Each tenant is refreshed on its own: one that fails is reported, and the others carry on.
