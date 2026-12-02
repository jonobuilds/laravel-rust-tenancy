# MySQL

Enable the `mysql` feature, and the framework's MySQL driver:

```toml
[dependencies]
laravel = { package = "laravel-rust", version = "=0.1.4", default-features = false, features = ["database-mysql"] }
laravel-rust-tenancy = { version = "0.1.0-beta.3", default-features = false, features = ["mysql"] }
```

CI tests MySQL 8.4. **MariaDB isn't supported**: it shares the driver but not all of MySQL's SQL, and the application refuses to boot on a MariaDB connection.

## Tenant databases

- Each tenant is a database on the template connection's server, named `database_prefix` + key. Names are at most **64 characters**, MySQL's limit, checked before any SQL is built, and quoted with backticks. A validated name holds only ASCII letters, digits, `_` and `-`, so the quoting can't be escaped.
- `MySqlDatabaseManager` runs `CREATE DATABASE` and `DROP DATABASE` on the central connection, and checks existence in `information_schema.SCHEMATA`. Give the central connection's user rights on the prefixed databases only. In a grant, `_` is a wildcard, so escape it:

  ```sql
  CREATE USER 'app'@'%' IDENTIFIED BY '…';
  GRANT ALL PRIVILEGES ON `tenant\_%`.* TO 'app'@'%';
  ```

  The central database itself needs its own grant.
- `DROP DATABASE` waits for transactions that hold locks on the database's tables, then drops it. Queries a request runs on the tenant's connection afterwards fail.
- A new tenant connection is checked once, with `SELECT DATABASE()`, then its [provisioning marker](/database/creating-and-removing-tenants#not-ready-tenants) is read.

## Migrations: MySQL can't roll back schema changes

MySQL commits implicitly around `CREATE`, `ALTER` and `DROP`. A tenant migration that fails after its first schema change leaves that change in place, whatever the transaction around it.

So on MySQL the migrator records each migration as `running` before it starts, and `applied` only when it finishes. A migration that failed is **reported as partially applied**, never as pending or clean:

- `tenants:migrate:status` prints `1 pending, 1 partially applied` and labels the migration `Partially applied`; `TenantMigrations::status` sets `partially_applied`.
- Later runs, including `Tenants::provision`, **refuse to go past it** with `TenancyError::PartiallyApplied`, and the tenant stays [not ready](/database/creating-and-removing-tenants#not-ready-tenants).

To repair one: look at what the migration changed, undo or finish it by hand, then delete its row and run again:

```sql
DELETE FROM tenant_migrations WHERE migration = '2026_12_02_000002_add_owner' AND status <> 'applied';
```

Keep MySQL migrations to one schema change each, so a failure leaves at most one thing to undo.

Runs against one tenant take turns through `GET_LOCK`, held on a connection taken out of the pool. Lock names are shared by the whole server and limited to 64 characters, so the name is derived from a hash of the tenant's database name.

## Collation and the tenant column

Comparisons follow the column's collation, and MySQL's defaults ignore case. Tenant keys are lowercase ASCII letters, digits, `_` and `-`, so **two valid keys never compare equal**. But with a `PAD SPACE` collation (`utf8mb4_unicode_ci`, `utf8mb4_general_ci`), `'acme'` equals `'acme '`. The package never writes such a value, but raw SQL could. In single-database mode, give the tenant column a binary collation:

```sql
tenant_id VARCHAR(64) CHARACTER SET ascii COLLATE ascii_bin NOT NULL
```

## The query guards

The guards read statements as MySQL does:

- `--` starts a comment only before whitespace (`--1` is minus minus one), and `#` starts one too. `/* */` doesn't nest.
- Backticks quote identifiers, and `$` is an identifier character: `$$` is a name, not a quote.
- `INSERT` and `REPLACE` may omit `INTO`, and modifiers (`LOW_PRIORITY`, `IGNORE`, …) can sit before the table.

Some of MySQL's SQL depends on `sql_mode` or the server version: `"…"` is a string, or an identifier under `ANSI_QUOTES`; a backslash in a string is an escape unless `NO_BACKSLASH_ESCAPES`; `/*! … */` runs its content on some versions. The guards read such a statement every way it could be read. The central-connection rule watches the tables of every reading. In single-database mode, the write guard refuses a write to a tenant table that holds any of them, since it can't know which reading the server will use.

In single-database mode the write guard also refuses, on tenant tables: `||` and `XOR` (both are `OR` by default), `UPDATE a, b` and `UPDATE a JOIN b` (which write to every table named), `DELETE FROM a, b USING …`, update modifiers, and `REPLACE`.

## Single-database mode

Experimental, as on every driver. On MySQL, **no database-enforced isolation is planned**: the package scopes at the application level only. It protects code that goes through the package (`for_tenant()`, the model hooks, `TenantBound`, the write guard), and **can't stop a raw or unscoped query from reading or changing another tenant's rows**. If tenants must not be able to reach each other's data, use a database per tenant. See [Single-database mode](/single-database).
