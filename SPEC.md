# laravel-rust-tenancy: multi-tenancy for Laravel Rust

Working title. Spec written 1st December 2026 against `laravel-rust` 0.1.2 (first beta). It was revised the same day after milestone 0. Findings with source references are in `NOTES.md`.

## Read this first (for the coding agent)

- **Pin the framework:** `laravel = { package = "laravel-rust", version = "=0.2.0" }` (re-pinned from `=0.1.2` to `=0.1.3` after the third review, to `=0.1.4` before publishing, to `=0.1.5` for 0.1.0-beta.5, to `=0.1.6` for 0.1.0-beta.10, then to `=0.2.0` for 0.2.0-beta.1, where the package's minor version started following the framework's; see NOTES.md). It is a beta, and its internal crates change between patch releases.
- **Requires Rust 1.99+.** Check `rustc --version` before anything else.
- **The framework source is the documentation.** After the first `cargo fetch`, read it under `~/.cargo/registry/src/*/laravel-rust-*-0.1.2/`, and confirm every signature there before using it. Hosted docs are at https://laravel.com/rust/docs.
- **Depend only on the umbrella crate** (`laravel-rust`, imported as `laravel`). The `laravel-rust-*` crates are internal and say so.
- The original spec was written from reading source, not from compiling. Milestone 0 resolved its unverified items (see below and `NOTES.md`). If anything else turns out to be wrong, stop and report rather than working around it silently.
- Reference for package conventions: `spatie-laravel-permission` 0.1.0 on crates.io. Its layout is `provider.rs`, `config.rs`, `middleware.rs`, `commands.rs`, `models.rs`, `schema.rs`, `error.rs` and `tests/`.

## Goal

A package that makes a Laravel Rust application tenant-aware with the least possible application code, and that **fails closed**: when no tenant is resolved, tenant-scoped work errors instead of running unscoped.

There are two isolation modes, selectable per application:

1. **Database per tenant** (the primary mode for v0.1)
2. **Single database**, with a `tenant_id` column and explicit scoping

## Non-goals for v0.1

- Automatic query scoping in single-database mode. The framework has no global scopes (see "Known framework gaps").
- **Postgres row-level security.** Moved to 0.2 (see "Deferred to 0.2").
- **`tenants:run`.** Moved to 0.2.
- Tenant-aware file storage, broadcasting channels or search indexes
- Billing, a tenant onboarding UI, or domain and SSL provisioning
- MySQL- or SQLite-specific isolation features. Those databases work in database-per-tenant mode only.

## Verified in source (0.1.2)

| Capability | API | Notes |
|---|---|---|
| Context values | `laravel::context::{add, add_hidden, get, get_hidden, has, forget}` | **Shared by every task of a request.** `laravel::task::spawn` shares the context rather than copying it. Values must be JSON-serialisable. `add` values appear on every log line, and `add_hidden` values don't. Panics outside an application context. The package's `tenant` value is **a log label only**, and nothing reads the tenant from it. |
| Context travels to queued jobs | automatic | The job payload carries `context` and `hidden_context`, and the worker restores them. Not used to carry the tenant (see "Jobs"). |
| Middleware | `laravel::http::Middleware` with `async fn handle(&self, request: Request, next: Next) -> laravel::Result<Response>` | `next.run(request).await` returns `Response`, not `Result`. Returning `Err` skips the rest of the stack. Middleware is attached **by value**, and there are no string aliases. |
| Request inspection | `request.host() -> String`, `request.header(name) -> Option<&str>`, `request.path() -> &str` | |
| Scoped default connection | `laravel::db::using_connection(name, future)` | Applies inside `future`, including tasks started with the framework's `task::spawn`. **Not inherited by raw `tokio::spawn`.** It also redirects every framework driver that falls back to the default connection (see "Boot check"). |
| Runtime connections | `laravel::db::manager()`, then `add_connection(name, ConnectionConfig)`, `configuration(name)`, `remove_connection`, `purge`, `disconnect`, `connection_names` | `configuration` returns a copy to modify and re-register. |
| Query veto hook | `manager().before_executing(Fn(&QueryInfo) -> Result<()>)` | Synchronous. It can inspect a query (including `QueryInfo.connection`) and reject it, but it can't run SQL. |
| Models | `#[derive(Model)]` accepts only `table` and `connection`. `Model::query()` returns `laravel::db::Builder<Self>`. | There's no hook to modify every query. |
| Query composition | `Builder::scope(self, impl FnOnce(Self) -> Self)`, `.filter(col("x").eq(v))` | |
| Cache drivers | The cache driver registry has `extend(name, factory)`. `laravel::cache::store(name)` | The cache prefix is fixed at config time. |
| Migrations | Functions shaped `async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()>`. `Registrar::migrations().add(..)` | **`Migrator` isn't exported.** Package migrations registered through the registrar run with the application's central `migrate`. |
| Providers | `laravel::foundation::ServiceProvider` with optional `config`, `register` and `boot` hooks. Added with `Application::configure().with_providers(|p| p.add(..))`. Typed config via `.with_config(..)` and `app.config().section::<T>()` | |
| Console commands | `#[derive(clap::Parser)] #[command(name = "..")]` plus `#[laravel::console::command] impl X { async fn handle(self, ..) -> laravel::Result<u8> }`, registered with `app.commands().add::<X>()` | There's no public API for running another command in-process. |
| HTTP tests | `app.get("http://acme.example.test/..")`, or `.header("host", ..)` on a `TestRequest` | `TrustHosts` doesn't check anything in `testing`. In production it trusts only the `APP_URL` host and its subdomains. |

## Resolved in milestone 0

1. **Provider hooks:** `config`, `register` and `boot`. Middleware has no aliases and is attached by value.
2. **Migrator for a named connection:** not possible through the public API. The built-in `migrate --database=CONNECTION` runs the application's single migration set on a given connection. There's no flag for choosing a migration set or directory (`--schema-path` is a SQL dump). **Whether to build the package migrator is waiting on Jonathan** (see "Tenant migrations").
3. **Console commands:** clap plus `#[command]`. Commands can't be invoked from other commands, hence `tenants:run` moving to 0.2.
4. **Host header in tests:** supported.
5. **`using_connection` coverage:** it covers sessions, the database cache, the database queue, job batches, feature flags and workflows whenever their connection setting is unset. Hence the boot check.
6. **Per-query statement:** none exists. RLS moves to 0.2.

## Public API

```rust
use laravel_rust_tenancy::{Tenant, tenancy};

// The application implements this on its own model.
pub trait Tenant: Send + Sync + Clone + 'static {
    /// Stable identifier, stored in context and job payloads.
    fn tenant_key(&self) -> String;
    /// Database-per-tenant mode: the connection name for this tenant.
    fn connection_name(&self) -> String { format!("tenant_{}", self.tenant_key()) }
}

tenancy::current_key() -> Option<String>          // from context, cheap
tenancy::current::<T>() -> laravel::Result<T>     // loaded tenant, memoised per context
tenancy::require_key() -> laravel::Result<String> // Err(TenancyError::NoTenant) when absent
tenancy::run(&tenant, async { .. }).await         // run a future as a tenant
tenancy::central(async { .. }).await              // run a future with tenancy suspended
tenancy::spawn(async { .. })                      // spawn a task that keeps the tenant scope
```

### Resolvers

```rust
pub trait TenantResolver: Send + Sync + 'static {
    fn resolve(&self, request: &Request) -> impl Future<Output = laravel::Result<Option<String>>> + Send;
}
```

Shipped resolvers:

- `SubdomainResolver`, with configured central domains
- `DomainResolver`, a full host lookup through a finder the app supplies
- `HeaderResolver`, defaulting to `X-Tenant`
- `PathResolver`, using the first path segment

Resolvers return a tenant key, and a `TenantFinder` supplied by the app maps the key to a tenant. The `DomainResolver` documentation must say that production apps need `middleware.trust_hosts(..)` for custom tenant domains.

### Middleware

Middleware is attached by value, for example `.middleware(InitializeTenancy::new(SubdomainResolver::new(..)))`.

- `InitializeTenancy<R: TenantResolver>` resolves and loads the tenant, then runs the rest of the stack inside `tenancy::run`. `tenancy::run` sets the `tenant` context value as a log label. An unresolved tenant returns 404 by default, and this is configurable.
- `PreventAccessFromCentralDomains` and `EnsureCentral` are for route groups that must be one or the other.

### Database per tenant

- `tenancy::run` registers the tenant's connection on first use with `manager().add_connection`. It derives the `ConnectionConfig` from a template connection (`manager().configuration("tenant_template")`) with the database name swapped, then wraps the future in `db::using_connection`.
- A bounded LRU holds the registered tenant connections. The size (`connection_cache_size`) is configurable and defaults to 100. It bounds **idle** connections: a connection in use by a running scope is never evicted. Evicted entries are disconnected, which closes their pools at once, and then unregistered with `remove_connection`. They're not `purge`d, because `purge` keeps the name registered. A test checks `pg_stat_activity` for this.
- A tenant's `connection_name()` may not be an already-configured connection name, so a tenant can't replace the central connection. Templates with read or write endpoints are refused in v0.1.
- `tenancy::central` switches the default connection back to `central_connection`, or to the application's configured default.
- The `TenantDatabaseManager` trait has `create`, `drop` and `exists`, with a Postgres implementation.

#### Boot check

`using_connection` redirects any framework driver whose connection setting is unset. In **database-per-tenant mode only**, the provider's `boot` checks each database-backed driver that's in use:

- sessions: `SESSION_CONNECTION`
- the database cache: `DB_CACHE_CONNECTION`, and `DB_CACHE_LOCK_CONNECTION` if locks use the database
- the database queue, including batches: `DB_QUEUE_CONNECTION`
- feature flags: `DB_FEATURE_CONNECTION`
- workflows: `DB_WORKFLOW_CONNECTION`

If any of them is missing, boot fails with **one error that lists every missing setting**. The package never pins them silently. Single-database mode doesn't run the check.

#### Tenant migrations (package migrator, milestone 3)

Decided on 1st December 2026: the package ships its own migrator. The built-in `migrate --database` can't run a separate migration set (see `NOTES.md`). The migrator is built in milestone 3, alongside tenant database creation.

- Tenant migrations have the same function signature as framework migrations: `async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()>`.
- Tenant migrations are **registered explicitly with the package**, by name and function, for example `TenantMigrations::new().add("2026_12_01_000001_create_projects", create_projects::migrate)`. They are never mixed with the application's central `Migrations`.
- Migrations run forward only. Besides running them, the migrator reports status: which migrations have run and which are pending.
- Each migration runs in its own transaction, together with its bookkeeping row.
- Each tenant database has its own `tenant_migrations` table.
- A Postgres advisory lock is held for each tenant while its migrations run, so two concurrent runs can't migrate the same tenant.
- The upstream request to export `Migrator` is drafted in `UPSTREAM_ISSUE.md` and **not posted**. If it's accepted, the package can switch to the framework's migrator after a re-pin.

### Single database (experimental in v0.1)

The framework has no global scopes, so scoping is explicit. **Single-database mode is experimental in v0.1, and enforcement arrives with PostgreSQL row-level security in 0.2.** The query guard and scoped helpers (`insert_for_tenant`, `upsert_for_tenant`, `first_or_create_for_tenant`, `update_or_create_for_tenant`) narrow the gaps found in review (F3 and F7). Relations (F12) remain unscoped until RLS.

- `TenantModel::for_tenant()` returns the model's query filtered to the current tenant, or fails with `TenancyError::NoTenant`. `Model::query()` stays unscoped.
- `BelongsToTenant` adds a tenant column (`TENANT_COLUMN`) and hook helpers. `belongs_to_tenant!(Model, column)` implements both traits and the model's `Hooks` (declare it `#[model(hooks)]`):
  - Creating fills the tenant column, and refuses another tenant's key.
  - Updating or deleting an instance that belongs to another tenant is refused with `WrongTenant`, which renders as 404.
  - Changing a row's tenant column is refused.
  - Outside a tenant scope, every write is refused.
  - Query-level writes run no hooks. `for_tenant()` filters the rows they match but not the values they write, so in a tenant scope a query guard refuses mass updates that set the tenant column, upserts, and bulk inserts on registered tenant tables.
- **Route model binding exists** (`Bound<M>` or a model handler argument) and is unscoped. A test shows it reading another tenant's row in single-database mode. `TenantBound<M>` is the scoped alternative: it responds 404 unless the row belongs to the current tenant.
- Tenant-scoped uniqueness: `Rule::unique(col).filter(Model::tenant_column.eq(key))`, plus a composite unique index (README).

### TenantRef

`TenantRef<M>` is a job field that serialises only the model key. The `Queueable` derive treats it as plain JSON, not as a model; a test inspects the stored payload. `.load().await` reads the row through `M::for_tenant()` inside the active tenant scope, fails with `NoTenant` outside one, and returns a 404 error when the tenant has no such row. A test in database-per-tenant mode puts a row with the same key in the central database. A plain model field loads the central row, while `TenantRef` loads the tenant's.

### Jobs

The framework shares one context between all the tasks of a request, so the context payload can carry the wrong tenant when one request works for several tenants concurrently (see `NOTES.md`, "Milestone 1 findings"). Therefore:

- A `JobTenant` field **captures the tenant key from the package's own task-local at dispatch time** (`JobTenant::current()` or `JobTenant::require()`) and serialises it in the job's own data. `TenantAware::new(&self.tenant, finder)` is the job's middleware.
- A tenant the finder no longer knows fails the job for good, without retries.
- A job's model fields are reloaded before middleware runs, on the central connection. In database-per-tenant mode this **fails silently**: either a wrong central row with the same key is loaded, or the job is deleted as missing models. No package-side guard is possible (see `NOTES.md`, milestone 5), so tenant jobs carry model keys, not models. Upstream issue 2 is drafted in `UPSTREAM_ISSUE.md`.
- In the worker, `TenantAware` re-enters `tenancy::run` from that field before the job body runs.
- **The tenant is never read from the job's context payload.**
- A job dispatched with no tenant records none and runs centrally.
- Required test: one request dispatches jobs for two tenants concurrently, and each job runs under its own tenant.

### Cache

`TenantCache` wraps a store from `laravel::cache::store(..)` and prefixes keys with `tenant:{key}:`. It errors when no tenant is set. Do not attempt to change the global prefix.

- **Locks:** `Repository::lock` uses the name as given, so `TenantCache::lock` and `restore_lock` prefix it. Two tenants can hold a lock of the same name at once.
- **Rate limiter:** `laravel::rate_limit` keys aren't tenant-aware, so `TenantCache::attempt`, `check`, `hit` and `clear` prefix them.
- **HTTP `Throttle`:** not wrapped. It counts by user ID or IP address, and user IDs repeat across tenants in database-per-tenant mode. The README shows a tenant-qualified `.by(..)`.

### Console

The commands read tenants from the `Tenants` service, which wraps the application's `TenantFinder`. They walk tenants with `TenantFinder::chunk(after, limit)`, keyset pagination in key order, `--chunk` at a time (default 100). They never load every tenant at once. The application registers `Tenants::new(finder)` and its `TenantMigrations` with `with_services`.

- `tenants:list`
- `tenants:migrate [--tenant=KEY]` runs tenant migrations for one tenant or for all of them, **one tenant at a time**. It continues past failures, reports a summary, and exits non-zero if any tenant failed.
- `tenants:migrate:status [--tenant=KEY]`
- `tenants:create-database [--tenant=KEY] [--migrate]` creates missing databases and skips existing ones. It's safe to re-run after a partial failure.
- `tenants:drop-database --tenant=KEY --force` (database-per-tenant mode). It closes this process's pool for the tenant first.

### Configuration

`TenancyConfig` is a typed section with these fields:

- `mode`: `Database` or `SingleDatabase`
- `central_domains`
- `central_connection`
- `template_connection`
- `tenant_column`, defaulting to `tenant_id`
- `connection_cache_size`
- `unresolved`: `NotFound` or `Central`

### Testing support

Behind a `testing` feature (built before publishing, as `laravel_rust_tenancy::testing`):

- `tenancy::testing::as_tenant(&tenant, async { .. })`
- a helper that creates and tears down a tenant database for each test

## Safety invariants

Each one needs a test.

1. Tenant-scoped helpers return `TenancyError::NoTenant` when no tenant is set. They never fall back to the central connection or to unfiltered queries.
2. Two concurrent requests for different tenants never see each other's connection or context. Test with interleaved awaits.
3. A job dispatched under tenant A runs under tenant A, including after a retry, and including when the same request dispatches jobs for tenant B concurrently.
4. `tenancy::central` inside a tenant scope restores the tenant afterwards, including on panic or early return.
5. Tenant keys are validated against `[a-z0-9_-]{1,64}` (lowercase only; uppercase is rejected, not folded) before they're used in a connection name, database name or cache key. Database names are never built from unvalidated input.
6. Raw `tokio::spawn` loses the scope. Document this prominently, and provide `tenancy::spawn`, which carries it.
7. In database-per-tenant mode, the application doesn't boot while a database-backed session, cache, queue, feature or workflow driver has no explicit connection.
8. A workflow run, wait token or unique key of one tenant is never reached by another tenant's start, resume, find, cancel or list; a workflow call with no scope is refused rather than treated as central; a run's tenant survives the loss of its attributes; and the application doesn't boot while the default workflow store isn't tenant-aware (`tests/workflows.rs`, `tests/review9.rs`, 0.2.0-beta.6).

## Known framework gaps

- **No global scopes.** Single-database mode can't be automatic. This is worth an upstream issue or PR on `laravel/rust`, linked from the README.
- **`Migrator` isn't exported.** See "Tenant migrations" and `UPSTREAM_ISSUE.md`.
- **Commands can't be invoked from other commands.** This blocks `tenants:run`.
- **Fixed cache prefix.** Hence the wrapper.
- **No hook around a workflow run's advance, and `/_workflow/resume` can't be unmounted.** Hence `workflows::as_tenant` and the package's own resume route. See `UPSTREAM_ISSUE.md`.
- **Beta churn.** Expect to re-pin and adjust on each framework release. Keep an `UPGRADE.md`.

## Deferred to 0.2

- **Postgres row-level security.** The intended design is a transaction-scoped helper. As the first statement of each tenant transaction it runs `SELECT set_config('app.tenant_id', $1, true)`, with the tenant key as a bound parameter. Connection-per-tenant RLS (per-tenant pools with `init_sql`) was considered and rejected. Open questions: how to guarantee every tenant query runs inside such a transaction, and a migration helper that emits `FORCE ROW LEVEL SECURITY`.
- **`tenants:run`.**

## Milestones

Stop after each one, run the checks, and report before continuing.

| # | Deliverable | Done when |
|---|---|---|
| 0 | Resolve the six unverified items and write the findings to `NOTES.md` | Done, 1st December 2026 |
| 1 | Crate skeleton, config, error type, `Tenant` trait, context helpers, `tenancy::run` / `central` / `spawn` (no database yet) | Invariants 1, 4 and 5 tested |
| 2 | Resolvers and `InitializeTenancy` middleware | HTTP tests for each resolver, including unresolved and central-domain cases |
| 3 | Database per tenant: connection registration, LRU, `TenantDatabaseManager` for Postgres, boot check, tenant migrator (`TenantMigrations`, `tenant_migrations` table, one transaction per migration, advisory lock, status) | Invariant 2 tested against real Postgres with two tenant databases. Invariant 7 tested. The migrator is tested for a failed migration rolling back, a rerun skipping migrations that already ran, and concurrent runs on one tenant being serialised by the lock |
| 4 | Jobs: `TenantAware`, with the key captured from the task-local and carried in the job's own data | Invariant 3 tested with the database queue driver, including one request dispatching jobs for two tenants concurrently |
| 5 | Console commands | `tenants:migrate` runs tenants one at a time. It's tested across two tenants, one with a failing migration, as is `tenants:migrate:status` |
| 6 | Single database: `BelongsToTenant`, `TenantBound`, `TenantRef`, `TenantCache` | Cross-tenant read and write attempts fail in tests. An unscoped binding is shown to leak, and `TenantBound` doesn't. `TenantRef` loads the tenant's row. Two tenants hold the same named lock |
| 7 | Example app under `examples/`, README, `UPGRADE.md` | A fresh clone runs the example with the documented steps. Done 2nd December 2026: `examples/saas`, checked end to end by its `smoke.sh` locally and in CI |

## Quality bar

- `cargo fmt --check`, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo test --all-features` and `cargo test --doc` all pass.
- `#![forbid(unsafe_code)]`
- Every public item is documented, with a doc example that compiles.
- Integration tests use a real Postgres (a Docker Compose file in the repo), not mocks.
- Licence: MIT, matching the framework and the Spatie ports.
- `rust-version = "1.99"` in `Cargo.toml`

## Decisions for Jonathan

1. **Crate name.** `tenancy` is taken on crates.io by an unrelated generic crate. Candidates checked on 1st December 2026 are listed in the handover message.
2. **Publish under a personal account or an organisation.**
3. ~~RLS in v0.1 or 0.2.~~ Decided: 0.2, with the transaction-scoped `set_config` design.
4. ~~Tenant migrator.~~ Decided: build the package migrator in milestone 3.
5. ~~**Copyright holder for `LICENSE`.**~~ Decided: MIT, copyright 2026 Jonathan MacGregor.

## Housekeeping

- One commit per milestone.
- `UPSTREAM_ISSUE.md` holds the drafted request to export `Migrator`. It is not posted.
