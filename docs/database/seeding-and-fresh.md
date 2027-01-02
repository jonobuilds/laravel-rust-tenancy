# Seeding and starting over

## Introduction

Two console commands help in development and when you set tenants up. `tenants:seed` runs tenant seeders, which fill a tenant's database with starting data, such as a first project for every team. `tenants:migrate-fresh` drops each tenant's database and builds it again from your tenant migrations.

The framework's `db:seed` and `#[seeder]` functions still seed the **central** database. Tenant seeders are registered separately, so a central seeder never runs in a tenant's database by accident.

## Writing tenant seeders {#tenant-seeders}

```rust no_run
use laravel::Application;
use laravel_rust_tenancy::seeders::TenantSeeders;
# use laravel::model::model;
#
# #[model]
# pub struct Project {
#     pub id: i64,
#     pub name: String,
# }

/// A first project for every team. Runs inside the tenant's scope, on its connection.
async fn welcome_project() -> laravel::Result<()> {
    Project::create().name("Welcome to your team").await?;
    Ok(())
}

let app = Application::configure()
    .with_services(|app| {
        app.instance(TenantSeeders::new().add("welcome_project", welcome_project));
    })
    .create();
```

A tenant seeder is an `async fn` with no arguments. Register your seeders as a `TenantSeeders` service, by name. They run in the order they're added.

Each seeder runs inside `tenancy::run` for the tenant: in database-per-tenant mode on the tenant's own database, and in single-database mode with the tenant in scope, so `for_tenant()` and the write guard apply.

## Running the seeders {#running-the-seeders}

```bash
cargo run -- tenants:seed                        # every seeder, every tenant
cargo run -- tenants:seed --tenant=acme          # one tenant
cargo run -- tenants:seed --seeder=welcome_project
```

- **A seeder name that isn't registered** fails before any tenant is touched.
- **In production** (`APP_ENV=production`) it needs `--force`, as `db:seed` does.
- **A tenant that isn't ready**, or whose [database identity](/database/database-identity) doesn't match, fails on its own line, and the others carry on. The command then exits with 1.

## Starting over: `tenants:migrate-fresh` {#starting-over-tenants-migrate-fresh}

```bash
cargo run -- tenants:migrate-fresh --tenant=acme --force --seed
```

For each selected tenant, it drops the tenant's database, creates it again, runs every tenant migration and marks it ready, then with `--seed` runs the tenant seeders.

::: danger Everything in the tenant's database is lost.
`tenants:migrate-fresh` is for development, demos and tests, and there is no undo. Name the tenant with `--tenant`, and back it up first with [`tenants:backup`](/features/backups) if its data matters.
:::

It refuses:

- **without `--force`**, doing nothing;
- **outside the `local` and `testing` environments** (`APP_ENV`), unless `--production` is given as well;
- **the central and template connections' databases**, by name and as the server sees them, as `tenants:drop-database` does;
- **a database that isn't the tenant's own**: when the tenant [stores its database identity](/database/database-identity) and the database carries another (or the tenant has none stored), it's refused with `DatabaseIdentityMismatch` and left alone;
- **in single-database mode**, with `RequiresDatabaseMode`: there's no tenant database to recreate.

Each tenant is refreshed on its own: one that fails is reported, and the others carry on.

### What carries over {#what-carries-over}

- **The recreated database has a new identity**, which is stored through the finder, as provisioning always does.
- **Files on disks are kept**, whatever `delete_storage_on_deprovision` says.
- **Maintenance carries over.** A tenant that was [down for maintenance](/features/maintenance) stays down in the new database, with its message and retry, until `tenants:up`. The state is in the database, so if the command fails while dropping it, the error says to run `tenants:down` again after the next try.

## Starting the whole application over {#starting-the-application-over}

The framework's `migrate:fresh` drops the central tables only. It would leave every tenant's database behind, with no tenant to own it. Drop them first:

```bash
cargo run -- tenants:drop-databases --force
cargo run -- tenants:pending-clear      # only with a pool of pending databases
cargo run -- migrate:fresh --seed
```

`tenants:drop-databases` drops every tenant's database, with the checks `tenants:drop-database` makes for one, and keeps the tenants' rows. Like that command, it also deletes the tenants' files on the disks in [`delete_storage_on_deprovision`](/features/storage#deleting-a-tenant-s-files-on-deprovision). Without `--force` it lists what it would drop. `--skip-tenant=acme` leaves one out.

### Dropping them from `migrate:fresh` itself {#migrate-fresh-drops-tenants}

To have `migrate:fresh` do all three, turn on `migrate_fresh_drops_tenants`:

```rust no_run
use laravel::Application;
use laravel_rust_tenancy::TenancyConfig;

let app = Application::configure()
    .with_config(|config, _env| {
        config.section_mut::<TenancyConfig>().migrate_fresh_drops_tenants = true;
    })
    .create();
```

The package then puts its own `migrate:fresh` in the framework's place, with the same options. It asks for confirmation in production as the framework's does, drops every tenant's database and every pending one, then drops the central tables and runs `migrate`.

- **If a tenant's database can't be dropped**, or the tenants can't be read, it stops and leaves the central tables, so the tenants' rows still say what's left.
- **`--keep-tenants`** leaves the tenants' databases, as the framework's command does. Use it when a migration failed halfway and there's no tenants table to read.
- **With `--database`** naming another connection than the central one, tenants aren't touched.

::: danger Every tenant's data is lost.
There is no undo, and the command runs in production too. Back the tenants up first with [`tenants:backup`](/features/backups) if their data matters, and copy their files yourself: a backup holds the database only.
:::
