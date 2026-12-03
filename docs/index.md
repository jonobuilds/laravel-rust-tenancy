---
layout: home

hero:
  name: laravel-rust-tenancy
  text: Unofficial multi-tenancy for Laravel Rust
  tagline: A database per tenant on PostgreSQL, MySQL or SQLite, checked on every query. Not affiliated with or endorsed by Laravel.
  image:
    light: /logo.svg
    dark: /logo-dark.svg
    alt: laravel-rust-tenancy
  actions:
    - theme: brand
      text: Get started
      link: /guide/introduction
    - theme: alt
      text: GitHub
      link: https://github.com/jonobuilds/laravel-rust-tenancy

features:
  - title: Fails closed
    details: When no tenant is set, or the tenant and the connection disagree, tenant work errors instead of running unscoped or against the central database. Unsafe configuration stops the application from booting.
    link: /guide/how-isolation-works
    linkText: How isolation works
  - title: Database per tenant
    details: Each tenant gets its own PostgreSQL or MySQL database, or SQLite file. Inside a tenant scope the default connection is the tenant's, and every query on a tenant connection is checked when it executes.
    link: /database/connections
    linkText: Connections
  - title: Reviewed
    details: Four adversarial reviews tried to make one tenant read, write or affect another's data. Each finding is fixed or documented, with a test.
    link: /project/security-reviews
    linkText: Security reviews
---

## Drivers and modes

| | PostgreSQL | MySQL | SQLite |
|---|---|---|---|
| **Database per tenant** | **Supported with [`tenant_database_users`](/database/postgresql#a-postgresql-role-per-tenant) on** (PostgreSQL 16 or later): each tenant connection logs in as its tenant's own role, which owns nothing and is granted its own database only, so the server refuses server-wide statements and other tenants' databases (see the [databases every role can connect to](/database/postgresql#databases-every-role-can-connect-to)). With it off, **Supported** ([limit: server-wide statements](/database/postgresql#what-a-tenant-connection-s-role-can-do)): the database keeps each tenant connection's reads and writes in its own database, but tenant connections log in as the template's role, which can alter or drop the databases it owns. The package refuses those statements, as a backstop, not a boundary | **Supported with [`mysql_tenant_users`](/database/mysql#a-mysql-user-per-tenant) on**: each tenant connection logs in as its own MySQL user, granted only its own database, so the server enforces the boundary. Without it, experimental: every tenant connection is the same user, and the package's refusal of statements naming another database is a backstop, not a boundary | Experimental: application-level isolation. Any connection can open any file it can reach, so the boundary is the package's own checks |
| **Single database** | Experimental. Database-enforced isolation through row-level security is planned for 0.2 | Experimental. Application-level scoping only; no database-enforced isolation is planned | Experimental. Application-level scoping only; no database-enforced isolation is planned |

**Application-level** isolation or scoping means the package protects code that goes through it (`for_tenant()`, the model hooks, `TenantBound`, the guards) and refuses the raw SQL it recognises as crossing tenants, but **cannot prove a raw query stays inside its tenant**. Only a boundary the database enforces can: today, a database per tenant on PostgreSQL with [a role per tenant](/database/postgresql#a-postgresql-role-per-tenant) (without one, for reading and writing rows only: see its [limit](/database/postgresql#what-a-tenant-connection-s-role-can-do)), and on MySQL with per-tenant users; row-level security on PostgreSQL once it lands.

New tenants are provisioned from code or a queued job, and a tenant whose database isn't ready yet gets a `503`, never another tenant's data: see [Creating and removing tenants](/database/creating-and-removing-tenants).
