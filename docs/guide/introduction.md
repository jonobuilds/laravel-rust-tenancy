# Introduction

`laravel-rust-tenancy` is an **unofficial** multi-tenancy package for [Laravel Rust](https://laravel.com/rust/docs) (`laravel-rust` 0.1.5, beta), not affiliated with or endorsed by Laravel. Each tenant gets its own database (PostgreSQL, MySQL or SQLite), and everything a request, job or command does for a tenant runs against that database. The package **fails closed**: when no tenant is set, or the tenant and the connection disagree, tenant work errors instead of running unscoped or against the central database.

## Drivers and modes

| | PostgreSQL | MySQL | SQLite |
|---|---|---|---|
| **Database per tenant** | **Supported with [`tenant_database_users`](/database/postgresql#a-postgresql-role-per-tenant) on** (PostgreSQL 16 or later): each tenant connection logs in as its tenant's own role, which owns nothing and is granted its own database only, so the server refuses server-wide statements and other tenants' databases (see the [databases every role can connect to](/database/postgresql#databases-every-role-can-connect-to)). With it off, **Supported** ([limit: server-wide statements](/database/postgresql#what-a-tenant-connection-s-role-can-do)): the database keeps each tenant connection's reads and writes in its own database, but tenant connections log in as the template's role, which can alter or drop the databases it owns. The package refuses those statements, as a backstop, not a boundary | **Supported with [`mysql_tenant_users`](/database/mysql#a-mysql-user-per-tenant) on**: each tenant connection logs in as its own MySQL user, granted only its own database, so the server enforces the boundary. Without it, experimental: every tenant connection is the same user, and the package's refusal of statements naming another database is a backstop, not a boundary | Experimental: application-level isolation. Any connection can open any file it can reach, so the boundary is the package's own checks (the path check, and refusing `ATTACH`) |
| **Single database** | Experimental. Database-enforced isolation through row-level security is planned for 0.2 | Experimental. Application-level scoping only; no database-enforced isolation is planned | Experimental. Application-level scoping only; no database-enforced isolation is planned |

**Application-level isolation** means the package protects code that goes through it, and refuses the raw SQL it recognises as reaching another tenant, but **cannot prove a raw query stays inside its tenant**. Only a boundary the database enforces can: today that is a database per tenant on PostgreSQL with [a role per tenant](/database/postgresql#a-postgresql-role-per-tenant) (`tenant_database_users`), and on MySQL with [a user per tenant](/database/mysql#a-mysql-user-per-tenant). On PostgreSQL without one, the database bounds reading and writing rows, not server-wide statements, such as altering or dropping a database: see [What a tenant connection's role can do](/database/postgresql#what-a-tenant-connection-s-role-can-do). On MySQL and SQLite, database per tenant still keeps every query the package makes, and every model and builder query, in the tenant's own database; what it can't stop is raw SQL written to leave it, such as one SQL injection in a tenant's request. See [MySQL](/database/mysql#isolation-between-tenants) and [SQLite](/database/sqlite#isolation-between-tenants).

| Mode | How tenants are kept apart |
|---|---|
| **Database per tenant** | Each tenant has its own database. Inside a tenant scope the default connection is the tenant's, every tenant helper checks that the scope and the connection agree, and every query on a tenant connection is checked when it executes. Use this mode |
| Single database | Shared tables with a tenant column. Reads are scoped only where you use `for_tenant()`, and writes are checked by a best-effort guard. See [Single-database mode](/single-database) |

Each driver's caveats: [PostgreSQL](/database/postgresql), [MySQL](/database/mysql), [SQLite](/database/sqlite).

## Where to go next

- [Installation](./installation): requirements and the dependency lines.
- [Quick start](./quick-start): a database-per-tenant application in seven steps.
- [How isolation works](./how-isolation-works): the scope, the checks, and the rules that follow from them. Read its [Essentials](./how-isolation-works#essentials) before writing tenant code.
- [The example app](https://github.com/jonobuilds/laravel-rust-tenancy/tree/main/examples/saas) in the repository: a complete, runnable version of the quick start.

The design is in [SPEC.md](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/SPEC.md), and findings from the framework source in [NOTES.md](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/NOTES.md).
