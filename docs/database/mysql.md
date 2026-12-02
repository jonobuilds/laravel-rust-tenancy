# MySQL

Enable the `mysql` feature, and the framework's MySQL driver:

```toml
[dependencies]
laravel = { package = "laravel-rust", version = "=0.1.4", default-features = false, features = ["database-mysql"] }
laravel-rust-tenancy = { version = "0.1.0-beta.3", default-features = false, features = ["mysql"] }
```

CI tests MySQL 8.4. **MariaDB isn't supported**: it shares the driver but not all of MySQL's SQL. The application refuses to boot on a `mariadb://` connection, and a MariaDB server behind a `mysql://` URL is refused when the package first talks to it (it asks the server's `VERSION()`).

**Database per tenant on MySQL is experimental: application-level isolation.** Read [Isolation between tenants](#isolation-between-tenants) before relying on it.

## Isolation between tenants

Every tenant connection is the template connection with its database swapped, so **every tenant connection logs in as the same MySQL user**. With the grant below, that user can reach every tenant's database. A MySQL schema *is* a database, and a connection can name any database its user can reach (`` SELECT … FROM `tenant_globex`.invoices ``), so **one shared user gives no isolation between tenants at the database level**: one raw query, or one SQL injection, in a tenant's request can read or write another tenant's data. On PostgreSQL the server refuses cross-database references, which is why only PostgreSQL's database-per-tenant mode is marked supported.

As a **backstop, not a boundary**, the package reads each statement on a MySQL tenant connection and refuses (`OutsideTenantDatabase`):

- `USE`, and statements that create, drop, alter or rename a database or schema;
- a name with three or more parts, a two-part name in a table position (after `FROM`, `JOIN`, `INTO`, `UPDATE`, `TABLE`, `HANDLER`, …) and a two-part name called as a function, unless the first part is the tenant's own database or `information_schema` (which the package's own queries read);
- any two-part name whose first part is another tenant's database (the prefix), the central or template database, or `mysql`, `sys` or `performance_schema`;
- SQL run from a string: `PREPARE`, `EXECUTE` and `DEALLOCATE` anywhere, and `DO` as a statement. `PREPARE s FROM '…'` names its tables only inside the string, so the backstop can't read them;
- `SHOW` naming another database with a one-part name: `SHOW TABLES FROM other`, `SHOW COLUMNS FROM notes FROM other` and the like (`SHOW … FROM` the tenant's own database is allowed);
- a NUL byte anywhere;
- anything the reader can't classify: control characters, characters outside ASCII outside quotes or inside backtick quotes, braces (`{OJ …}`), and the rest listed under [The query guards](#the-query-guards).

It can't prove a statement stays in the tenant's database: a stored routine, a view or a trigger defined elsewhere, or a form it doesn't know, isn't seen, and `information_schema` shows every schema the user can see: `SELECT … FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = 'tenant_globex'` lists another tenant's columns (metadata, not rows). It also doesn't see statements on the raw `SQLx` pool from `AnyConnection::typed()` (see [Connections](/database/connections#what-the-checks-don-t-see)). **Per-tenant MySQL users**, created with each tenant's database and granted only that database, are planned for 0.2; they make the boundary the server's.

Until then, if tenants must not be able to reach each other's data through raw SQL, use PostgreSQL.

## The central database

- **Name the central database in the central connection's URL.** A MySQL connection without one has no database for the package to protect, so it refuses to create, migrate or drop any tenant database (`CentralDatabaseUnknown`) until the URL names one. Entering tenants still works.
- **Don't name the central (or template) database with the tenant prefix.** With the prefix `tenant_`, a central database called `tenant_app` is the database of the tenant `app`. The package refuses such a tenant (`TenantIsCentral`, `ProtectedDatabase`), comparing names without regard to case, as MySQL does where `lower_case_table_names` is 1 or 2 (the default on macOS and Windows), and asking the server for the stored name. Keep the two apart anyway, and keep `app` and the like in [`reserved_keys`](/reference/configuration).

## Tenant databases

- Each tenant is a database on the template connection's server, named `database_prefix` + key. Names are at most **64 characters**, MySQL's limit, checked before any SQL is built, and quoted with backticks. A validated name holds only ASCII letters, digits, `_` and `-`, so the quoting can't be escaped.
- `MySqlDatabaseManager` runs `CREATE DATABASE` and `DROP DATABASE` on the central connection, and checks existence in `information_schema.SCHEMATA`. Give the central connection's user rights on the prefixed databases only. In a grant, `_` is a wildcard, so escape it:

  ```sql
  CREATE USER 'app'@'%' IDENTIFIED BY '…';
  GRANT ALL PRIVILEGES ON `tenant\_%`.* TO 'app'@'%';
  ```

  The central database itself needs its own grant.
- `DROP DATABASE` waits for transactions that hold locks on the database's tables, then drops it. Queries a request runs on the tenant's connection afterwards fail.
- A new tenant connection is checked once, with `SELECT DATABASE()`, then its [provisioning marker](/database/creating-and-removing-tenants#not-ready-tenants) is read, and checked again on an interval: see [Readiness](/database/creating-and-removing-tenants#readiness-is-per-process).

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

Runs against one tenant take turns through `GET_LOCK`, held on a connection taken out of the pool. Lock names are shared by the whole server and limited to 64 characters, so the name is derived from a hash of the tenant's database name. Because the names are server-wide, any session (another tenant's, through raw SQL) can take a tenant's lock, so the wait is finite: after [`migration_lock_timeout`](/reference/configuration) (30 seconds by default) the run fails with `MigrationLockTimeout`, having migrated nothing. Run it again.

## Collation and tenant keys

Tenant keys may hold `-` and `_`, which MySQL's default collation orders differently from their bytes. The package walks tenants in byte order, so `tenant_finder!` compares and orders keys with `CAST(… AS BINARY)`, and the `default-tenant` feature declares `tenants.key` with `utf8mb4_bin`. **Give your own tenants table's key column a binary collation too** (`utf8mb4_bin` or `ascii_bin`), so its unique index agrees with the walk; a finder you write by hand must order by bytes, or `ChunkOutOfOrder` stops every command that walks tenants.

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
