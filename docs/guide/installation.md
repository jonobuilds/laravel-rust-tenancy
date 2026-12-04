# Installation

**The package's minor version follows the framework's.** `laravel-rust-tenancy` 0.2 pairs with `laravel-rust` 0.2, starting with 0.2.0-beta.1 for `laravel-rust` 0.2.0. 0.1.0-beta.10 is the last release for `laravel-rust` 0.1 (0.1.6), and stays available for applications that haven't moved. See [Version pairing](/reference/version-pairing).

## Requirements

- Rust 1.99 or newer
- `laravel-rust` `=0.2.0` (see [Version pairing](/reference/version-pairing))
- PostgreSQL, MySQL (8.4 is tested; not MariaDB) or SQLite

## Add the package and its provider

```toml
[dependencies]
laravel = { package = "laravel-rust", version = "=0.2.0", default-features = false, features = ["database-postgres"] }
laravel-rust-tenancy = "0.2.0-beta.1"
```

For MySQL or SQLite, swap both features, as the driver pages show: [PostgreSQL](/database/postgresql), [MySQL](/database/mysql), [SQLite](/database/sqlite). The central and template connections must use the same driver; the application refuses to boot otherwise.

```rust
Application::configure()
    .with_providers(|providers| {
        providers.add(TenancyServiceProvider);
    })
```

Each release of `laravel-rust-tenancy` supports exactly one `laravel-rust` version. **Upgrade the two together.** See [Version pairing](/reference/version-pairing).

## Features

| Feature | Default | What it adds |
|---|---|---|
| `postgres` | Yes | PostgreSQL: `PostgresDatabaseManager`, the migrator's advisory lock, and the PostgreSQL SQL dialect for the query guards. See [PostgreSQL](/database/postgresql) |
| `mysql` | No | MySQL: `MySqlDatabaseManager`, the migrator's `GET_LOCK`, and the MySQL dialect. See [MySQL](/database/mysql) |
| `sqlite` | No | SQLite: `SqliteDatabaseManager` (one file per tenant), the migrator's lock file, and the SQLite dialect. See [SQLite](/database/sqlite) |
| `default-tenant` | No | A ready-made central tenant model: the `tenants` and optional `tenant_domains` tables, `TenantRecord` and `TenantRecords`. See [Creating and removing tenants](/database/creating-and-removing-tenants#the-built-in-tenant-model) |
| `redis` | No | The `tenancy-redis` cache driver: a tenant-segmented Redis store. See [Cache, locks and rate limits](/features/cache) |
| `testing` | No | Test helpers for applications: `testing::as_tenant` and `testing::with_tenant_database`. Enable it in dev-dependencies only, with your driver feature. See [Testing](/features/testing) |

```toml
[dev-dependencies]
laravel-rust-tenancy = { version = "0.2.0-beta.1", features = ["testing"] }
```

Next: the [Quick start](./quick-start).
