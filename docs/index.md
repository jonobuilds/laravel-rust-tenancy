---
layout: home

hero:
  name: laravel-rust-tenancy
  text: Unofficial multi-tenancy for Laravel Rust
  tagline: A PostgreSQL database per tenant, checked on every query. Not affiliated with or endorsed by Laravel.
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
    details: Each tenant gets its own PostgreSQL database. Inside a tenant scope the default connection is the tenant's, and every query on a tenant connection is checked when it executes.
    link: /database/connections
    linkText: Connections
  - title: Reviewed
    details: Three adversarial reviews tried to make one tenant read, write or affect another's data. Each finding is fixed or documented, with a test.
    link: /project/security-reviews
    linkText: Security reviews
---
