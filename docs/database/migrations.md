# Migrations {#migrations-and-console-commands}

## Introduction

Your application has two sets of migrations. **Central migrations** build the central database, with tables such as `teams`, and run with the framework's `migrate` as usual. **Tenant migrations** build each tenant's database, with tables such as `projects`, and run with `tenants:migrate`, once per tenant.

The two sets are kept apart on purpose, so a central migration never runs in a tenant's database, and a tenant migration never runs in the central one.

## Writing a tenant migration {#writing-a-tenant-migration}

```bash
cargo run -- make:tenant-migration create_projects_table
```

The command writes a file to `database/tenant_migrations`, named with the date and time, and prints the lines that register it. Fill in the columns:

```rust
// database/tenant_migrations/2026_12_02_000001_create_projects_table.rs
use laravel::db::Transaction;

pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.schema()
        .create("projects", |table| {
            table.id();
            table.string("name");
        })
        .await
}
```

A tenant migration is an `async fn` that takes the migration's transaction. List each one by name in a `TenantMigrations` set:

```rust
use laravel_rust_tenancy::migrations::TenantMigrations;
use laravel_rust_tenancy::tenant_migration;

pub fn tenant_migrations() -> TenantMigrations {
    TenantMigrations::new().add(
        "2026_12_02_000001_create_projects_table",
        tenant_migration!(create_projects_table::migrate),
    )
}
```

Migrations run forward only, in name order, which is why each name starts with its date. Each runs in its own transaction and is recorded in the tenant database's `tenant_migrations` table, so a migration that has run is never run again.

## Registering the finder and the tenant migrations {#register-the-finder-and-the-tenant-migrations}

```rust
Application::configure()
    .with_providers(|providers| { providers.add(TenancyServiceProvider); })
    .with_services(|app| {
        app.instance(Tenants::new(Teams));        // Teams implements TenantFinder, including `chunk`
        app.instance(tenant_migrations());        // a TenantMigrations
    })
```

The commands find your tenants through the `Tenants` service, so the finder must be able to list them: see [Walking tenants](#walking-tenants). `tenant_finder!` writes one that can.

## Creating the tenant databases and migrating them {#create-the-tenant-databases-and-migrate-them}

Run the central migrations with the framework's `migrate`, then create and migrate every tenant's database:

```bash
cargo run -- migrate
```

```bash
cargo run -- tenants:create-database --migrate
```

`tenants:create-database --migrate` provisions each tenant, and is idempotent: a database that exists is kept, and migrations that ran are skipped. It's safe to re-run after a partial failure. Until a tenant's run finishes, requests for it get `503`: see [Not-ready tenants](/database/creating-and-removing-tenants#not-ready-tenants).

New tenants don't need this: [`Tenants::provision`](/database/creating-and-removing-tenants#provisioning) creates a tenant's database, migrates it and marks it ready, and `Tenants::deprovision` drops it.

## Running new migrations {#running-new-migrations}

```bash
cargo run -- tenants:migrate
cargo run -- tenants:migrate --tenant=acme
cargo run -- tenants:migrate --skip-tenant=globex
cargo run -- tenants:migrate --concurrency=4
cargo run -- tenants:migrate:status
```

When you add a tenant migration, deploy it and run `tenants:migrate`. It runs pending migrations one tenant at a time, carries on past a tenant that fails, prints a summary, and exits with 1 if any tenant failed. `tenants:migrate:status` shows each migration's batch, `Pending`, or on MySQL `Partially applied`.

`--concurrency` migrates that many tenants at once. Each one needs database connections of its own, so keep it well under what your server allows.

Two runs against one tenant take turns on a per-tenant lock, so a deploy and a stray second run can't migrate one database at once.

With many tenants, run the migrations as a rollout instead: `tenants:migrate --rolling` migrates a canary tenant first, then the rest in batches on your queue workers, and you can pause, resume, cancel and retry it. See [Rolling migrations](/database/rolling-migrations).

::: warning MySQL can't roll back schema changes.
A tenant migration that fails part-way on MySQL is reported as partially applied, and must be repaired by hand before a run can pass it. See [MySQL](/database/mysql#migrations-mysql-can-t-roll-back-schema-changes).
:::

## Starting new tenants from a schema dump {#schema-dumps}

After a few years of tenant migrations, a new tenant runs every one. A **schema dump** gives it the finished tables at once. Write one from a tenant whose migrations have all run, and commit the file:

```bash
cargo run -- tenants:schema-dump --tenant=acme
```

It writes the tables, without their rows, to `database/schema/tenant-schema.sql`. On PostgreSQL it runs `pg_dump`, which must be at least as new as the server. Then register the file with your migrations:

```rust
TenantMigrations::new()
    .with_schema_dump(include_str!("../database/schema/tenant-schema.sql"))
    .add("2027_01_04_000000_add_due_date", add_due_date::up)
```

A database that no tenant migration has run on loads the dump, then runs the migrations it doesn't hold. Every other database is migrated as always. Once every tenant has the migrations in the dump, you can take them out of the application.

**A dump holds no rows**, so rows that a migration inserted aren't in it: put those in a [tenant seeder](/database/seeding-and-fresh). Nor does it hold what migrations granted or revoked, such as `REVOKE EXECUTE … FROM PUBLIC`: write a new migration for those after every dump, since a migration the dump lists doesn't run on new tenants. It's for one driver, and it isn't loaded into [a tenant's schema](/database/tenant-schemas), which still needs every migration registered.

## Walking tenants {#walking-tenants}

The commands that walk tenants read them with `TenantFinder::chunk(after, limit)`, `--chunk` at a time (default 100), so they never load every tenant at once. Implement `chunk` as a keyset query such as `WHERE key > $1 ORDER BY key LIMIT $2`, or let [`tenant_finder!`](/database/creating-and-removing-tenants#the-row-and-the-finder) write it.

`tenants:migrate`, `tenants:migrate:status`, `tenants:create-database` and `tenants:drop-database` **only run in database-per-tenant mode**. In single-database mode they fail with `RequiresDatabaseMode`, which names the mode, rather than run tenant migrations on the shared database. Migrate a single-database application with the framework's own `migrate`.

Every command and its options: [Console commands](/reference/console-commands).

## Under the hood

### The pieces {#creating-databases-and-running-tenant-migrations}

- `database::AnyDatabaseManager::from_config()` is the manager for the template connection's driver: `PostgresDatabaseManager`, `MySqlDatabaseManager` or `SqliteDatabaseManager`. It **refuses to create or drop any database whose name doesn't start with `database_prefix`**.
- `migrations::TenantMigrations` is a migration set registered explicitly, separate from the application's central migrations.
- The per-tenant lock is, on [PostgreSQL](/database/postgresql#the-migration-lock), an advisory lock, or with a role per tenant a lock table in the tenant's database; on [MySQL](/database/mysql#migrations-mysql-can-t-roll-back-schema-changes), a `GET_LOCK` named after the database; on [SQLite](/database/sqlite#migrations), a `BEGIN IMMEDIATE` transaction on a lock table in a lock file beside the tenant's file.

### Why not `migrate`

The framework's own migrator isn't public and runs only against the application's migration set, so tenant migrations can't use `migrate`. See [Version pairing](/reference/version-pairing#departures-from-the-package-development-guide).
