# Changelog

All notable changes to `laravel-rust-tenancy` are recorded here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/). Until 1.0, a minor version may change the public API. [UPGRADE.md](UPGRADE.md) says what to change when you upgrade.

## [0.1.0-beta.2] - 2026-12-02

A documentation and packaging release. **No code changes:** nothing under `src/` changed, and the library is the same as 0.1.0-beta.1. It still requires `laravel-rust` `=0.1.4` and Rust 1.99.

### Added

- **A documentation site** at <https://jonobuilds.github.io/laravel-rust-tenancy/>, built with VitePress from the README, the upgrade guide, the example's README and the working notes. New pages explain how isolation works, summarise the three security reviews, and list the configuration, errors and console commands. Every Rust example on it is compile-checked against the crate. `Cargo.toml`'s `homepage` points to it.
- **A logo**, in the README and on the documentation site.

### Changed

- **A new README:** a short overview with the modes, requirements, version pairing and a minimal quick start, linking to the documentation site for everything else.

### Fixed

- **Install instructions.** They showed `laravel-rust-tenancy = "0.1"`, which Cargo doesn't resolve to a pre-release, so it now names the version in full. The queued-mail example now returns `Ok(())` after `send(..).await?`, which returns the sent message.
- **Packaging.** The `include` patterns in `Cargo.toml` are anchored to the package root. Unanchored, `"README.md"` also matched files elsewhere in the repository, such as the documentation site's dependencies. The package holds only the library, `README.md`, `CHANGELOG.md`, `UPGRADE.md` and `LICENSE`.

## [0.1.0-beta.1] - 2026-12-02

The first release. Requires `laravel-rust` `=0.1.4` and Rust 1.99. Database-per-tenant mode is the supported mode; single-database mode is experimental until row-level security in 0.2.

### Added

- **Tenant scope.** `tenancy::run`, `tenancy::central` and `tenancy::spawn`; `current_key`, `checked_key`, `require_key` and `current::<T>()`; `tenancy::stream` for streamed response bodies. Tenant keys are validated as `[a-z0-9_-]{1,64}` (lowercase only, never folded). Every tenant helper checks that the scope and the active connection agree, and fails closed when they don't.
- **Resolvers and middleware.** `SubdomainResolver`, `DomainResolver`, `PathResolver` and `HeaderResolver`, with one host normalisation for every resolver and central-domain check; `InitializeTenancy`, `EnsureCentral`, `PreventAccessFromCentralDomains` and `BindSessionToTenant`.
- **Database per tenant.** Tenant connections registered on first use from a template connection, with the server's database verified, an idle-connection LRU, and leases that never evict a connection in use. A query on a tenant connection outside that tenant's scope is refused when it executes, and `for_tenant()` pins its query to the tenant's connection. A boot check refuses to start while a database-backed framework driver, or the default cache store, would follow the tenant. An optional rule refuses tenant tables on the central connection (`CentralTableRule`).
- **Tenant migrations.** `TenantMigrations`, run per tenant with a `tenant_migrations` table, one transaction per migration and a PostgreSQL advisory lock. `PostgresDatabaseManager` creates and drops tenant databases, restricted to the configured prefix.
- **Console commands.** `tenants:list`, `tenants:migrate`, `tenants:migrate:status`, `tenants:create-database`, `tenants:drop-database` (a known tenant, or `--orphan`) and `tenants:doctor`.
- **Queued jobs.** `JobTenant` and the `TenantAware` job middleware, which carry the tenant in the job's own data and re-enter it on the worker, including retries; `JobTenant::scope` for `failed` hooks and callbacks; `TenantRef<M>` in place of model fields.
- **Cache.** `TenantStore`, which segments every key, lock and rate-limit key by tenant inside the store, with the `tenancy-memory` driver and, behind the `redis` feature, the `tenancy-redis` driver; `TenantCache` for any store.
- **Tenant-bound signed URLs.** `signed::signed_route`, `signed::temporary_signed_route` and the `ValidateTenantSignature` middleware.
- **Models.** `TenantModel` with `tenant_model!`; for single-database mode, `BelongsToTenant` with `belongs_to_tenant!`, scoped write helpers, `TenantBound<M>` for route binding, and a best-effort write guard.
- **Authentication for single-database mode.** `TenantUser`, the `TenantUsers` provider wrapper and the `EnsureUserBelongsToTenant` middleware.
- **Testing.** The `testing` feature: `testing::as_tenant` and `testing::with_tenant_database`, which creates, migrates and drops a tenant database per test.
- **An example application** in the repository (`examples/saas`), with a smoke script that CI runs.

### Known limitations

- **Single-database mode is experimental.** Reads are scoped only through `for_tenant()`; the write guard is best effort and not a boundary against raw SQL; a model whose key is reassigned can update or delete another tenant's row; a task that loses the scope looks central. Row-level security in 0.2 addresses these.
- **Queued mail and notifications can't be made tenant-aware** in this framework version. Send them from a `TenantAware` job.
- **Job model fields** are reloaded by the framework on the central connection before job middleware runs. Use `TenantRef<M>`.
- **Debounced jobs** dispatched inside a tenant scope aren't debounced.
- **PostgreSQL only** for database-per-tenant mode.
