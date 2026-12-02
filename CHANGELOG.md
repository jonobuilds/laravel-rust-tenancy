# Changelog

All notable changes to `laravel-rust-tenancy` are recorded here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/). Until 1.0, a minor version may change the public API. [UPGRADE.md](UPGRADE.md) says what to change when you upgrade.

## [0.1.0-beta.3] - 2026-12-02

MySQL and SQLite support in both modes, and a tenant lifecycle API. Requires `laravel-rust` `=0.1.4` and Rust 1.99. The upgrade guide (`UPGRADE.md`) lists what to change.

### Breaking

- **A tenant database made outside `Tenants::provision` isn't ready**, so requests for it fail with `TenantNotReady` (`503`). Each tenant database now carries a `tenant_provisioning` marker, written by `Tenants::provision`, `tenants:create-database --migrate`, `tenants:migrate` and `testing::with_tenant_database`. Databases from earlier versions that have a `tenant_migrations` table count as ready. A tenant database without one (an application with no tenant migrations, or a database created by hand or restored from a backup) doesn't: run `tenants:create-database --migrate` once after upgrading, or call `provisioning::mark_ready` on it.

### Security

Four gaps in the single-database write guard. The first three affected **0.1.0-beta.1 and 0.1.0-beta.2** in the experimental single-database mode on PostgreSQL, the only driver those versions supported; the fourth only exists on MySQL, which is new in this release. Inside a tenant scope, each let a mass update or delete on a tenant table reach other tenants' rows. They're closed on every driver, read from tokens rather than from spaced text:

- **Several statements in one call** (`SELECT 1; DELETE FROM posts`): the guard allowed the call on the strength of its first statement. PostgreSQL runs every statement through the simple protocol (`.unprepared()`), and SQLite always does.
- **`OR(` without a space** (`… WHERE posts.tenant_id = 'acme' AND true OR(true)`): the guard looked for the text ` or `.
- **`BETWEEN … AND`** (`… WHERE title BETWEEN '' AND posts.tenant_id = 't'`): the guard took the `AND` for a conjunction, so the tenant predicate looked like a top-level condition. On PostgreSQL this needed a tenant key that reads as a boolean, such as `t`, `true` or `yes`.
- **`XOR`, and MySQL's `||`**, which are `OR`s there: refused at the top level of a `WHERE`. Not reachable on PostgreSQL, where `XOR` is a syntax error and `||` concatenates.

### Added

- **MySQL and SQLite**, through new `mysql` and `sqlite` features (mapping to the framework's `database-mysql` and `database-sqlite`). `postgres` stays the default. Database-per-tenant mode is supported on all three drivers; single-database mode is experimental on all three. The tenant driver is the template connection's, and mixed central and tenant drivers refuse to boot. MariaDB isn't supported.
  - `MySqlDatabaseManager`: backtick-quoted names, existence from `information_schema`, a 64-character limit, and `GET_LOCK` for the migrator. MySQL can't roll back schema changes, so a tenant migration that fails part-way is recorded and reported as **partially applied**, and later runs refuse to pass it until it's repaired (`TenancyError::PartiallyApplied`).
  - `SqliteDatabaseManager`: one file per tenant in `TenancyConfig::sqlite_directory`. Every path is proven to be a regular, singly linked file inside the canonical directory before any file operation; symlinks are refused, files are created exclusively, and connections are checked with `PRAGMA database_list`. In-memory, read-only, immutable and custom-VFS templates are refused. The migrator locks with `BEGIN IMMEDIATE` on a lock file beside the tenant's file.
  - `AnyDatabaseManager` picks the manager for the template's driver.
  - The query guards read each driver's dialect (comments, quoting, parameters, MySQL's executable comments and modifiers, SQLite's conflict clauses), and read MySQL every way its `sql_mode` allows.
- **Tenant lifecycle.** `Tenants::provision` creates a tenant's database, runs its migrations and marks it ready, under the tenant's migration lock, safely re-runnable after a partial failure; `Tenants::deprovision` closes its pools and drops its database. The `ProvisionTenant` queued job provisions after signup and fails for good when the row is gone. The console commands run the same code.
- **Not-ready tenants.** A request for a tenant whose row exists but whose database isn't provisioned fails with `TenancyError::TenantNotReady` (`503` by default, `TenancyConfig::not_ready_status`), before any scope is entered. Readiness is a marker in each tenant database, read only when a tenant's connection is registered, so ready tenants cost no query per request. `provisioning::mark_ready` marks a database made some other way.
- **`tenant_finder!`** generates a `TenantFinder` (find, and a keyset `chunk`) for a model whose key is one column.
- **The `default-tenant` feature**: a central `tenants` table with its migration, `TenantRecord` and `TenantRecords`, and an optional `tenant_domains` table that plugs into `DomainResolver` through `default_tenant::find_domain`.
- **Errors:** `TenantNotReady`, `ProtectedDatabase`, `WrongDriver`, `MixedDrivers`, `DriverNotEnabled`, `UnsupportedDriver`, `SqliteDirectory`, `OutsideDirectory` and `PartiallyApplied`.
- **Docs:** a drivers-and-modes support table, a page per driver, and "Creating and removing tenants".
- **The example app** signs a team up over HTTP: one call creates its row and provisions its database. Its finder is generated by `tenant_finder!`.
- **CI** runs every suite on PostgreSQL 18, MySQL 8.4 and SQLite, lints each driver feature on its own, and the daily re-pin check covers all three drivers.

### Changed

- `TenancyConfig::database_name_for(key, driver)` checks a name against the driver's limit; `DatabaseNameTooLong` carries the limit.
- `MigrationStatus` has a `partially_applied` field, and `tenants:migrate:status` reports partially applied migrations.
- `tenants:create-database` without `--migrate` leaves tenants not ready (see Breaking); with it, it provisions them. `tenants:migrate` marks each tenant ready when its run finishes.
- The `testing` feature no longer turns on `postgres`; `testing::with_tenant_database` provisions and deprovisions through the lifecycle API.
- SQLite tenant connections use write-ahead logging.
- `actions/checkout` is v7 in every workflow.

### Fixed

- The central-database check now reads an SQLite URL's file name percent-decoded, as `SQLx` does.
- The `testing` module's dependency line named 0.1.0-beta.1; it's now generated from the crate's version.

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
