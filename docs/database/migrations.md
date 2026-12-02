# Migrations and console commands

## Creating databases and running tenant migrations

- `database::PostgresDatabaseManager` creates, drops and checks tenant databases. `PostgresDatabaseManager::from_config()` **refuses to create or drop any database whose name doesn't start with `database_prefix`**.
- `migrations::TenantMigrations` is a migration set registered explicitly, separate from the application's central migrations. Each migration runs in its own transaction and is recorded in the tenant database's `tenant_migrations` table, and a PostgreSQL advisory lock serialises runs against one tenant.

The framework's own migrator isn't public and runs only against the application's migration set, so tenant migrations can't use `migrate`. See [Version pairing](/reference/version-pairing#departures-from-the-package-development-guide).

## Register the finder and the tenant migrations

Register your finder, with enumeration, and your tenant migrations:

```rust
Application::configure()
    .with_providers(|providers| { providers.add(TenancyServiceProvider); })
    .with_services(|app| {
        app.instance(Tenants::new(Teams));        // Teams implements TenantFinder, including `chunk`
        app.instance(tenant_migrations());        // a TenantMigrations
    })
```

Where `tenant_migrations()` lists each migration by name:

```rust
pub fn tenant_migrations() -> TenantMigrations {
    TenantMigrations::new().add(
        "2026_12_02_000001_create_projects_table",
        tenant_migration!(create_projects_table::migrate),
    )
}
```

## Create the tenant databases and migrate them

Run the central migrations with the framework's `migrate`, then create and migrate every tenant's database:

```bash
cargo run -- migrate
```

```bash
cargo run -- tenants:create-database --migrate
```

`tenants:create-database --migrate` is idempotent: a database that exists is skipped, and migrations that ran are skipped. It's safe to re-run after a partial failure.

## Walking tenants

The commands that walk tenants read them with `TenantFinder::chunk(after, limit)`, `--chunk` at a time (default 100), so they never load every tenant at once. Implement `chunk` as a keyset query such as `WHERE key > $1 ORDER BY key LIMIT $2`.

`tenants:migrate`, `tenants:migrate:status`, `tenants:create-database` and `tenants:drop-database` **only run in database-per-tenant mode**. In single-database mode they fail with `RequiresDatabaseMode`, which names the mode, rather than run tenant migrations on the shared database. Migrate a single-database application with the framework's own `migrate`.

Every command and its options: [Console commands](/reference/console-commands).
