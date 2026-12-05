# Quick start {#quick-start-database-per-tenant}

## Introduction

This page builds a small application with two tenants, `acme` and `globex`. Each is a team with its own PostgreSQL database, and a request to `acme.example.com/projects` lists Acme's projects only.

It takes about fifteen minutes. When you're done, you'll have the pieces every application needs: a tenant model, a way to find tenants, tenant migrations, configuration, and routes.

The [example app](https://github.com/jonobuilds/laravel-rust-tenancy/tree/main/examples/saas) is a finished version of this page, with signups, settings and a per-tenant cache besides.

## Before you begin

You need:

- a Laravel Rust application, and Rust 1.99 or newer;
- a PostgreSQL server, and a role that may create databases (`CREATEDB`);
- an empty central database for that role. The central database holds data that belongs to no tenant, such as the list of teams.

::: tip Let the installer write it
In a new application, `cargo run -- tenancy:install` writes the tenant model, its finder, its migration and the configuration for you. See [Installation](./installation#or-let-tenancy-install-write-the-setup). This page shows what it writes, and why.
:::

## Installing the package

Add the package beside `laravel-rust` in `Cargo.toml`:

```toml
[dependencies]
laravel = { package = "laravel-rust", version = "=0.2.0", default-features = false, features = ["database-postgres"] }
laravel-rust-tenancy = "0.2.0-beta.6"
```

This page uses PostgreSQL. For MySQL or SQLite, swap the features as the [MySQL](/database/mysql) and [SQLite](/database/sqlite) pages show. SQLite also needs `sqlite_directory`.

## Defining the tenant

A tenant is any type that implements `Tenant`. Here it's a `Team`, stored in the central database.

First, the central migration for the `teams` table. It also adds the two example teams:

```rust
// database/migrations/2026_12_01_000001_create_teams_table.rs
use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.schema()
        .create("teams", |table| {
            table.id();
            table.string("slug").unique();
            table.string("name");
            table.string("database_identity").length(64).nullable();
        })
        .await?;

    tx.query("INSERT INTO teams (slug, name) VALUES ('acme', 'Acme'), ('globex', 'Globex')")
        .statement()
        .await?;
    Ok(())
}
```

Then the models:

```rust
// src/models.rs
use laravel::model::model;
use laravel_rust_tenancy::{StoredIdentity, Tenant, tenant_model};

#[model]
pub struct Team {
    pub id: i64,
    pub slug: String,
    pub name: String,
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

#[model]
pub struct Project {
    pub id: i64,
    pub name: String,
}

tenant_model!(Project);
```

`tenant_key` names the tenant. A key is 1 to 64 lowercase letters, digits, `-` or `_`, and here it's the team's slug, so `acme` is both the key and the subdomain.

`database_identity` records which database was made for each team. A request is only ever served a database that carries its team's identity, so a database left behind by a deleted team is never handed to a new team with the same slug. See [Database identity](/database/database-identity).

`Project` lives in each team's own database. `tenant_model!` marks it as a tenant model, which gives it `for_tenant()`.

## Finding tenants

The package needs a way to look a team up by its key, and to walk every team for commands such as `tenants:migrate`. `tenant_finder!` writes both:

```rust
// src/tenants.rs
use laravel_rust_tenancy::migrations::TenantMigrations;
use laravel_rust_tenancy::{tenant_finder, tenant_migration};

use crate::models::Team;

tenant_finder!(pub Teams, Team, slug, identity = database_identity);

pub fn tenant_migrations() -> TenantMigrations {
    TenantMigrations::new().add(
        "2026_12_01_000001_create_projects_table",
        tenant_migration!(create_projects_table::migrate),
    )
}

#[path = "../database/tenant_migrations/2026_12_01_000001_create_projects_table.rs"]
mod create_projects_table;
```

`Teams` finds a team by its `slug`, and walks them in slug order, a page at a time, so commands never load every team at once. `identity = database_identity` tells it where to store each team's database identity.

To write the finder by hand instead, see [Creating and removing tenants](/database/creating-and-removing-tenants#the-row-and-the-finder).

## Adding a tenant table

Tenant migrations run in every tenant's database. They live apart from your central migrations:

```rust
// database/tenant_migrations/2026_12_01_000001_create_projects_table.rs
use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.schema()
        .create("projects", |table| {
            table.id();
            table.string("name");
        })
        .await
}
```

`tenant_migrations()`, in `src/tenants.rs` above, registers it by name.

## Configuring the application

This is the whole of `src/app.rs`:

```rust
// src/app.rs
use laravel::Application;
use laravel::config::cache::StoreConfig;
use laravel::foundation::ApplicationBuilder;
use laravel_rust_tenancy::middleware::{BindSessionToTenant, EnsureCentral, InitializeTenancy};
use laravel_rust_tenancy::models::TenantModel as _;
use laravel_rust_tenancy::resolvers::SubdomainResolver;
use laravel_rust_tenancy::{TenancyConfig, TenancyServiceProvider, Tenants};

use crate::models::Project;
use crate::tenants::{Teams, tenant_migrations};

laravel::db::migrations!(fn migrations = "database/migrations");

pub fn configure() -> ApplicationBuilder {
    Application::configure()
        .with_providers(|providers| {
            providers.add(TenancyServiceProvider);
        })
        .with_migrations(migrations())
        .with_config(|config, _env| {
            // The connection DATABASE_URL defines holds the central database.
            let central = config.database.default.clone();

            // Tenant connections are copies of this template, each with its own database.
            let template = config.database.connections[&central].clone();
            config.database.add_connection("tenant_template", template);

            // Keep framework tables on the central connection (the rest are in .env).
            config.queue.batches.connection = Some(central.clone());

            // A cache store that keeps each tenant's keys apart.
            config.cache.add_store(
                "tenant",
                StoreConfig::custom(laravel_rust_tenancy::cache::MEMORY_DRIVER),
            );
            config.cache.default = "tenant".into();

            let tenancy = config.section_mut::<TenancyConfig>();
            tenancy.central_connection = Some(central);
            tenancy.central_domains = vec!["example.com".into(), "localhost".into()];
            tenancy.database_prefix = "tenant_".into();
        })
        .with_services(|app| {
            app.instance(Tenants::new(Teams));
            app.instance(tenant_migrations());
        })
        .with_routing(|routing, _config| {
            routing.web(|route| {
                route
                    .middleware(EnsureCentral)
                    .middleware(BindSessionToTenant)
                    .group(|route| {
                        route.get("/", landing);
                    });

                route
                    .middleware(InitializeTenancy::new(SubdomainResolver::new(), Teams))
                    .middleware(BindSessionToTenant)
                    .group(|route| {
                        route.get("/projects", projects);
                    });
            });
        })
}

async fn landing() -> &'static str {
    "Welcome to example.com"
}

async fn projects() -> laravel::Result<String> {
    let projects = Project::for_tenant()?.get().await?;

    let names: Vec<String> = projects.into_iter().map(|project| project.name).collect();
    Ok(names.join("\n"))
}
```

And `src/main.rs`:

```rust
// src/main.rs
mod app;
mod models;
mod tenants;

fn main() -> std::process::ExitCode {
    app::configure().run()
}
```

The next three sections walk through `src/app.rs`.

### The configuration

The application refuses to boot until the configuration is safe, and says what's missing. It needs:

- **A template connection.** `tenant_template` is a copy of the central connection. Each tenant's connection copies it, with the tenant's own database: `acme`'s is `tenant_acme`, from `database_prefix`.
- **Framework tables on the central connection.** Sessions, queued jobs and the database cache would otherwise be written into whichever tenant's database is active. `queue.batches.connection` is set here; the rest come from `.env`, below.
- **A cache store that keeps tenants apart.** The package's `tenancy-memory` driver (`MEMORY_DRIVER`) puts each tenant's keys, locks and rate limits under its own prefix. See [Cache, locks and rate limits](/features/cache).
- **A central connection, central domains and a database prefix.** Requests to a central domain are central; every other host is a tenant's. `localhost` is there so you can try the application on your own machine.

### The routes

`EnsureCentral` keeps the landing page on the central domains: `acme.example.com/` is a `404`.

`InitializeTenancy` reads the tenant from the subdomain, finds it with `Teams`, and runs the rest of the request as that tenant. An unknown team is a `404`, and so is a tenant route on a central domain.

`BindSessionToTenant` ties each session to the tenant it started on, so a session cookie from Acme isn't accepted on Globex. Add it to every group in the `web` group, after `InitializeTenancy` or `EnsureCentral`. See [Sessions](/features/sessions).

### The handler

`Project::for_tenant()` starts a query on the current tenant's database. It returns an error if no tenant is set, rather than reading the central database.

Other resolvers find the tenant in other ways: `DomainResolver` looks up the full host, for tenants with their own domains; `PathResolver` reads the first path segment; `HeaderResolver` reads a header (read [its warning](/features/resolvers-and-middleware#headerresolver) first).

## Setting up the environment

Put the central database's URL in `.env`, with the lines that keep framework tables on the central connection:

```dotenv
DATABASE_URL=postgres://app@127.0.0.1:5432/app_central

DB_CACHE_CONNECTION=postgres
DB_QUEUE_CONNECTION=postgres
DB_QUEUE_FAILED_CONNECTION=postgres
DB_FEATURE_CONNECTION=postgres
DB_WORKFLOW_CONNECTION=postgres
SESSION_CONNECTION=postgres
```

`postgres` is the name of the connection `DATABASE_URL` defines, whatever the driver, unless you set `DB_CONNECTION`. See [Pinning central drivers](/database/pinning-central-drivers).

Then generate an application key. The `web` group encrypts its session cookie with it, and every request fails without one:

```bash
cargo run -- key:generate
```

## Creating the tenant databases

Run the central migrations, which create `teams` with Acme and Globex:

```bash
cargo run -- migrate
```

Then create a database for each team, and run the tenant migrations in it:

```bash
cargo run -- tenants:create-database --migrate
```

```text
acme: created database tenant_acme; migrated 2026_12_01_000001_create_projects_table
globex: created database tenant_globex; migrated 2026_12_01_000001_create_projects_table
Prepared 2 tenants, 0 failed.
```

## Trying it out

Start the server:

```bash
cargo run
```

Browsers and `curl` send `*.localhost` to your own machine, so each team has an address already. Add a project to Acme's database, then ask each team for its projects:

```bash
psql -d tenant_acme -c "INSERT INTO projects (name) VALUES ('Rocket skates')"
```

```bash
curl http://acme.localhost:8000/projects
```

```bash
curl http://globex.localhost:8000/projects
```

Acme lists `Rocket skates`; Globex lists nothing. `http://umbrella.localhost:8000/projects` (no such team) and `http://localhost:8000/projects` (a tenant route on the central domain) are both `404`s.

## Next steps {#next}

- Read [How isolation works](./how-isolation-works), and above all its [Essentials](./how-isolation-works#essentials), before you write more tenant code.
- [Creating and removing tenants](/database/creating-and-removing-tenants) shows how a signup creates a team and its database in one call.
- [Local development with Herd](./local-development-with-herd) serves the application on a `.test` domain, with each team at its own subdomain, instead of `localhost`.
