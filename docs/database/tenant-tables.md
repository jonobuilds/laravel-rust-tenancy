# Tenant tables and the central rule

## Tenant models

`tenant_model!(Project)` makes `Project` a tenant model and declares `projects` a tenant table for the central-connection rule. `Project::for_tenant()?` is a query of the current tenant's rows: it errors with `NoTenant` outside a tenant scope, and it's pinned to the tenant's connection, so it can't read the central database even if it runs after the scope ends. Writes inside a tenant scope go to the tenant's database because the scope's default connection is the tenant's.

```rust
#[model]
pub struct Project { pub id: i64, pub name: String }

tenant_model!(Project);

async fn projects() -> laravel::Result<String> {
    let projects = Project::for_tenant()?.get().await?;   // the tenant's own database
    // ...
}
```

- **Jobs carry `TenantRef<M>`, not model fields** (see [Queued jobs](/features/queued-jobs)).
- **Validation:** `unique` and `exists` rules run on the default connection, which is the tenant's inside the scope, so they need no tenant filter.
- **Route model binding** (`Project` or `Bound<Project>` as a handler argument) runs inside `InitializeTenancy`, so on the tenant's connection, and finds only that tenant's rows. (Single-database mode needs `TenantBound<M>` instead.)

## Tenant tables on the central connection

**Avoid giving a central table the same name as a tenant table.** In database-per-tenant mode, a query that loses its tenant connection falls back to the central connection. If a table of the same name exists there, the query reads or writes central rows instead of failing. `tenants:doctor` lists every declared tenant table that also exists in the central database, and exits with 1 if any isn't listed in `shared_tables`.

Tenant tables are declared automatically by `tenant_model!` and `belongs_to_tenant!`. Tables reached only through raw SQL go in `TenancyConfig::tenant_tables`.

## The central-connection rule

**The scope check comes first.** Every tenant-scoped helper refuses to run when the scope and the connection disagree (see [Essentials](/guide/how-isolation-works#essentials)). The central-connection rule is a **backstop** for code that doesn't use those helpers, such as plain model queries and raw SQL:

| `central_table_rule` | Refuses a query on the central connection that names a tenant table… | Catches | Doesn't catch |
|---|---|---|---|
| `WhileInTenantScope` (rule A, default) | …while a tenant scope is active. `shared_tables` is ignored: use `tenancy::central` to reach a central table from tenant code | Tenant code whose connection the framework reset, such as a job run inline | Code that lost the scope entirely (streamed bodies, unscoped spawns) |
| `Always` (rule B, opt-in) | …always, except tables in `shared_tables` | Also streamed bodies and tasks spawned without the scope | Central code that legitimately uses a same-named table, unless it's in `shared_tables` |

Choose rule B when your tenant tables don't exist in the central database. The rule watches the central connection **by name**: a separate connection to the same database, on-demand or under another name, isn't watched. It finds tables by lexing the statement, skipping comments and strings: every table of a `FROM` list, after `ONLY` or `LATERAL`, schema-qualified, quoted, written `name*`, and after `JOIN`, `USING`, `INTO`, `UPDATE` and `TRUNCATE`. It errs on the safe side, so a column that follows `FROM` (as in `extract(day from notes)`) counts as a table if it has a tenant table's name.

```rust
let tenancy = config.section_mut::<TenancyConfig>();
tenancy.central_table_rule = CentralTableRule::Always;
tenancy.tenant_tables = vec!["audit_log".into()];   // reached only through raw SQL
tenancy.shared_tables = vec!["users".into()];       // exists centrally on purpose
```
