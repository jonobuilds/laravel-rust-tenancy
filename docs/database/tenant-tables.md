# Tenant tables {#tenant-tables-and-the-central-rule}

## Introduction

A **tenant table** is a table that lives in each tenant's database, such as `projects`. A **central table** lives once, in the central database, such as `teams`. Your models say which is which, and the package uses that to keep tenant queries off the central database.

This page shows how to declare tenant models, and how the central-connection rule (a check that refuses tenant tables on the central connection) catches a query that lost its tenant.

## Declaring tenant models {#tenant-models}

```rust
use laravel::model::model;
use laravel_rust_tenancy::models::TenantModel as _;
use laravel_rust_tenancy::tenant_model;

#[model]
pub struct Project {
    pub id: i64,
    pub name: String,
}

tenant_model!(Project);

async fn projects() -> laravel::Result<String> {
    let projects = Project::for_tenant()?.get().await?;   // the tenant's own database
    // ...
}
```

`tenant_model!(Project)` makes `Project` a tenant model, and declares `projects` a tenant table for the [central-connection rule](#the-central-connection-rule).

`Project::for_tenant()?` is a query of the current tenant's rows. It errors with `NoTenant` outside a tenant scope, and it's pinned to the tenant's connection, so it can't read the central database even if it runs after the scope ends.

Writes inside a tenant scope, such as `Project::create()`, go to the tenant's database too, because the scope's default connection is the tenant's.

- **Jobs carry `TenantRef<M>`, not model fields.** See [Queued jobs](/features/queued-jobs).
- **Validation** `unique` and `exists` rules run on the default connection, which is the tenant's inside the scope, so they need no tenant filter.
- **Route model binding** (`Project` or `Bound<Project>` as a handler argument) runs inside `InitializeTenancy`, so on the tenant's connection, and finds only that tenant's rows. Single-database mode needs [`TenantBound<M>`](/single-database#route-model-binding) instead.

## Keeping tenant tables out of the central database {#tenant-tables-on-the-central-connection}

**Avoid giving a central table the same name as a tenant table.** In database-per-tenant mode, a query that loses its tenant connection falls back to the central connection. If a table of the same name exists there, the query reads or writes central rows instead of failing.

`tenants:doctor` lists every declared tenant table that also exists in the central database, and exits with 1 if any isn't listed in `shared_tables`.

Tenant tables are declared automatically by `tenant_model!` and `belongs_to_tenant!`. Tables reached only through raw SQL go in `TenancyConfig::tenant_tables`.

## Choosing the central-connection rule {#the-central-connection-rule}

```rust
use laravel_rust_tenancy::{CentralTableRule, TenancyConfig};

let tenancy = config.section_mut::<TenancyConfig>();
tenancy.central_table_rule = CentralTableRule::Always;
tenancy.tenant_tables = vec!["audit_log".into()];   // reached only through raw SQL
tenancy.shared_tables = vec!["users".into()];       // exists centrally on purpose
```

The central-connection rule refuses a query on the central connection that names a tenant table. It's a **backstop**: the [scope check](/features/running-commands#the-scope-check) comes first, and every tenant-scoped helper already refuses to run when the scope and the connection disagree. The rule is for code that doesn't use those helpers, such as plain model queries and raw SQL.

| `central_table_rule` | Refuses a query on the central connection that names a tenant table… | Catches | Doesn't catch |
|---|---|---|---|
| `WhileInTenantScope` (rule A, default) | …while a tenant scope is active. `shared_tables` is ignored: use `tenancy::central` to reach a central table from tenant code | Tenant code whose connection the framework reset, such as a job run inline | Code that lost the scope entirely (streamed bodies, unscoped spawns) |
| `Always` (rule B, opt-in) | …always, except tables in `shared_tables` | Also streamed bodies and tasks spawned without the scope | Central code that legitimately uses a same-named table, unless it's in `shared_tables` |

**Choose rule B when your tenant tables don't exist in the central database.** It then catches [streamed bodies](/features/running-commands#streamed-responses) and [spawned tasks](/features/running-commands#spawned-tasks) that lost their tenant, too.

## Refusing every query outside a scope {#refusing-unscoped-queries}

```rust
use laravel_rust_tenancy::TenancyConfig;

// Last in `with_config`, with the central connection as the default:
TenancyConfig::refuse_unscoped_queries(config);
```

The central-connection rule knows a tenant query by its table. A plain `users` query from a job that forgot [`TenantAware`](/features/queued-jobs) still reads the central `users` table, if there is one.

With `refuse_unscoped_queries`, a query needs a tenant scope or `tenancy::central`. Any other query fails with `UnscopedQuery`, whatever it names. It's off by default and works in database-per-tenant mode only.

It makes a new connection, `tenancy_unscoped`, the application's default, and refuses every query on it. A tenant scope, `tenancy::central` and `EnsureCentral` each put another connection in its place. A connection you name yourself, as in `db::connection("postgres")`, works as before.

When you turn it on:

- **Wrap central work in `tenancy::central`**: your own commands, scheduled closures, and jobs without `TenantAware`. Put central routes behind [`EnsureCentral`](/features/resolvers-and-middleware#middleware).
- **Name the central connection for the framework's commands**: `migrate --database=postgres`, and the same for `migrate:status` and `db:seed`.
- **Your finder needs no change.** The package runs its lookups as central code.

## Under the hood

### What the rule watches

The rule watches the central connection **by name**: a separate connection to the same database, on-demand or under another name, isn't watched.

It finds tables by lexing the statement, skipping comments and strings: every table of a `FROM` list, after `ONLY` or `LATERAL`, schema-qualified, quoted, written `name*`, and after `JOIN`, `USING`, `INTO`, `UPDATE` and `TRUNCATE`. It errs on the safe side, so a column that follows `FROM` (as in `extract(day from notes)`) counts as a table if it has a tenant table's name.

A statement the package can't read reliably is refused with `TenantTableOnCentral` wherever the rule applies, whatever tables it names: see [Statements the package can't read](/guide/how-isolation-works#statements-the-package-can-t-read).
