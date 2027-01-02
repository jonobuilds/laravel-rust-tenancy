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
    details: When the package can't be sure which tenant some work belongs to, it stops with an error instead of guessing. Tenant code never falls back to the central database, and an unsafe configuration stops the application from booting.
    link: /guide/how-isolation-works
    linkText: How isolation works
  - title: Database per tenant
    details: Each tenant gets its own PostgreSQL or MySQL database, or SQLite file. Tenant code uses the tenant's database by default, and every query on a tenant connection is checked when it runs.
    link: /database/connections
    linkText: Connections
  - title: Reviewed
    details: Adversarial reviews tried to make one tenant read, write or affect another's data. Each finding came with a test, and each is fixed or documented.
    link: /project/security-reviews
    linkText: Security reviews
---

## Drivers and modes {#drivers-and-modes}

Give each tenant its own database. On PostgreSQL with [a role per tenant](/database/postgresql#a-postgresql-role-per-tenant), or MySQL with [a user per tenant](/database/mysql#a-mysql-user-per-tenant), the database server itself keeps tenants apart, whatever SQL a tenant's connection is sent.

| | PostgreSQL | MySQL | SQLite |
|---|---|---|---|
| **Database per tenant** | Supported | Supported with a user per tenant | Experimental |
| **Schema per tenant** | [Supported](/database/tenant-schemas), beside tenants with databases | No | No |
| **Single database** | Supported with [row-level security](/database/row-level-security) | Experimental | Experimental |

Without a role per tenant, PostgreSQL still keeps each tenant's reads and writes in its own database, but [server-wide statements](/database/postgresql#what-a-tenant-connection-s-role-can-do) have a limit. [Choosing a mode](/database/choosing-a-mode) explains the difference, and what each combination protects against.
