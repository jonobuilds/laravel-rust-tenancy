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
    details: Three adversarial reviews tried to make one tenant read, write or affect another's data. Each finding is fixed or documented, with a test.
    link: /project/security-reviews
    linkText: Security reviews
---

## Drivers and modes

| | PostgreSQL | MySQL | SQLite |
|---|---|---|---|
| **Database per tenant** | **Supported** | **Supported** | **Supported** |
| **Single database** | Experimental. Database-enforced isolation through row-level security is planned for 0.2 | Experimental. Application-level scoping only; no database-enforced isolation is planned | Experimental. Application-level scoping only; no database-enforced isolation is planned |

**Application-level scoping** means the package protects code that goes through it: `for_tenant()`, the model hooks, `TenantBound` and the write guard. It **cannot stop a raw or unscoped query from crossing tenants**. Only a boundary the database enforces can do that: a database per tenant on any driver, or row-level security on PostgreSQL once it lands.

New tenants are provisioned from code or a queued job, and a tenant whose database isn't ready yet gets a `503`, never another tenant's data: see [Creating and removing tenants](/database/creating-and-removing-tenants).
