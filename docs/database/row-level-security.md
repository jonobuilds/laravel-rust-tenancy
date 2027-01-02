# Row-level security

## Introduction

In [single-database mode](/single-database), the package adds the tenant to the queries you make with `for_tenant()`. A query that forgets it, such as `Project::query()` or an eager load, still reads every tenant's rows.

On PostgreSQL, **row-level security** has the server add the tenant to every statement instead. A query that forgets the tenant finds the current tenant's rows, and with no tenant it finds none.

## Setting it up {#setting-it-up}

1. Protect each tenant table in a migration. Use `protect` for a table with a tenant column, and `protect_child` for one that belongs to a protected table and has no tenant column of its own:

   ```rust
   use laravel::db::Transaction;
   use laravel_rust_tenancy::rls;

   pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
       rls::protect(tx, "projects", "tenant_id").await?;
       rls::protect_child(tx, "comments", "project_id", "projects", "id").await
   }
   ```

2. Run `migrate`.

3. Turn it on:

   ```rust
   tenancy.row_level_security = true;
   tenancy.max_open_tenants = std::num::NonZeroUsize::new(20);
   ```

Each tenant then has a connection pool of its own to the shared database, so set [`max_open_tenants`](/database/connections#max-open-tenants) to what your server's `max_connections` allows.

The first time a tenant is entered, the package checks that the role it logs in as is one policies apply to (not a superuser, and without `BYPASSRLS`), and that every table declared with `belongs_to_tenant!` or listed in `tenant_tables` exists and is protected. Until then no tenant is served, and the error, `RowLevelSecurity`, says what's missing. List your `protect_child` tables in `tenant_tables`, so they're checked too.

`rls::unprotect` removes the policies again.

## Central code {#central-code}

**Central code finds no rows in a protected table, and can't add any.** No tenant is set there, and the policies hold for the tables' owner too. Work through every tenant with `Tenants::run_each`.

Reports across tenants, and migrations that change rows, need a role that policies don't apply to. Have the application's default connection log in as a role with `BYPASSRLS`, and give tenants a second connection to the same database that logs in as an ordinary role:

```rust
tenancy.row_connection = Some("tenants".into());
```

**The application's own connection then reads every tenant's rows.** Code in a tenant's scope that names it, with `laravel::db::connection("postgres")` say, or that calls `tenancy::central`, isn't held by the policies. Without `row_connection` such code finds no rows.

The ordinary role needs `SELECT`, `INSERT`, `UPDATE` and `DELETE` on the tenant tables, and whatever your tenant code needs elsewhere.

## What it doesn't cover {#what-it-doesnt-cover}

- **SQL an attacker writes.** Whoever can run any statement can change the setting the policies read. The package refuses statements that name it inside a tenant's scope, as a backstop, not a boundary. Where you need a boundary against a tenant's own SQL, use [a database per tenant](/database/choosing-a-mode).
- **A pooler in transaction mode** hands a session from one client to another with its settings. Use session mode, or connect directly.
- **`TRUNCATE`**, which policies don't apply to.
- **Foreign keys and unique constraints**, which see every tenant's rows. Include the tenant column in both.
- **A partition named directly.** Policies on a partitioned table hold for queries on it, not for those that name one of its partitions. Protect each partition too.
- **Materialized views**, `SECURITY DEFINER` functions, and views whose owner bypasses row-level security.
- **A transaction opened before entering the tenant** is on another connection, so the tenant's queries don't see what it hasn't committed.

MySQL and SQLite have no row-level security.

## Under the hood

Every session of a tenant's pool starts with the tenant's key in the setting `tenancy.tenant_key` (`rls::SETTING`). Each protected table has two policies that compare its tenant column with it, one permissive and one restrictive, so a policy added later can't let another tenant's rows through. `FORCE ROW LEVEL SECURITY` applies them to the tables' owner.

A connection opened in the place of a lost one starts with the tenant's key too. A task started with `laravel::task::spawn` keeps the tenant's connection, and so its policies. Tests: `tests/row_level_security.rs` and `tests/review12_rls.rs`.

`tenants:doctor` checks the role and the policies, and warns of a table that refers to a protected one and has none.
