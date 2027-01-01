# Schema per tenant

## Introduction

On PostgreSQL, a tenant can have a **schema** in the central database instead of a database of its own. Tenants with schemas and tenants with databases can be mixed: a free plan can live in schemas while your largest customers each have a database.

Everything else stays the same. The application is in `Mode::Database`, tenant migrations, jobs, storage and commands work as they do for a tenant with a database, and code inside the tenant's scope doesn't know which one it has.

A schema costs the server less than a database, and one backup of the central database holds them all. It's also a weaker wall, so turn on [a role per tenant](#isolation).

## Giving a tenant a schema {#giving-a-tenant-a-schema}

Return `Isolation::Schema` from the tenant, from a column you set at signup:

```rust
use laravel_rust_tenancy::{Isolation, StoredIdentity, Tenant};

#[derive(Clone)]
struct Team {
    slug: String,
    dedicated: bool,
    database_identity: Option<String>,
}

impl Tenant for Team {
    fn tenant_key(&self) -> String {
        self.slug.clone()
    }

    fn database_identity(&self) -> StoredIdentity {
        StoredIdentity::from_column(self.database_identity.clone())
    }

    fn isolation(&self) -> Isolation {
        if self.dedicated {
            Isolation::Database
        } else {
            Isolation::Schema
        }
    }
}
```

`Tenants::provision` then creates the schema `tenant_acme` in the central database, migrates it and marks it ready. `tenants:migrate`, `tenants:migrate-fresh` and `tenants:drop-database` work on it as on a database.

The tenant is refused with `TenantSchema` unless:

- the application's databases are on PostgreSQL;
- the tenant [stores its database identity](/database/database-identity);
- your finder implements `TenantFinder::chunk`, so a schema can be traced to its tenant (one that doesn't fails with `NotEnumerable`);
- it doesn't name a [registered server](/database/database-servers): the schema is always in the central database;
- its name isn't one PostgreSQL keeps for itself, such as `public` or `pg_…`.

**Changing `isolation` later moves nothing.** The tenant's data stays where it was made, and the tenant is refused until you move it yourself. Provisioning or removing it is refused too, so its data isn't forgotten.

## Extensions {#extensions}

A tenant's connection looks up tables in its own schema and never in `public`, where your central tables are. Types and functions of an extension you installed in `public`, such as `vector` or `citext`, aren't found there either.

Install such extensions in a schema of their own, and name it:

```sql
CREATE SCHEMA extensions;
CREATE EXTENSION citext SCHEMA extensions;
```

```rust
use laravel::Application;
use laravel_rust_tenancy::TenancyConfig;

let app = Application::configure().with_config(|config, _env| {
    let tenancy = config.section_mut::<TenancyConfig>();
    tenancy.postgres_extension_schemas = vec!["extensions".into()];
});
```

Create the extension once, not in a tenant migration: a schema belongs to one tenant, so the others wouldn't find it, and it would go with that tenant. The package refuses `CREATE EXTENSION` from a tenant with a schema. Tenants with databases still need it in a tenant migration, so skip it for the others there:

```sql
DO $$ BEGIN
  IF current_schema() = 'public' THEN
    CREATE EXTENSION IF NOT EXISTS citext;
  END IF;
END $$;
```

Keep nothing else in that schema: every tenant can read what's in it. The application refuses to boot with `public`, or a name under `database_prefix`, in this list.

## Keeping tenants apart {#isolation}

With [`tenant_database_users`](/database/postgresql#a-postgresql-role-per-tenant) on, each tenant logs in as its own role, which is granted its own schema only. The server then refuses another tenant's tables and the central ones, however the SQL is written. The package closes the central database to everyone else when the admin account owns it, and refuses to grant anything while every role may create objects in its `public` schema, as in databases made before PostgreSQL 15: run `REVOKE CREATE ON SCHEMA public FROM PUBLIC` there first.

**Pin `SECURITY DEFINER` functions to the tenant's schema.** They run as the admin account, which usually owns the central tables, so one that looks names up in `public` could hand them to a tenant. The package grants nothing while a tenant has one that isn't pinned to its own schema. It doesn't read the function's body, so don't write `public.` there. A migration that serves tenants with databases too can use the schema it runs in:

```sql
DO $$ BEGIN
  EXECUTE format('ALTER FUNCTION close_invoice(bigint) SET search_path = %I, pg_temp', current_schema());
END $$;
```

**Without `tenant_database_users`, only the package keeps tenants apart.** Every tenant connects as the role that owns the central tables too. The package sets the schema for each connection and refuses statements that name `public` or another tenant's schema, or that change `search_path`. That's a backstop, not a boundary: SQL written to get past it can.

Even with a role per tenant, schemas share more than databases do:

- Every tenant role can read the names of every schema, table and column in the central database, though not the rows.
- Every tenant role can call functions in `public` that anyone may execute, which is PostgreSQL's default for a new function. Revoke `EXECUTE` from `PUBLIC` on any that matter.
- Tenant roles can create temporary tables in the central database where `PUBLIC` holds `TEMPORARY`.
- A function that a tenant migration makes can be called by the tenant until the grants that follow the migration have run.

Give a tenant a database where that matters.

## Limits {#limits}

- **Backups.** `tenants:backup` and `tenants:restore` refuse a tenant with a schema. A backup of the central database holds every schema; `pg_dump --schema=tenant_acme` writes one.
- **Poolers.** The schema is set when a connection opens, so a pooler in transaction mode loses it. Use session mode, or connect directly. See [Connection poolers](/database/postgresql#connection-poolers).
- **Pending databases** are databases, so a tenant with a schema is provisioned in the ordinary way, and its report has `from_pool: false`.
- **[Schema dumps](/database/migrations#schema-dumps)** aren't loaded into a schema: the migrations run instead, so keep them registered. Write the dump from a tenant with a database.
- **Dropping a schema with very many tables** takes a lock on each, and may need a higher `max_locks_per_transaction` on the server.

## Schemas left behind {#orphaned-schemas}

`tenants:doctor` lists schemas under `database_prefix` in the central database that no tenant has. Drop one, once you've checked it, with:

```bash
cargo run -- tenants:drop-database --tenant=acme --orphan --schema --force
```
