<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/assets/lockup-dark.svg">
    <img src=".github/assets/lockup.svg" alt="laravel-rust-tenancy" width="480">
  </picture>
</p>

# laravel-rust-tenancy: an unofficial multi-tenancy package for Laravel Rust

[![crates.io](https://img.shields.io/crates/v/laravel-rust-tenancy.svg)](https://crates.io/crates/laravel-rust-tenancy)
[![docs.rs](https://img.shields.io/docsrs/laravel-rust-tenancy)](https://docs.rs/laravel-rust-tenancy)
[![CI](https://github.com/jonobuilds/laravel-rust-tenancy/actions/workflows/ci.yml/badge.svg)](https://github.com/jonobuilds/laravel-rust-tenancy/actions/workflows/ci.yml)
[![Licence: MIT](https://img.shields.io/badge/licence-MIT-blue.svg)](LICENSE)

An **unofficial** package for [Laravel Rust](https://laravel.com/rust/docs) (`laravel-rust` 0.1.5, beta), not affiliated with or endorsed by Laravel. Each tenant gets its own database, on PostgreSQL, MySQL or SQLite, and everything a request, job or command does for a tenant runs against that database. The package **fails closed**: when no tenant is set, or the tenant and the connection disagree, tenant work errors instead of running unscoped or against the central database.

**Documentation: [jonobuilds.github.io/laravel-rust-tenancy](https://jonobuilds.github.io/laravel-rust-tenancy/)**

## Drivers and modes

| | PostgreSQL | MySQL | SQLite |
|---|---|---|---|
| **Database per tenant** | **Supported with [`tenant_database_users`](https://jonobuilds.github.io/laravel-rust-tenancy/database/postgresql#a-postgresql-role-per-tenant) on** (PostgreSQL 16 or later): each tenant connection logs in as its tenant's own role, which owns nothing and is granted its own database only, so the server refuses server-wide statements and other tenants' databases (see the [databases every role can connect to](https://jonobuilds.github.io/laravel-rust-tenancy/database/postgresql#databases-every-role-can-connect-to)). With it off, **Supported** ([limit: server-wide statements](https://jonobuilds.github.io/laravel-rust-tenancy/database/postgresql#what-a-tenant-connection-s-role-can-do)): the database keeps each tenant connection's reads and writes in its own database, but tenant connections log in as the template's role, which can alter or drop the databases it owns. The package refuses those statements, as a backstop, not a boundary | **Supported with [`mysql_tenant_users`](https://jonobuilds.github.io/laravel-rust-tenancy/database/mysql#a-mysql-user-per-tenant) on**: each tenant connection logs in as its own MySQL user, granted only its own database, so the server enforces the boundary. Without it, experimental: every tenant connection is the same user, and the package's refusal of statements naming another database is a backstop, not a boundary | Experimental: application-level isolation. Any connection can open any file it can reach, so the boundary is the package's own checks |
| **Single database** | Experimental. Database-enforced isolation through row-level security is planned | Experimental. Application-level scoping only; no database-enforced isolation is planned | Experimental. Application-level scoping only; no database-enforced isolation is planned |

**Application-level** isolation or scoping means the package protects code that goes through it (`for_tenant()`, the model hooks, `TenantBound`, the guards) and refuses the raw SQL it recognises as crossing tenants, but **cannot prove a raw query stays inside its tenant**. Only a boundary the database enforces can: today, a database per tenant on PostgreSQL with [a role per tenant](https://jonobuilds.github.io/laravel-rust-tenancy/database/postgresql#a-postgresql-role-per-tenant) (without one, for reading and writing rows only: see its [limit](https://jonobuilds.github.io/laravel-rust-tenancy/database/postgresql#what-a-tenant-connection-s-role-can-do)), and on MySQL with per-tenant users; row-level security on PostgreSQL once it lands. Use database-per-tenant mode on PostgreSQL when tenants must not reach each other's data. See [Single-database mode](https://jonobuilds.github.io/laravel-rust-tenancy/single-database), and each driver's caveats: [PostgreSQL](https://jonobuilds.github.io/laravel-rust-tenancy/database/postgresql), [MySQL](https://jonobuilds.github.io/laravel-rust-tenancy/database/mysql), [SQLite](https://jonobuilds.github.io/laravel-rust-tenancy/database/sqlite).

## Requirements

**The package's minor version follows the framework's.** `laravel-rust-tenancy` 0.2 pairs with `laravel-rust` 0.2, starting with 0.2.0-beta.1 for `laravel-rust` 0.2.0. 0.1.0-beta.10 is the last release for `laravel-rust` 0.1 (0.1.6), and stays available for applications that haven't moved. See [Version pairing](https://jonobuilds.github.io/laravel-rust-tenancy/reference/version-pairing).

- Rust 1.99 or newer
- `laravel-rust` `=0.2.0`
- PostgreSQL, MySQL (8.4 is tested; not MariaDB) or SQLite, through the `postgres` (default), `mysql` or `sqlite` feature

Each release of `laravel-rust-tenancy` supports exactly one `laravel-rust` version, and pins it with `=`. The package relies on a few hidden framework APIs and on framework behaviour that can change in a patch release while Laravel Rust is in beta, so a version it hasn't been checked against isn't allowed to build.

| `laravel-rust-tenancy` | `laravel-rust` |
|---|---|
| 0.2.0-beta.3 | 0.2.0 |
| 0.2.0-beta.2 | 0.2.0 |
| 0.2.0-beta.1 | 0.2.0 |
| 0.1.0-beta.10 | 0.1.6 (last release for 0.1) |
| 0.1.0-beta.9 | 0.1.5 |
| 0.1.0-beta.8 | 0.1.5 |
| 0.1.0-beta.7 | 0.1.5 |
| 0.1.0-beta.6 | 0.1.5 |
| 0.1.0-beta.5 | 0.1.5 |
| 0.1.0-beta.4 | 0.1.4 |
| 0.1.0-beta.3 | 0.1.4 |
| 0.1.0-beta.2 | 0.1.4 |
| 0.1.0-beta.1 | 0.1.4 |

**Upgrade the two together.** See [Version pairing](https://jonobuilds.github.io/laravel-rust-tenancy/reference/version-pairing) and the [upgrade guide](UPGRADE.md).

## Quick start

```toml
[dependencies]
laravel = { package = "laravel-rust", version = "=0.2.0", default-features = false, features = ["database-postgres"] }
laravel-rust-tenancy = "0.2.0-beta.3"
```

For MySQL or SQLite, use the framework's `database-mysql` or `database-sqlite` feature, and this package's `mysql` or `sqlite` feature with `default-features = false`.

Add the provider, and say what a tenant is:

```rust
Application::configure()
    .with_providers(|providers| {
        providers.add(TenancyServiceProvider);
    })
```

```rust
use laravel_rust_tenancy::{Tenant, tenancy};

#[derive(Clone)]
struct Team { slug: String }

impl Tenant for Team {
    fn tenant_key(&self) -> String { self.slug.clone() }
}

// Inside a request, job or command:
tenancy::run(&team, async {
    // Queries here use the tenant's database connection.
}).await?;
```

The application **refuses to boot** in database-per-tenant mode until the configuration is safe: a template connection for tenant databases, every database-backed framework driver pinned to the central connection, a non-empty database prefix, and a default cache store that keeps tenants apart. The [quick start](https://jonobuilds.github.io/laravel-rust-tenancy/guide/quick-start) walks through all seven steps, and the [example app](examples/saas) is a complete, runnable version of them.

New tenants are provisioned from code (`Tenants::provision`), a queued job (`ProvisionTenant`) or the console. Until a tenant's database is ready, its requests get `503`, never the central database or another tenant's. A `tenant_finder!` macro and an optional built-in tenant model (`default-tenant`) cut the boilerplate. See [Creating and removing tenants](https://jonobuilds.github.io/laravel-rust-tenancy/database/creating-and-removing-tenants).

## Documentation

- **Guide:** [Introduction](https://jonobuilds.github.io/laravel-rust-tenancy/guide/introduction), [Installation](https://jonobuilds.github.io/laravel-rust-tenancy/guide/installation), [Quick start](https://jonobuilds.github.io/laravel-rust-tenancy/guide/quick-start), [How isolation works](https://jonobuilds.github.io/laravel-rust-tenancy/guide/how-isolation-works)
- **Database per tenant:** [Creating and removing tenants](https://jonobuilds.github.io/laravel-rust-tenancy/database/creating-and-removing-tenants), [Pending databases](https://jonobuilds.github.io/laravel-rust-tenancy/database/pending-databases), [Database servers](https://jonobuilds.github.io/laravel-rust-tenancy/database/database-servers), [Connections](https://jonobuilds.github.io/laravel-rust-tenancy/database/connections), [Pinning central drivers](https://jonobuilds.github.io/laravel-rust-tenancy/database/pinning-central-drivers), [Tenant tables and the central rule](https://jonobuilds.github.io/laravel-rust-tenancy/database/tenant-tables), [Migrations and console commands](https://jonobuilds.github.io/laravel-rust-tenancy/database/migrations), [PostgreSQL](https://jonobuilds.github.io/laravel-rust-tenancy/database/postgresql), [MySQL](https://jonobuilds.github.io/laravel-rust-tenancy/database/mysql), [SQLite](https://jonobuilds.github.io/laravel-rust-tenancy/database/sqlite)
- **Features:** [Resolvers and middleware](https://jonobuilds.github.io/laravel-rust-tenancy/features/resolvers-and-middleware), [Sessions](https://jonobuilds.github.io/laravel-rust-tenancy/features/sessions), [Queued jobs](https://jonobuilds.github.io/laravel-rust-tenancy/features/queued-jobs), [Cache, locks and rate limits](https://jonobuilds.github.io/laravel-rust-tenancy/features/cache), [Signed URLs](https://jonobuilds.github.io/laravel-rust-tenancy/features/signed-urls), [Custom domains](https://jonobuilds.github.io/laravel-rust-tenancy/features/custom-domains), [Testing](https://jonobuilds.github.io/laravel-rust-tenancy/features/testing)
- **Reference:** [Configuration](https://jonobuilds.github.io/laravel-rust-tenancy/reference/configuration), [Errors](https://jonobuilds.github.io/laravel-rust-tenancy/reference/errors), [Console commands](https://jonobuilds.github.io/laravel-rust-tenancy/reference/console-commands), [API on docs.rs](https://docs.rs/laravel-rust-tenancy)
- **Project:** [Known limits](https://jonobuilds.github.io/laravel-rust-tenancy/project/known-limits), [Security reviews](https://jonobuilds.github.io/laravel-rust-tenancy/project/security-reviews), [Changelog](CHANGELOG.md)

Read [the essentials](https://jonobuilds.github.io/laravel-rust-tenancy/guide/how-isolation-works#essentials) before writing tenant code: streamed response bodies, spawned tasks and inline jobs need the package's wrappers.

## Testing

```bash
cargo test --all-features
```

Every suite runs on each driver: **`TENANCY_TEST_DRIVER`** selects `postgres` (the default), `mysql` or `sqlite`. Tests that need a server read it from **`TENANCY_TEST_DATABASE_URL` only**, and Redis tests from `TENANCY_TEST_REDIS_URL`. If unset, they skip locally and fail in CI. SQLite needs no server. [compose.yaml](compose.yaml) starts PostgreSQL on port 54329 and MySQL on port 33069:

```bash
docker compose up -d
```

```bash
TENANCY_TEST_DATABASE_URL=postgres://tenancy:tenancy@127.0.0.1:54329/postgres cargo test --all-features
```

```bash
TENANCY_TEST_DRIVER=mysql TENANCY_TEST_DATABASE_URL=mysql://tenancy_test:tenancy@127.0.0.1:33069/information_schema cargo test --all-features
```

```bash
TENANCY_TEST_DRIVER=sqlite cargo test --all-features
```

Setting up test users, and testing your own application with the `testing` feature: [Testing](https://jonobuilds.github.io/laravel-rust-tenancy/features/testing).

## Contributing

Enable the pre-commit hook once per clone. It runs the same checks as CI:

```bash
git config core.hooksPath .githooks
```

When a commit touches `docs/` or a Markdown file, the hook also builds the docs site and checks its links and `#anchors` (`scripts/docs-check.sh`), which needs the site's dependencies once:

```bash
cd docs && npm ci
```

**Before every release**, run `scripts/docs-check.sh` along with the test suite: a release isn't ready until the docs site builds with no dead link or anchor. CI's "Docs site" check runs it on every pull request.

The design is in [SPEC.md](SPEC.md), findings from the framework source in [NOTES.md](NOTES.md), and the three security reviews in [REVIEW.md](REVIEW.md), [REVIEW-2.md](REVIEW-2.md) and [REVIEW-3.md](REVIEW-3.md). More in [Testing](https://jonobuilds.github.io/laravel-rust-tenancy/features/testing#contributing).

## Licence

MIT. See [LICENSE](LICENSE).
