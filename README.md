<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/assets/lockup-dark.svg">
    <img src=".github/assets/lockup.svg" alt="laravel-rust-tenancy" width="480">
  </picture>
</p>

# laravel-rust-tenancy

[![crates.io](https://img.shields.io/crates/v/laravel-rust-tenancy.svg)](https://crates.io/crates/laravel-rust-tenancy)
[![docs.rs](https://img.shields.io/docsrs/laravel-rust-tenancy)](https://docs.rs/laravel-rust-tenancy)
[![CI](https://github.com/jonobuilds/laravel-rust-tenancy/actions/workflows/ci.yml/badge.svg?event=pull_request)](https://github.com/jonobuilds/laravel-rust-tenancy/actions/workflows/ci.yml)
[![Licence: MIT](https://img.shields.io/badge/licence-MIT-blue.svg)](LICENSE)

Multi-tenancy for [Laravel Rust](https://laravel.com/rust/docs). Each tenant gets its own database, on PostgreSQL, MySQL or SQLite, and everything a request, job or command does for a tenant runs against that database. On PostgreSQL, a tenant can have a schema instead.

The package fails closed: when it can't be sure which tenant some work belongs to, it stops with an error instead of guessing, and an unsafe configuration stops the application from booting.

It's an unofficial package, in beta, and not affiliated with or endorsed by Laravel.

**Documentation: [jonobuilds.github.io/laravel-rust-tenancy](https://jonobuilds.github.io/laravel-rust-tenancy/)**

## What it covers

- A database per tenant, or on PostgreSQL [a schema per tenant](https://jonobuilds.github.io/laravel-rust-tenancy/database/tenant-schemas), and a mix of the two
- [One shared database](https://jonobuilds.github.io/laravel-rust-tenancy/single-database), supported on PostgreSQL with [row-level security](https://jonobuilds.github.io/laravel-rust-tenancy/database/row-level-security) and experimental without it
- [Identifying tenants](https://jonobuilds.github.io/laravel-rust-tenancy/features/resolvers-and-middleware) by subdomain, domain, path, header, cookie or the request's origin
- Queued jobs, cache, storage, broadcasting and sessions kept per tenant, with [a disk](https://jonobuilds.github.io/laravel-rust-tenancy/features/storage#own-disk) or [a Reverb application](https://jonobuilds.github.io/laravel-rust-tenancy/features/broadcasting#own-reverb) of a tenant's own if you want one
- [Search indexes](https://jonobuilds.github.io/laravel-rust-tenancy/features/search), [log files](https://jonobuilds.github.io/laravel-rust-tenancy/features/logs-and-errors#files), [Redis keys](https://jonobuilds.github.io/laravel-rust-tenancy/features/cache#direct-redis) and [mail senders](https://jonobuilds.github.io/laravel-rust-tenancy/features/settings#sending) per tenant
- [Records shared between tenants](https://jonobuilds.github.io/laravel-rust-tenancy/features/resource-syncing), kept in step with a central copy
- Commands to [migrate every tenant](https://jonobuilds.github.io/laravel-rust-tenancy/database/migrations), several at once or as a rolling deploy
- Workflows that are tenant-aware
- Laravel's AI SDK: agents, streamed replies and stored conversations per tenant
- Impersonation, maintenance mode, backups, scheduled deletion and per-tenant settings

On PostgreSQL and MySQL each tenant can log in as its own database role, so the database server itself refuses another tenant's data. See [PostgreSQL](https://jonobuilds.github.io/laravel-rust-tenancy/database/postgresql#a-postgresql-role-per-tenant) and [MySQL](https://jonobuilds.github.io/laravel-rust-tenancy/database/mysql#a-mysql-user-per-tenant).

Its security reviews are published, with every finding and what was done about it: see [Security reviews](https://jonobuilds.github.io/laravel-rust-tenancy/project/security-reviews).

## Getting started

From an app made with `laravel new --rust`, Laravel's Rust starter kit, add the package and run the installer:

```bash
cargo add laravel-rust-tenancy
cargo run -- tenancy:install --users
```

`--users` gives each tenant its own users table. [Starting from a starter kit](https://jonobuilds.github.io/laravel-rust-tenancy/guide/starter-kits) walks through it, including the provider to register first and the `.env` lines to set.

For any other application, add both crates:

```toml
[dependencies]
laravel = { package = "laravel-rust", version = "=0.7.0", default-features = false, features = ["database-postgres"] }
laravel-rust-tenancy = "0.7.0-beta.4"
```

Skip the `laravel` line when your app already depends on `laravel-rust`. Then follow the [Quick start](https://jonobuilds.github.io/laravel-rust-tenancy/guide/quick-start). For MySQL or SQLite, see [Installation](https://jonobuilds.github.io/laravel-rust-tenancy/guide/installation). The [example app](examples/saas) is a complete, runnable application.

Each release supports exactly one `laravel-rust` version, so upgrade the two together:

| `laravel-rust-tenancy` | `laravel-rust` |
|---|---|
| 0.7.0-beta.x | 0.7.0 (0.6.0 has no release: move to 0.7.0) |
| 0.5.0-beta.x | 0.5.0 |
| 0.4.0-beta.x | 0.4.0 |
| 0.3.0-beta.x | 0.3.0 |
| 0.2.0-beta.x | 0.2.0 |
| 0.1.0-beta.10 | 0.1.6 (last release for 0.1) |

Every release is listed in [Version pairing](https://jonobuilds.github.io/laravel-rust-tenancy/reference/version-pairing).

## Links

- [Introduction](https://jonobuilds.github.io/laravel-rust-tenancy/guide/introduction) and [Choosing a mode](https://jonobuilds.github.io/laravel-rust-tenancy/database/choosing-a-mode): what's supported on each driver
- [How isolation works](https://jonobuilds.github.io/laravel-rust-tenancy/guide/how-isolation-works) and [Known limits](https://jonobuilds.github.io/laravel-rust-tenancy/project/known-limits)
- [Security reviews](https://jonobuilds.github.io/laravel-rust-tenancy/project/security-reviews)
- [API on docs.rs](https://docs.rs/laravel-rust-tenancy)
- [Changelog](CHANGELOG.md) and [upgrade guide](UPGRADE.md)
- [Contributing](CONTRIBUTING.md): running the tests, and the pre-commit hook

## Licence

MIT. See [LICENSE](LICENSE).
