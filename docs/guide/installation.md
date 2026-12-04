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

## Or let `tenancy:install` write the setup

In a new application, `tenancy:install` writes the [Quick start](./quick-start)'s first steps for you: a tenant model and its finder, the central migration for its table, and the configuration. `TenancyServiceProvider` refuses to boot until tenancy is configured, and the framework boots every provider before it runs a command, so the installer comes on its own provider, which checks nothing. Add it instead of `TenancyServiceProvider`:

```rust
Application::configure()
    .with_providers(|providers| {
        providers.add(laravel_rust_tenancy::install::Installer);
    })
```

```bash
cargo run -- tenancy:install
```

It writes two files, and refuses, writing neither, if `src/tenancy.rs` or a migration for the table is already there:

- **`src/tenancy.rs`**: the `Team` model (a `slug` key, a `name`, and in database-per-tenant mode a `database_identity`), its `Teams` finder (`tenant_finder!`), an empty `tenant_migrations()` to add your tenant migrations to, and `configure(builder)`, which adds `TenancyServiceProvider`, the central migrations, the configuration and the finder. The configuration is the Quick start's, for the default connection's driver: the template connection, the cache store, the central connection, `TENANCY_CENTRAL_DOMAINS` and `TENANCY_DATABASE_PREFIX`, and on SQLite a `database/tenants` directory. The central migrations are registered with the framework's module-level `laravel::db::migrations!(fn central_migrations = "database/tenancy_migrations")`, so they don't mix with your own `database/migrations`.
- **`database/tenancy_migrations/{date}_create_teams_table.rs`**: the tenants' table.

Then it prints what's left to do: replace `Installer` by passing your builder to `tenancy::configure(..)`, with `mod tenancy;` beside it; in database-per-tenant mode, the `DB_*_CONNECTION` lines for `.env`, which name your central connection; and `migrate` and `tenants:create-database --migrate`. Route tenant requests as the Quick start's step 5 shows.

| Option | Default | |
|---|---|---|
| `--model=NAME` | `Team` | The tenant model |
| `--finder=NAME` | the model with an `s` | The finder |
| `--table=TABLE` | the model in snake case with an `s` | The central table |
| `--key=COLUMN` | `slug` | The column that holds each tenant's key |
| `--single-database` | off | [Single-database mode](/single-database): no template, prefix or database identity |
| `--prefix=PREFIX` | `tenant_` | The tenant databases' prefix, which `TENANCY_DATABASE_PREFIX` overrides |
| `--central-domain=HOST` | `localhost` | A central host; repeat for more. `TENANCY_CENTRAL_DOMAINS` overrides them |
| `--dry-run` | off | Print the files and write nothing |

Names are checked before anything is written: Rust type names for the model and finder, `snake_case` for the table and key, a prefix of letters, digits and `_`, and plain host names. Tested on PostgreSQL, MySQL and SQLite, in both modes, by building a new application from what it writes, migrating it, and provisioning a tenant ([`scripts/install-check.sh`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/scripts/install-check.sh), which CI runs on PostgreSQL and SQLite).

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
