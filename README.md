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

An **unofficial** package for [Laravel Rust](https://laravel.com/rust/docs) (`laravel-rust` 0.1.4, beta), not affiliated with or endorsed by Laravel. Each tenant gets its own PostgreSQL database, and everything a request, job or command does for a tenant runs against that database. The package **fails closed**: when no tenant is set, or the tenant and the connection disagree, tenant work errors instead of running unscoped or against the central database.

**Documentation: [jonobuilds.github.io/laravel-rust-tenancy](https://jonobuilds.github.io/laravel-rust-tenancy/)**

## Modes

| Mode | Status in v0.1 | How tenants are kept apart |
|---|---|---|
| **Database per tenant** | **Supported.** Use this mode | Each tenant has its own database. Inside a tenant scope the default connection is the tenant's, every tenant helper checks that the scope and the connection agree, and every query on a tenant connection is checked when it executes |
| Single database | **Experimental** until row-level security in 0.2 | Shared tables with a tenant column. Reads are scoped only where you use `for_tenant()`, and writes are checked by a best-effort guard. See [Single-database mode](https://jonobuilds.github.io/laravel-rust-tenancy/single-database) |

## Requirements

- Rust 1.99 or newer
- `laravel-rust` `=0.1.4`
- PostgreSQL

Each release of `laravel-rust-tenancy` supports exactly one `laravel-rust` version, and pins it with `=`. The package relies on a few hidden framework APIs and on framework behaviour that can change in a patch release while Laravel Rust is in beta, so a version it hasn't been checked against isn't allowed to build.

| `laravel-rust-tenancy` | `laravel-rust` |
|---|---|
| 0.1.0-beta.2 | 0.1.4 |
| 0.1.0-beta.1 | 0.1.4 |

**Upgrade the two together.** See [Version pairing](https://jonobuilds.github.io/laravel-rust-tenancy/reference/version-pairing) and the [upgrade guide](UPGRADE.md).

## Quick start

```toml
[dependencies]
laravel = { package = "laravel-rust", version = "=0.1.4", default-features = false, features = ["database-postgres"] }
laravel-rust-tenancy = "0.1.0-beta.2"
```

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

## Documentation

- **Guide:** [Introduction](https://jonobuilds.github.io/laravel-rust-tenancy/guide/introduction), [Installation](https://jonobuilds.github.io/laravel-rust-tenancy/guide/installation), [Quick start](https://jonobuilds.github.io/laravel-rust-tenancy/guide/quick-start), [How isolation works](https://jonobuilds.github.io/laravel-rust-tenancy/guide/how-isolation-works)
- **Database per tenant:** [Connections](https://jonobuilds.github.io/laravel-rust-tenancy/database/connections), [Pinning central drivers](https://jonobuilds.github.io/laravel-rust-tenancy/database/pinning-central-drivers), [Tenant tables and the central rule](https://jonobuilds.github.io/laravel-rust-tenancy/database/tenant-tables), [Migrations and console commands](https://jonobuilds.github.io/laravel-rust-tenancy/database/migrations)
- **Features:** [Resolvers and middleware](https://jonobuilds.github.io/laravel-rust-tenancy/features/resolvers-and-middleware), [Sessions](https://jonobuilds.github.io/laravel-rust-tenancy/features/sessions), [Queued jobs](https://jonobuilds.github.io/laravel-rust-tenancy/features/queued-jobs), [Cache, locks and rate limits](https://jonobuilds.github.io/laravel-rust-tenancy/features/cache), [Signed URLs](https://jonobuilds.github.io/laravel-rust-tenancy/features/signed-urls), [Custom domains](https://jonobuilds.github.io/laravel-rust-tenancy/features/custom-domains), [Testing](https://jonobuilds.github.io/laravel-rust-tenancy/features/testing)
- **Reference:** [Configuration](https://jonobuilds.github.io/laravel-rust-tenancy/reference/configuration), [Errors](https://jonobuilds.github.io/laravel-rust-tenancy/reference/errors), [Console commands](https://jonobuilds.github.io/laravel-rust-tenancy/reference/console-commands), [API on docs.rs](https://docs.rs/laravel-rust-tenancy)
- **Project:** [Known limits](https://jonobuilds.github.io/laravel-rust-tenancy/project/known-limits), [Security reviews](https://jonobuilds.github.io/laravel-rust-tenancy/project/security-reviews), [Changelog](CHANGELOG.md)

Read [the essentials](https://jonobuilds.github.io/laravel-rust-tenancy/guide/how-isolation-works#essentials) before writing tenant code: streamed response bodies, spawned tasks and inline jobs need the package's wrappers.

## Testing

```bash
cargo test --all-features
```

Tests that need PostgreSQL read the server from **`TENANCY_TEST_DATABASE_URL` only**, and Redis tests from `TENANCY_TEST_REDIS_URL`. If unset, they skip locally and fail in CI. [compose.yaml](compose.yaml) starts PostgreSQL on port 54329:

```bash
docker compose up -d
```

```bash
TENANCY_TEST_DATABASE_URL=postgres://tenancy:tenancy@127.0.0.1:54329/postgres cargo test --all-features
```

Setting up a test role, and testing your own application with the `testing` feature: [Testing](https://jonobuilds.github.io/laravel-rust-tenancy/features/testing).

## Contributing

Enable the pre-commit hook once per clone. It runs the same checks as CI:

```bash
git config core.hooksPath .githooks
```

The design is in [SPEC.md](SPEC.md), findings from the framework source in [NOTES.md](NOTES.md), and the three security reviews in [REVIEW.md](REVIEW.md), [REVIEW-2.md](REVIEW-2.md) and [REVIEW-3.md](REVIEW-3.md). More in [Testing](https://jonobuilds.github.io/laravel-rust-tenancy/features/testing#contributing).

## Licence

MIT. See [LICENSE](LICENSE).
