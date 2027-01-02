# Installation

## Introduction

`laravel-rust-tenancy` is a Cargo package you add beside `laravel-rust`, plus one service provider you register in your application. This page lists what you need, the lines for `Cargo.toml`, and the package's optional features.

In a new application, the `tenancy:install` command can also write the tenant model, its finder, its migration and the configuration for you.

Starting from one of Laravel's Rust starter kits? Follow [Starting from a Laravel starter kit](./starter-kits) instead: a starter already has the framework line, and the Flux React one needs moving to framework 0.3 first.

## Requirements

- Rust 1.99 or newer.
- `laravel-rust` `=0.7.0`. Each release of this package supports exactly one `laravel-rust` version: see [Version pairing](/reference/version-pairing).
- PostgreSQL, MySQL or SQLite. CI tests MySQL 8.4. MariaDB isn't supported.

## Adding the package {#add-the-package-and-its-provider}

Add the package beside `laravel-rust` in `Cargo.toml`:

```toml
[dependencies]
laravel = { package = "laravel-rust", version = "=0.7.0", default-features = false, features = ["database-postgres"] }
laravel-rust-tenancy = "0.7.0-beta.4"
```

That's PostgreSQL, the default. For MySQL or SQLite, swap both features as the driver pages show: [PostgreSQL](/database/postgresql), [MySQL](/database/mysql), [SQLite](/database/sqlite). The central and template connections must use the same driver, or the application refuses to boot.

Then register the provider in your application's builder:

```rust
use laravel::Application;
use laravel_rust_tenancy::TenancyServiceProvider;

Application::configure()
    .with_providers(|providers| {
        providers.add(TenancyServiceProvider);
    })
```

The provider refuses to boot until tenancy is configured. The [Quick start](./quick-start) shows the configuration.

**Upgrade the two packages together.** The package's minor version follows the framework's: `laravel-rust-tenancy` 0.2 pairs with `laravel-rust` 0.2. [Version pairing](/reference/version-pairing) lists every pair.

## Letting the installer write the setup {#or-let-tenancy-install-write-the-setup}

In a new application, `tenancy:install` writes the [Quick start](./quick-start)'s first steps for you. Register its provider, `Installer`, instead of `TenancyServiceProvider`:

```rust
Application::configure()
    .with_providers(|providers| {
        providers.add(laravel_rust_tenancy::install::Installer);
    })
```

Then run it:

```bash
cargo run -- tenancy:install
```

`Installer` registers only `tenancy:install` and checks nothing. It exists because `TenancyServiceProvider` refuses to boot until tenancy is configured, and the framework boots every provider before it runs a command.

### What it writes

It writes:

- **`src/tenancy.rs`**: the `Team` model, its `Teams` finder, `tenant_migrations()` for your tenant migrations, and a `configure(builder)` function that adds `TenancyServiceProvider`, the central migrations, the configuration and the finder.
- **`database/tenancy_migrations/{date}_create_teams_table.rs`**: the central migration for the tenants' table.
- **`database/tenancy_migrations/{date}_create_cache_table.rs`**, in database-per-tenant mode when none of your migrations creates the cache tables: the framework's `cache` and `cache_locks` tables, for the default cache store.
- With `--users`, **`database/tenant_migrations/{date}_create_users_table.rs`**: each tenant's `users` table, registered in `tenant_migrations()`.
- **`.agents/skills/laravel-rust-tenancy/SKILL.md`**, when `.agents/skills` exists: the [agent skill](#the-agent-skill).

It never overwrites a file. If `src/tenancy.rs` exists, or a migration it would write is already there under any date, it stops and writes none of them. An existing skill is left as it is, and the rest is written.

It reads `Cargo.toml`, `.env` and, in an application laid out like Laravel's starter kits, `src/app.rs`, `src/lib.rs` and `src/routes/web.rs`, to tailor what it prints. It never writes them.

The `Team` model has a `slug` key and a `name`, and in database-per-tenant mode a `database_identity` (see [Database identity](/database/database-identity)). The finder is written by `tenant_finder!`.

The configuration is the Quick start's, for your default connection's driver. The default connection becomes the central connection (the one that holds data belonging to no tenant), and the central domains come from `TENANCY_CENTRAL_DOMAINS`. In database-per-tenant mode it also makes a copy of the central connection the template connection, `tenant_template` (the connection every tenant connection copies), sets a [default cache store](#the-default-cache-store) that keeps tenants apart, reads the prefix from `TENANCY_DATABASE_PREFIX`, and on SQLite puts the tenants' files in `database/tenants`.

The central migrations are registered with the framework's `laravel::db::migrations!(fn central_migrations = "database/tenancy_migrations")`, so they stay apart from your own `database/migrations`.

### The default cache store {#the-default-cache-store}

Laravel's password reset keeps its tokens in the default cache store, and its rate limits count there. So the store the installer sets must keep each tenant's entries apart, keep them across a restart, and be shared by every server: a reset link emailed before a deploy, or opened on another server, must still work. It sets [`tenancy-database`](/features/cache#using-the-database), rows in the central `cache` table, or [`tenancy-redis`](/features/cache#using-redis) when your default cache store is already Redis. Under `APP_ENV=testing` it uses the in-memory store, so tests need no tables.

### Users in each tenant's database {#users}

With `--users`, each tenant's database gets its own `users` table, and `users` is declared a [tenant table](/database/tenant-tables). The same email can sign up on two tenants, and each account signs in on its own tenant only. It's what the [starter kits guide](./starter-kits#giving-each-tenant-its-own-users) recommends: a central `users` table means one account signs in on every tenant, because the package doesn't check membership in database-per-tenant mode. If a central migration of yours creates `users`, it says to remove the table there.

### The agent skill {#the-agent-skill}

Laravel's starter kits keep instructions for coding agents in `.agents/skills`. When that directory exists, the installer adds `laravel-rust-tenancy/SKILL.md`: the package's rules in brief (tenant and central routes, tenant models, work that leaves the request, users, the cache, commands), with links to this site. Its text ships inside the crate, so it matches the version you installed; it's marked with that version. It's yours to edit, and the installer never overwrites it. `--no-skill` skips it.

### What to do next

When it's done, the command prints the steps that are left:

1. Replace `Installer` in your builder by passing the builder to `tenancy::configure(..)`, with `mod tenancy;` beside it:

   ```rust
   mod tenancy;

   tenancy::configure(Application::configure() /* … */)
   ```

2. On SQLite in database-per-tenant mode, create the `database/tenants` directory.

3. In database-per-tenant mode, set the `.env` lines it prints. They pin the framework's database-backed drivers to your central connection, without which the application refuses to boot: see [Pinning central drivers](/database/pinning-central-drivers). It reads your `.env` and says which lines to add and which to change where they are: the first assignment of a name is the one that counts, so a line added at the end doesn't replace an empty one above it.

4. Run the central migrations, add a team, and create its database:

   ```bash
   cargo run -- migrate
   cargo run -- tenants:create-database --migrate
   ```

   In single-database mode, run `migrate` only. Every tenant table then needs a column that holds the tenant's key, `tenant_id` by default ([`tenant_column`](/reference/configuration)): see [Single-database mode](/single-database).

5. If `.env` has no `APP_KEY`, generate one. The `web` route group needs it, and every request there fails without it:

   ```bash
   cargo run -- key:generate
   ```

Then route tenant requests through `InitializeTenancy`, as the [Quick start](./quick-start#configuring-the-application) shows.

### Options

| Option | Default | |
|---|---|---|
| `--model=NAME` | `Team` | The tenant model |
| `--finder=NAME` | the model with an `s` | The finder |
| `--table=TABLE` | the model in snake case with an `s` | The central table |
| `--key=COLUMN` | `slug` | The column that holds each tenant's key |
| `--single-database` | off | [Single-database mode](/single-database): no template, prefix or database identity |
| `--prefix=PREFIX` | `tenant_` | The tenant databases' prefix, which `TENANCY_DATABASE_PREFIX` overrides |
| `--central-domain=HOST` | `localhost` | A central host; repeat for more. `TENANCY_CENTRAL_DOMAINS` overrides them |
| `--users` | off | [Users in each tenant's database](#users). Database-per-tenant mode only |
| `--no-skill` | off | Don't write the [agent skill](#the-agent-skill) |
| `--dry-run` | off | Print the files and write nothing |

For example, a tenant model called `Organization`, keyed by `handle`, served centrally at `example.com`:

```bash
cargo run -- tenancy:install --model=Organization --key=handle --central-domain=example.com
```

The names are checked before anything is written:

- the model and finder are Rust type names: an upper-case letter, then letters and digits. The finder's name must differ from the model's;
- the table and key are `snake_case`. The key can't be `id`, `name` or `database_identity`, which the model already has;
- the prefix is letters, digits and `_`, and can't be empty in database-per-tenant mode;
- each central domain is a host name: letters, digits, `.`, `-` and an optional `:port`;
- `--users` and `--single-database` don't go together: see [Single-database mode](/single-database#keep-users-inside-their-tenant).

It also refuses when the default connection is MariaDB.

## Optional features {#features}

| Feature | Default | What it adds |
|---|---|---|
| `postgres` | Yes | PostgreSQL: `PostgresDatabaseManager`, the migrator's advisory lock, and the PostgreSQL SQL dialect for the query guards. See [PostgreSQL](/database/postgresql) |
| `mysql` | No | MySQL: `MySqlDatabaseManager`, the migrator's `GET_LOCK`, and the MySQL dialect. See [MySQL](/database/mysql) |
| `sqlite` | No | SQLite: `SqliteDatabaseManager` (one file per tenant), the migrator's lock file, and the SQLite dialect. See [SQLite](/database/sqlite) |
| `default-tenant` | No | A ready-made central tenant model: the `tenants` and optional `tenant_domains` tables, `TenantRecord` and `TenantRecords`. See [Creating and removing tenants](/database/creating-and-removing-tenants#the-built-in-tenant-model) |
| `redis` | No | The `tenancy-redis` cache driver: a tenant-segmented Redis store. See [Cache, locks and rate limits](/features/cache) |
| `ai` | No | Laravel's AI SDK inside a tenant: streamed replies that keep it, and conversations kept apart in a single database. Turns on the framework's `ai` feature. See [AI SDK](/features/ai) |
| `search` | No | An index per tenant on a search engine you register. Turns on the framework's `search` feature. See [Search](/features/search) |
| `testing` | No | Test helpers for applications: `testing::as_tenant` and `testing::with_tenant_database`. See [Testing](/features/testing) |

Turn `testing` on in dev-dependencies only, with your driver's feature:

```toml
[dev-dependencies]
laravel-rust-tenancy = { version = "0.7.0-beta.4", features = ["testing"] }
```

Next: the [Quick start](./quick-start).

## Under the hood

`tenancy:install` is tested on PostgreSQL, MySQL and SQLite, in both modes and with `--users`, by building a new application from what it writes, migrating it, and provisioning a tenant. The script is [`scripts/install-check.sh`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/scripts/install-check.sh), which CI runs on PostgreSQL and SQLite. Its `starter` mode does the same from Laravel's default Rust starter kit, on PostgreSQL, and serves a central and a tenant route.

The configuration it writes also pins job batches to the central connection (`config.queue.batches.connection`), the one driver with no environment variable. The cache store it sets as the default is named `tenant`. If a write fails part-way, it removes the file it had already written, so a second run starts clean.
