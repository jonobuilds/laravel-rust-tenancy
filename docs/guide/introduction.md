# Introduction

`laravel-rust-tenancy` is an **unofficial** multi-tenancy package for [Laravel Rust](https://laravel.com/rust/docs) (`laravel-rust` 0.1.4, beta), not affiliated with or endorsed by Laravel. Each tenant gets its own database (PostgreSQL, MySQL or SQLite), and everything a request, job or command does for a tenant runs against that database. The package **fails closed**: when no tenant is set, or the tenant and the connection disagree, tenant work errors instead of running unscoped or against the central database.

## Drivers and modes

| | PostgreSQL | MySQL | SQLite |
|---|---|---|---|
| **Database per tenant** | **Supported** | **Supported** | **Supported** |
| **Single database** | Experimental. Database-enforced isolation through row-level security is planned for 0.2 | Experimental. Application-level scoping only; no database-enforced isolation is planned | Experimental. Application-level scoping only; no database-enforced isolation is planned |

**Application-level scoping** means the package protects code that goes through it: `for_tenant()`, the model hooks, `TenantBound` and the write guard. It **cannot stop a raw or unscoped query from crossing tenants**. Only a boundary the database enforces can do that: a database per tenant on any driver, or row-level security on PostgreSQL once it lands.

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
