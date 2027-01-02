# Choosing a mode

## Introduction

Before you write tenant code, you make two choices: how tenants share the database, and which database you run. This page sets the options side by side, so you can pick the one that keeps your tenants as far apart as you need.

The short answer: use **database per tenant**, on **PostgreSQL** with [a role per tenant](/database/postgresql#a-postgresql-role-per-tenant), or on **MySQL** with [a user per tenant](/database/mysql#a-mysql-user-per-tenant). Those are the setups where the database server itself keeps tenants apart.

## Database per tenant or a single database {#database-per-tenant-or-a-single-database}

| Mode | How tenants are kept apart |
|---|---|
| **Database per tenant** | Each tenant has its own database. Inside a tenant scope the default connection is the tenant's, every tenant helper checks that the scope and the connection agree, and every query on a tenant connection is checked when it runs |
| **Single database** | Shared tables with a tenant column. Reads are scoped only where you use `for_tenant()`, and writes are checked by a best-effort guard |

**Database per tenant** is the mode to use. A request to `acme.example.com` runs against `tenant_acme`, and a query that forgets which tenant it's for has no other tenant's rows to find. Every driver supports it, and the [Quick start](/guide/quick-start) builds an application with it.

On PostgreSQL, tenants in this mode can also have [a schema each](/database/tenant-schemas) in the central database, mixed with tenants that have databases.

**Single database** keeps one set of tables, with a `tenant_id` column on each tenant table. It's supported on PostgreSQL with [row-level security](/database/row-level-security). Otherwise it's experimental: Laravel Rust has no global query scopes, so a read that doesn't use `for_tenant()` sees every tenant's rows. See [Single-database mode](/single-database).

## PostgreSQL, MySQL or SQLite {#postgresql-mysql-or-sqlite}

| | PostgreSQL | MySQL | SQLite |
|---|---|---|---|
| **Database per tenant** | **Supported with [a role per tenant](/database/postgresql#a-postgresql-role-per-tenant)** (`tenant_database_users`, PostgreSQL 16 or later): the server enforces the boundary. **Supported without one**, with [a limit on server-wide statements](/database/postgresql#what-a-tenant-connection-s-role-can-do) | **Supported with [a user per tenant](/database/mysql#a-mysql-user-per-tenant)**: the server enforces the boundary. [Experimental without one](/database/mysql#isolation-between-tenants) | [Experimental](/database/sqlite#isolation-between-tenants): application-level isolation |
| **Schema per tenant** | [Supported](/database/tenant-schemas), beside tenants with databases. With a role per tenant the server enforces the boundary | No | No |
| **Single database** | **Supported with [row-level security](/database/row-level-security)**, where the server adds the tenant to every query. Experimental without | Experimental. Application-level scoping only; no database-enforced isolation is planned | Experimental. Application-level scoping only; no database-enforced isolation is planned |

### PostgreSQL {#postgresql}

With `tenant_database_users` on, each tenant connection logs in as its tenant's own role, which owns nothing and is granted its own database only. So the server refuses server-wide statements and other tenants' databases, however the SQL is written. It needs PostgreSQL 16 or later and an admin account with `CREATEDB` and `CREATEROLE`: see [What it needs](/database/postgresql#what-it-needs). Then [close the other databases](/database/postgresql#databases-every-role-can-connect-to) every role can connect to.

Without it, the server still keeps each tenant connection's reads and writes in its own database: PostgreSQL gives a connection no way to read or write a table in another database. But tenant connections log in as the template's role, which can alter or drop the databases it owns. The package refuses those statements, as a backstop, not a boundary. See [Running without a role per tenant](/database/postgresql#what-a-tenant-connection-s-role-can-do).

### MySQL {#mysql}

With a user per tenant on, each tenant connection logs in as its own MySQL user, granted only its own database, so the server enforces the boundary. It needs the central user to hold `CREATE USER`: see [What the central user needs](/database/mysql#what-the-central-user-needs).

Without it, every tenant connection is the same user, and on MySQL a schema *is* a database: a connection can name any database its user can reach. The package's refusal of statements naming another database is a backstop, not a boundary, so this setup is experimental. MariaDB isn't supported.

### SQLite {#sqlite}

SQLite has no server and no users. Any connection can open any file it can reach, so the boundary is the package's own checks: the [path check](/database/sqlite#the-path-check), and refusing `ATTACH`. That makes database per tenant on SQLite experimental: application-level isolation. It's a good fit for development and tests. See [SQLite](/database/sqlite).

## Who enforces the boundary {#who-enforces-the-boundary}

There are two kinds of isolation, and the difference matters if a tenant's request ever runs SQL you didn't write, through one SQL injection, say.

- **Database-enforced.** The database server itself refuses to let a tenant's connection reach another tenant's data, whatever SQL it's sent. Today that's a database per tenant on PostgreSQL with a role per tenant, and on MySQL with a user per tenant. On PostgreSQL without a role per tenant, the server enforces it for reading and writing rows only, not for server-wide statements such as altering or dropping a database.
- **Application-level.** The package protects code that goes through it (`for_tenant()`, the model hooks, `TenantBound`, the guards), and refuses the raw SQL it recognises as crossing tenants, but **can't prove a raw query stays inside its tenant**.

[Row-level security](/database/row-level-security) is between the two: the server adds the tenant to every query, so a forgotten condition shows nobody else's rows, but SQL written to change the tenant can.

On MySQL without per-tenant users, and on SQLite, database per tenant still keeps every query the package makes, and every model and builder query, in the tenant's own database. What it can't stop is raw SQL written to leave it. [Known limits](/project/known-limits#database-per-tenant) lists what each setup can't prevent.

## What each one needs {#what-each-one-needs}

| Setup | Needs |
|---|---|
| PostgreSQL, role per tenant | PostgreSQL 16 or later; an admin account with `CREATEDB` and `CREATEROLE`, not a superuser; `tenant_users::migrations()` and an `APP_KEY`. See [Turning it on](/database/postgresql#setting-it-up) |
| PostgreSQL, shared role | A central role with `CREATEDB`. See [Tenant databases](/database/postgresql#tenant-databases) |
| MySQL, user per tenant | MySQL (CI tests 8.4); a central user with `CREATE USER` and its privileges on the tenant databases `WITH GRANT OPTION`; `tenant_users::migrations()` and an `APP_KEY`. See [Turning it on](/database/mysql#turning-it-on) |
| MySQL, shared user | A central user granted the tenant databases. See [Tenant databases](/database/mysql#tenant-databases) |
| SQLite | A directory for tenant files, in `sqlite_directory`. See [Choosing where tenant files live](/database/sqlite#tenant-databases-are-files) |
| Single database | `Mode::SingleDatabase`, a tenant column on each tenant table, and `for_tenant()` on every read. See [Single-database mode](/single-database) |

The central and template connections must use one driver: mixed drivers refuse to boot.
