# laravel-rust-tenancy: an unofficial multi-tenancy package for Laravel Rust

An **unofficial** package for [Laravel Rust](https://laravel.com/rust/docs) (`laravel-rust` 0.1.4, beta), not affiliated with or endorsed by Laravel. Each tenant gets its own PostgreSQL database, and everything a request, job or command does for a tenant runs against that database. The package **fails closed**: when no tenant is set, or the tenant and the connection disagree, tenant work errors instead of running unscoped or against the central database.

Unreleased, in development (working title). The design is in [SPEC.md](SPEC.md), findings from the framework source in [NOTES.md](NOTES.md), and three independent reviews in [REVIEW.md](REVIEW.md), [REVIEW-2.md](REVIEW-2.md) and [REVIEW-3.md](REVIEW-3.md). Upgrading: [UPGRADE.md](UPGRADE.md).

## Modes

| Mode | Status in v0.1 | How tenants are kept apart |
|---|---|---|
| **Database per tenant** | **Supported.** Use this mode | Each tenant has its own database. Inside a tenant scope the default connection is the tenant's, every tenant helper checks that the scope and the connection agree, and every query on a tenant connection is checked when it executes |
| Single database | **Experimental** until row-level security in 0.2 | Shared tables with a tenant column. Reads are scoped only where you use `for_tenant()`, and writes are checked by a best-effort guard. See [Single-database mode](#single-database-mode-experimental) |

## Status

| Milestone | State |
|---|---|
| 1. Tenant scope, config, errors, key validation | Done |
| 2. Resolvers and middleware | Done |
| 3. Database per tenant: connections, boot check, database manager, tenant migrator | Done |
| 4. Queued jobs | Done |
| 5. Console commands | Done |
| 6. Single-database mode (experimental), tenant models, tenant cache | Done |
| 7. Example app, README, `UPGRADE.md` | Done |

## Requirements

- Rust 1.99 or newer
- `laravel-rust` `=0.1.4` (see [Versions](#versions))
- PostgreSQL

## Versions

Each release of `laravel-rust-tenancy` supports exactly one `laravel-rust` version, and pins it with `=`. The package relies on a few hidden framework APIs and on framework behaviour that can change in a patch release while Laravel Rust is in beta, so a version it hasn't been checked against isn't allowed to build.

| `laravel-rust-tenancy` | `laravel-rust` |
|---|---|
| 0.1.0-beta.1 | 0.1.4 |

**A new `laravel-rust` release needs a new `laravel-rust-tenancy` release**, made by working through the [re-pin checklist](UPGRADE.md#re-pinning-laravel-rust-for-maintainers). Upgrade the two together. A daily workflow tests the package against the newest framework release and opens a "Framework re-pin needed" issue when it breaks.

## Quick start: database per tenant

The [example app](examples/saas) is a complete, runnable version of these steps, with instructions.

**1. Add the package and its provider.**

```toml
[dependencies]
laravel = { package = "laravel-rust", version = "=0.1.4", default-features = false, features = ["database-postgres"] }
laravel-rust-tenancy = "0.1"
```

```rust
Application::configure()
    .with_providers(|providers| {
        providers.add(TenancyServiceProvider);
    })
```

**2. Say what a tenant is, and how to find one.** A tenant's key is `[a-z0-9_-]{1,64}`. Implement `chunk` too, as a keyset query, so the `tenants:*` commands can walk every tenant:

```rust
impl Tenant for Team {
    fn tenant_key(&self) -> String { self.slug.clone() }
}

impl TenantFinder for Teams {
    type Tenant = Team;

    async fn find(&self, key: &TenantKey) -> laravel::Result<Option<Team>> {
        Team::query().filter(col("slug").eq(key.as_str().to_owned())).first().await
    }

    async fn chunk(&self, after: Option<&TenantKey>, limit: NonZeroUsize) -> laravel::Result<Vec<Team>> {
        let after = after.map_or_else(String::new, |key| key.as_str().to_owned());
        Team::query().filter(col("slug").gt(after)).order_by("slug").limit(limit.get() as u64).get().await
    }
}
```

**3. Configure it.** The application **refuses to boot** in database-per-tenant mode until the configuration is safe: a template connection for tenant databases, every database-backed framework driver pinned to the central connection (so sessions and queued jobs aren't written into tenant databases), a non-empty database prefix, and a default cache store that keeps tenants apart.

```rust
.with_config(|config, _env| {
    let central = config.database.default.clone();             // the connection DATABASE_URL defines
    let template = config.database.connections[&central].clone();
    config.database.add_connection("tenant_template", template);  // tenant connections copy it

    config.queue.batches.connection = Some(central.clone());    // the rest via .env, below
    config.cache.add_store("tenant", StoreConfig::custom(laravel_rust_tenancy::cache::MEMORY_DRIVER));
    config.cache.default = "tenant".into();

    let tenancy = config.section_mut::<TenancyConfig>();
    tenancy.central_connection = Some(central);
    tenancy.central_domains = vec!["example.com".into()];
    tenancy.database_prefix = "tenant_".into();                 // acme → tenant_acme
})
```

```dotenv
DB_CACHE_CONNECTION=postgres
DB_QUEUE_CONNECTION=postgres
DB_QUEUE_FAILED_CONNECTION=postgres
DB_FEATURE_CONNECTION=postgres
DB_WORKFLOW_CONNECTION=postgres
SESSION_CONNECTION=postgres
```

**4. Register the finder and the tenant migrations.**

```rust
.with_services(|app| {
    app.instance(Tenants::new(Teams));
    app.instance(TenantMigrations::new().add(
        "2026_12_02_000001_create_projects_table",
        tenant_migration!(create_projects_table::migrate),
    ));
})
```

**5. Route central and tenant requests.** `InitializeTenancy` resolves the tenant and runs the rest of the request inside it; an unknown tenant is a 404. `EnsureCentral` keeps central routes on the central domains. Add `BindSessionToTenant` to both groups in the `web` group (see [Sessions](#sessions-bind-them-to-the-tenant)):

```rust
routing.web(|route| {
    route.middleware(EnsureCentral).middleware(BindSessionToTenant).group(|route| {
        route.get("/", landing);
    });
    route
        .middleware(InitializeTenancy::new(SubdomainResolver::new(), Teams))
        .middleware(BindSessionToTenant)
        .group(|route| {
            route.get("/projects", projects);
        });
});
```

**6. Declare tenant models, and read with `for_tenant()`.**

```rust
#[model]
pub struct Project { pub id: i64, pub name: String }

tenant_model!(Project);

async fn projects() -> laravel::Result<String> {
    let projects = Project::for_tenant()?.get().await?;   // the tenant's own database
    // ...
}
```

**7. Create the tenant databases and migrate them.**

```bash
cargo run -- migrate
```

```bash
cargo run -- tenants:create-database --migrate
```

Other resolvers: `DomainResolver` (a lookup from the full host, for tenant-owned domains), `PathResolver` and `HeaderResolver` (read [its warning](#headerresolver-and-signed-urls) first).

## Essentials

> **⚠ Streamed response bodies run outside the tenant scope.** A `Streamed`, `JsonStream`, `EventStream` or `Download::stream` body is polled after the handler and every middleware have returned, so with no tenant and on the **central** connection. A plain model query inside it reads the central database and sends those rows to the tenant's client. **Wrap every streamed body that touches tenant data in `tenancy::stream(..)`** inside the handler. It re-enters the tenant and its connection on every poll:
>
> ```rust
> Streamed::new(tenancy::stream(stream! { /* tenant queries */ }))
> ```
>
> Rule B of the central-connection rule (below) refuses such queries on declared tenant tables as a backstop.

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

- **Hosts are compared in one form.** Every resolver and central-domain check goes through `resolvers::normalize_host`: lowercase, no port, no trailing dot. `example.com.` is the central domain `example.com`, and `acme.example.com.` is the tenant `acme`. `DomainResolver` passes that form to your lookup, so store custom domains the same way.
- **Tenant keys** must match `[a-z0-9_-]{1,64}`: lowercase only. An uppercase key such as `Acme` is rejected, never folded, so tenants can't meet on a case-insensitive database, collation or file system. The package builds connection names, database names, cache keys and SQL literals only from validated keys.
- **One scope, checked on every use.** A tenant scope records the tenant key, and in database-per-tenant mode the tenant's connection. Every tenant-scoped helper (`require_key`, `current`, `for_tenant`, `TenantRef::load`, `TenantStore`, `TenantCache`, `JobTenant`) goes through `tenancy::checked_key()`. That errors when the active default connection isn't the scope's (`ScopeConnectionMismatch`), or when a tenant connection is active with no tenant in scope (`TenantConnectionWithoutTenant`). Code that loses half of the scope fails instead of reading the wrong database. In database-per-tenant mode the check also runs **when each query executes**: a query on a tenant's connection outside that tenant's scope is refused with `TenantConnectionOutsideScope`, and `for_tenant()` pins its query to the tenant's connection. So a `for_tenant()` query awaited after its scope (in an unwrapped stream, say) fails instead of reading the central database.
- **Jobs run inline** (`dispatch_sync`, the `sync` queue connection, queued listeners, mail and notifications on `sync`) run in a fresh framework context, which resets the connection but not the package's scope. Tenant helpers there fail with `ScopeConnectionMismatch`. Give tenant jobs `TenantAware`, which re-enters the tenant properly.
- **Spawned tasks:** raw `tokio::spawn` **and** `laravel::task::spawn` do not carry the tenant. Use `tenancy::spawn`. A `laravel::task::spawn` task keeps the tenant's connection but not the scope, so its queries on that connection are refused.
- **The `tenant` context value is a log label only.** Laravel shares one context between every task of a request, so never read the tenant from `laravel::context::get("tenant")`. Use `tenancy::current_key()`, `tenancy::require_key()` or `tenancy::current::<T>()`.

## Database per tenant

`tenancy::run` registers the tenant's connection on first use, copied from the `tenant_template` connection with the database name set to `database_prefix` + key (default `tenant_acme`). The future runs with that connection as its default. `tenancy::central` switches back to the central connection.

Before a new tenant connection is registered, the package connects once and checks that the server reports the tenant's database (`verify_tenant_database`, on by default). A template URL with a `dbname` query parameter is refused, because it would override every tenant's database. `database_prefix` must not be empty in this mode (the app refuses to boot), and a tenant whose database would be the central connection's database is refused.

### Pin framework drivers to the central connection

Inside a tenant scope, every framework driver that uses the *default* connection would follow the tenant. That includes database sessions, cache stores, queues, failed jobs, job batches, feature flags and workflows. Without pinning, sessions and queued jobs would be written into tenant databases. In database-per-tenant mode the application **refuses to boot** until each database-backed driver has an explicit connection. The boot error lists every missing setting, for example `SESSION_CONNECTION`, `DB_CACHE_CONNECTION`, `DB_QUEUE_CONNECTION`, `DB_QUEUE_FAILED_CONNECTION`, `DB_FEATURE_CONNECTION`, `DB_WORKFLOW_CONNECTION`, and `queue.batches.connection` in config.

### Tenant tables on the central connection

**Avoid giving a central table the same name as a tenant table.** In database-per-tenant mode, a query that loses its tenant connection falls back to the central connection. If a table of the same name exists there, the query reads or writes central rows instead of failing. `tenants:doctor` lists every declared tenant table that also exists in the central database, and exits with 1 if any isn't listed in `shared_tables`.

Tenant tables are declared automatically by `tenant_model!` and `belongs_to_tenant!`. Tables reached only through raw SQL go in `TenancyConfig::tenant_tables`.

**The scope check comes first.** Every tenant-scoped helper refuses to run when the scope and the connection disagree (see Essentials). The central-connection rule is a **backstop** for code that doesn't use those helpers, such as plain model queries and raw SQL:

| `central_table_rule` | Refuses a query on the central connection that names a tenant table… | Catches | Doesn't catch |
|---|---|---|---|
| `WhileInTenantScope` (rule A, default) | …while a tenant scope is active. `shared_tables` is ignored: use `tenancy::central` to reach a central table from tenant code | Tenant code whose connection the framework reset, such as a job run inline | Code that lost the scope entirely (streamed bodies, unscoped spawns) |
| `Always` (rule B, opt-in) | …always, except tables in `shared_tables` | Also streamed bodies and tasks spawned without the scope | Central code that legitimately uses a same-named table, unless it's in `shared_tables` |

Choose rule B when your tenant tables don't exist in the central database. The rule watches the central connection **by name**: a separate connection to the same database, on-demand or under another name, isn't watched. It finds tables by lexing the statement, skipping comments and strings: every table of a `FROM` list, after `ONLY` or `LATERAL`, schema-qualified, quoted, written `name*`, and after `JOIN`, `USING`, `INTO`, `UPDATE` and `TRUNCATE`. It errs on the safe side, so a column that follows `FROM` (as in `extract(day from notes)`) counts as a table if it has a tenant table's name.

### `connection_cache_size` bounds idle connections, not open connections

`TenancyConfig::connection_cache_size` (default 100) limits how many **idle** tenant connections stay registered. When the limit is exceeded, the least recently used idle connection is unregistered and its pools close once nothing uses them.

It does **not** limit the total number of open database connections:

- A tenant connection in use by a running scope is never evicted, so under load more than `connection_cache_size` tenant connections can be registered at once.
- Every registered tenant connection has its own pool of up to the template's `max_connections` physical connections.

The worst case is roughly (registered tenant connections) × `max_connections`, plus the central connection's pool. Size `max_connections` on the template, and PostgreSQL's `max_connections`, with that in mind.

### Creating databases and running tenant migrations

- `database::PostgresDatabaseManager` creates, drops and checks tenant databases. `PostgresDatabaseManager::from_config()` **refuses to create or drop any database whose name doesn't start with `database_prefix`**.
- `migrations::TenantMigrations` is a migration set registered explicitly, separate from the application's central migrations. Each migration runs in its own transaction and is recorded in the tenant database's `tenant_migrations` table, and a PostgreSQL advisory lock serialises runs against one tenant.

## Sessions: bind them to the tenant

Laravel's session middleware runs before `InitializeTenancy`, and one session store (or, with the default `cookie` driver, one `APP_KEY`) serves every tenant. **Without binding, a session cookie from tenant A is accepted on tenant B's host**, and in database-per-tenant mode it resolves to the user with the same ID in tenant B.

Add `BindSessionToTenant` to every route group in the `web` group, central routes included. On a session's first request it records the tenant, or central. On a mismatch it invalidates the session and responds `403`. Order matters: placed before `InitializeTenancy` or `EnsureCentral`, it can't tell which tenant the request is for, so it fails every request with a `500` (`NoTenancyDecision`) rather than protect nothing.

```text
web group (StartSession) → InitializeTenancy / EnsureCentral → BindSessionToTenant → auth → handler
```

```rust
route
    .middleware(InitializeTenancy::new(SubdomainResolver::new(), teams))
    .middleware(BindSessionToTenant)
    .group(|route| { /* tenant routes */ });
```

Binding the session doesn't check that the signed-in user belongs to the tenant. In database-per-tenant mode it doesn't need to, because each tenant's users live in its own database: Laravel's guard fingerprints the session with the user's password hash, and checks remember-me cookies against the user's own token, so a user ID from another tenant doesn't match. In single-database mode, add the two layers in [Keep users inside their tenant](#keep-users-inside-their-tenant).

## Tenant models

`tenant_model!(Project)` makes `Project` a tenant model and declares `projects` a tenant table for the central-connection rule. `Project::for_tenant()?` is a query of the current tenant's rows: it errors with `NoTenant` outside a tenant scope, and it's pinned to the tenant's connection, so it can't read the central database even if it runs after the scope ends. Writes inside a tenant scope go to the tenant's database because the scope's default connection is the tenant's.

- **Jobs carry `TenantRef<M>`, not model fields** (see [Queued jobs](#queued-jobs)).
- **Validation:** `unique` and `exists` rules run on the default connection, which is the tenant's inside the scope, so they need no tenant filter.
- **Route model binding** (`Project` or `Bound<Project>` as a handler argument) runs inside `InitializeTenancy`, so on the tenant's connection, and finds only that tenant's rows. (Single-database mode needs `TenantBound<M>` instead.)

## Queued jobs

A job carries its tenant in its own data, as a `JobTenant` field captured when the job is built. `TenantAware` re-enters that tenant in the worker:

```rust
#[derive(laravel::queue::Queueable)]
pub struct SendInvoice { tenant: JobTenant, invoice_id: i64 }

#[job(name = "invoices.send")]
impl SendInvoice {
    fn middleware(&self) -> TenantAware<Teams> {
        TenantAware::new(&self.tenant, Teams)
    }

    async fn handle(self) -> laravel::Result<()> { /* runs as the tenant */ Ok(()) }
}

SendInvoice { tenant: JobTenant::require()?, invoice_id: 7 }.dispatch().await?;
```

> **⚠ Queued mail and notifications can't be made tenant-aware in Laravel Rust 0.1.4. Send them from a `TenantAware` job.** `laravel::mail::queue(..)` and `laravel::notification::to(..).queue(..)` push framework-built delivery jobs (`laravel.mail.deliver.v1`, and one per notification channel). Those jobs carry no `JobTenant` and accept no job middleware, so on the worker they run **with no tenant, on the central connection**, and the package can't change that. The message is rendered when it's queued, so data read while building it comes from the right tenant, but everything at delivery time doesn't: a notification channel whose `send` reads or writes data, delivery failures, retries and anything they log. Instead, dispatch your own job with a `JobTenant` and `TenantAware`, and send inline from its `handle` with `laravel::mail::to(..).send(..)` or `laravel::notification::to(..).send(..)`:
>
> ```rust
> #[job(name = "invoices.mail")]
> impl MailInvoice {
>     fn middleware(&self) -> TenantAware<Teams> { TenantAware::new(&self.tenant, Teams) }
>     async fn handle(self) -> laravel::Result<()> {
>         let invoice = self.invoice.load().await?;                 // as the tenant
>         laravel::mail::to(&invoice.email).send(InvoiceMail::from(&invoice)).await
>     }
> }
> ```
>
> Queued *listeners* are different: they can declare `middleware(event)` returning `TenantAware` (see `tests/suspicions.rs`). See `UPSTREAM_ISSUE.md`, issue 5.

- `JobTenant::require()` errors outside a tenant scope. `JobTenant::current()` records a central job instead, except when the default connection is a tenant's but no tenant is in scope (a `laravel::task::spawn` task inside a tenant scope): then it errors rather than send tenant work to central.
- **`failed` hooks and batch or chain callbacks run outside the tenant.** Laravel doesn't run job middleware around them. Re-enter the tenant explicitly from the stored key, and give callbacks a `JobTenant` field:

  ```rust
  async fn failed(self, _error: &laravel::Error) -> laravel::Result<()> {
      self.tenant.scope(&Teams, async { /* as the tenant */ Ok(()) }).await?
  }
  ```
- A job for a tenant that no longer exists fails without running.
- **Debounced jobs dispatched inside a tenant scope aren't debounced** when the default cache store is a tenant store, as database-per-tenant mode requires. The framework writes the debounce key through the default store at dispatch (the tenant's segment) and checks it on the worker before any job middleware runs (the central segment), so every dispatch runs. Nothing crosses tenants. Dispatch debounced jobs from central code, or deduplicate in the job.
- **Warning: model fields in tenant jobs fail silently in database-per-tenant mode.** The worker reloads a job's model fields *before* any job middleware runs, so on the **central** connection, outside the tenant scope. If the central database happens to have a row with the same key, the job runs with that **wrong row**, with no error. If it doesn't, the job is **deleted** as "missing models", again with no error (unless it sets `fail_when_missing_models`). The package can't detect or prevent either (see `UPSTREAM_ISSUE.md`, issue 2). A test demonstrates the wrong-row case.

  **Use `TenantRef<M>` instead of a model field.** It stores only the key, and the queue treats it as plain JSON, not as a model. `.load().await` reads the row inside the job's tenant scope, and fails with `NoTenant` outside one:

  ```rust
  #[derive(laravel::queue::Queueable)]
  pub struct SendInvoice { tenant: JobTenant, invoice: TenantRef<Invoice> }   // not `invoice: Invoice`

  // dispatch:  SendInvoice { tenant: JobTenant::require()?, invoice: TenantRef::from_key(invoice.id) }
  // handle:    let invoice = self.invoice.load().await?;
  ```

  `Invoice` implements `TenantModel`, with `tenant_model!(Invoice)` or `belongs_to_tenant!(Invoice, tenant_id)`.

## Console commands

Register your finder, with enumeration, and your tenant migrations:

```rust
Application::configure()
    .with_providers(|providers| { providers.add(TenancyServiceProvider); })
    .with_services(|app| {
        app.instance(Tenants::new(Teams));        // Teams implements TenantFinder, including `chunk`
        app.instance(tenant_migrations());        // a TenantMigrations
    })
```

| Command | What it does |
|---|---|
| `tenants:list` | Each tenant's key, connection, database and whether the database exists |
| `tenants:migrate [--tenant=KEY]` | Run pending tenant migrations, one tenant at a time. It continues past failures, prints a summary, and exits with 1 if any tenant failed |
| `tenants:migrate:status [--tenant=KEY]` | Each tenant migration's batch, or `Pending` |
| `tenants:create-database [--tenant=KEY] [--migrate]` | Create missing tenant databases, skipping existing ones, then optionally migrate. Safe to re-run after a partial failure |
| `tenants:drop-database --tenant=KEY --force [--orphan]` | Drop one tenant's database. The finder must know the key; for a prefixed database whose tenant is gone, pass `--orphan` (refused for a known tenant). The central and template connections' databases are never dropped |

`tenants:migrate`, `tenants:migrate:status`, `tenants:create-database` and `tenants:drop-database` **only run in database-per-tenant mode**. In single-database mode they fail with `RequiresDatabaseMode`, which names the mode, rather than run tenant migrations on the shared database. Migrate a single-database application with the framework's own `migrate`.

The commands that walk tenants read them with `TenantFinder::chunk(after, limit)`, `--chunk` at a time (default 100), so they never load every tenant at once. Implement `chunk` as a keyset query such as `WHERE key > $1 ORDER BY key LIMIT $2`.

## Tenant cache, locks and rate limits

Laravel's cache prefix is fixed at configuration time, and its locks, rate limiter and password-reset tokens use plain keys. In database-per-tenant mode, user IDs repeat across tenants, so those keys collide.

**In database-per-tenant mode the default store must keep tenants apart, or the app refuses to boot** (`SharedDefaultCacheStore`). A `tenancy-memory` or `tenancy-redis` store, `discard`, or a failover whose stores all qualify passes. List a driver of your own that returns a `TenantStore` in `tenant_cache_drivers`. Set `allow_shared_default_cache = true` only if nothing tenant-specific uses the default store.

**Make `TenantStore` the default store.** It puts every key, lock name and rate-limit key under `tenant:{key}:` (or `central:` outside a tenant) **inside the store**, so the framework's own features are isolated too: password resets, `laravel::cache::lock`, `laravel::rate_limit` and HTTP `Throttle`. Tests cover all four. Inside a tenant, `flush` is refused.

```rust
.with_config(|config, _env| {
    config.cache.add_store("tenant", StoreConfig::custom(TenantStore::<MemoryStore>::MEMORY_DRIVER));
    config.cache.default = "tenant".into();
})
```

The package registers two drivers:

- **`tenancy-memory`:** `TenantStore` over the in-memory store.
- **`tenancy-redis`** (the `redis` feature): `TenantStore` over the package's own Redis store, on the framework's Redis connections. Every key starts with the store's prefix (the application's cache prefix unless `RedisStoreSettings::prefix` says otherwise), and a central `flush` deletes only keys with that prefix, never the whole Redis database.

```rust
config.cache.add_store("tenant", StoreConfig::custom(cache::REDIS_DRIVER).settings(RedisStoreSettings {
    prefix: "my_app_tenancy:".into(),
    ..RedisStoreSettings::default()
}));
config.cache.default = "tenant".into();
```

To wrap a store of your own, register a driver that returns `TenantStore::new(your_store)` and list it in `tenant_cache_drivers`. **Laravel Rust 0.1.4 doesn't let a package wrap its built-in `database` or `redis` store** (see `UPSTREAM_ISSUE.md`, issue 3), which is why `tenancy-redis` is a store of its own.

**`TenantCache`** is a thin explicit wrapper for any store, including the built-in ones `TenantStore` can't wrap. It prefixes keys, locks and rate-limit keys the same way, but **fails with `NoTenant`** outside a tenant instead of using the central segment:

```rust
let cache = TenantCache::store("redis")?;
cache.put("report", &report, 10.minutes()).await?;
let lock = cache.lock("import", 30.seconds())?;
TenantCache::attempt("exports", Limit::per_minute(5)).await?;
```

## `HeaderResolver` and signed URLs

> **⚠ `HeaderResolver` trusts a header the client chooses.** Anyone can send `X-Tenant: globex`. Use it only behind authentication that checks the caller may act for that tenant (for example `EnsureUserBelongsToTenant`, or an API token scoped to one tenant), never as the only thing standing between a client and a tenant's data.

Laravel's URL signature covers the scheme, host, path and query, so a signed URL is tied to its tenant only when the tenant is in the URL (subdomain, domain or path resolution). With `HeaderResolver`, **a URL signed for one tenant opens the same route for another**. Sign tenant URLs with `signed::signed_route` (or `signed::temporary_signed_route`), which signs the tenant key into a `_tenant` query parameter, and protect the route with `ValidateTenantSignature` after `InitializeTenancy`. It checks the signature itself and returns `403` when `_tenant` is missing or isn't the resolved tenant:

```rust
route.middleware(ValidateTenantSignature).group(|route| {
    route.get("/invoices/{invoice}", invoices::download);
});

let url = signed::signed_route(invoices::download, [("invoice", "42")])?;
```

Don't list `_tenant` in `app.signed_url_ignore`: the middleware refuses to run if you do.

## Custom tenant domains in production

Laravel's `TrustHosts` middleware rejects hosts other than `APP_URL` and its subdomains with `400` outside `local` and `testing`. If you use `DomainResolver` for tenant-owned domains, add them with `middleware.trust_hosts(..)`.

## Single-database mode (experimental)

> **⚠ Experimental in v0.1. For strong isolation, use database-per-tenant mode.** Laravel Rust has no global query scopes, so the package can only check writes it can see, and can't scope reads it doesn't start. **Enforcement arrives with PostgreSQL row-level security in 0.2.** Known limits until then:
>
> - Reads are scoped only where you use `for_tenant()`. `Post::query()`, `find`, relations and eager loads read every tenant's rows.
> - The write guard is best effort, and **not a boundary against raw SQL** (below).
> - A task that loses the tenant scope (for example one started with `laravel::task::spawn`) looks like central code, because no connection identifies the tenant. A job it builds with `JobTenant::current()` is recorded as central.
> - **Never assign a model's key.** The update and delete hooks check the tenant column of the instance in memory, and the framework writes `… WHERE id = $1` with the instance's key. A loaded post with `post.id = input.id` assigned would update or delete whichever row has that key, in any tenant. Load the row you mean to change with `for_tenant()` instead.

```rust
config.section_mut::<TenancyConfig>().mode = Mode::SingleDatabase;  // `tenant_column` defaults to `tenant_id`
```

### Models, reads and writes

```rust
#[model(hooks)]
pub struct Post { pub id: i64, pub tenant_id: String, pub slug: String, pub title: String }

belongs_to_tenant!(Post, tenant_id);
```

**Reads.** `Post::for_tenant()?` is a query of the current tenant's rows, and errors with `NoTenant` outside a tenant scope. Everything else reads **every tenant's** rows: `Post::query()`, `find`, `all`, `first_or_create`, relation methods such as `post.comments()`, and eager loads with `with(..)`. Use `for_tenant()` wherever tenant data is read. For relations, add a tenant condition yourself, or use composite foreign keys `(tenant_id, post_id)` so that a child can't point at another tenant's parent.

**Writes.** In single-database mode, use `TenantUsers` for the session guard (see Sessions). The framework's own provider writes remember tokens with a bare update, which the guard refuses inside a tenant scope.
- **Single-model writes** (create, update, `delete`, `destroy`, `increment`, `update_or_create`) run the model hooks that `belongs_to_tenant!` installs. A create fills `tenant_id`. Creating a row for another tenant, updating or deleting another tenant's row, and changing a row's `tenant_id` are all refused with `WrongTenant` (a 404). Outside a tenant scope, every write is refused.
- **`for_tenant()` filters which rows a query matches. It does not check the values a query writes**, and `truncate` ignores its filter entirely. So in a tenant scope, a query guard works as an **allowlist** on tables registered by `belongs_to_tenant!`. A write is allowed only when the guard can positively recognise it as tenant-checked:
  - a single-model create, update or delete whose hook checked the row. The hook authorises exactly the next statement its task runs, on that table; any other next statement discards the authorisation. If your model has hooks of its own, call the tenant helper (`tenant_creating`, `tenant_updating`, `tenant_deleting`) **last**, so nothing in the hook can fail after it authorises the write
  - a mass update or delete whose `WHERE` clause has the current tenant's predicate as a top-level condition and no top-level `OR`, and that doesn't set the tenant column. `for_tenant()` writes the key into the SQL as a literal so the guard can see it.

  Everything else the query builder can produce on a tenant table is refused inside a tenant scope, including `insert`, `insert_get_id`, `upsert`, `truncate`, updates through a table alias, and writes in a CTE. Central code isn't restricted. Reads aren't restricted either, so scope them with `for_tenant()`.

  > **⚠ The guard is best effort, and it is not a boundary against raw SQL.** It reads the statement's text, without its bound values, with a small lexer (comments are stripped, strings and dollar quotes skipped) and refuses what it can't recognise, including `UPDATE ONLY`, `DELETE FROM ONLY`, `table*` and row assignments such as `SET (a, b) = (…)`. But SQL has more ways to write a statement than the guard can read, so **raw SQL on a tenant table is not safe because the guard let it through**, whether or not it spells out the tenant. Native SQLx queries through `laravel::db::sqlx` bypass the guard entirely. Write tenant data with models and `for_tenant()`. Row-level security in 0.2 replaces the guard.
- **Use the scoped helpers** that `belongs_to_tenant!` adds:

  | Instead of | Use |
  |---|---|
  | `Post::insert(rows)` | `Post::insert_for_tenant([Post::create()..., ...])`: checked creates in one transaction |
  | `Post::upsert(rows, unique_by, updates)` | `Post::upsert_for_tenant([(condition, Post::create()...), ...])`: a scoped `update_or_create` per row, in one transaction |
  | `Post::first_or_create(condition, values)` | `Post::first_or_create_for_tenant(condition, values)?` |
  | `Post::update_or_create(condition, values)` | `Post::update_or_create_for_tenant(condition, values)?` |

**Route model binding.** Laravel's binding (a handler argument of type `Post`, or `Bound<Post>`) finds the row by key alone, so **in single-database mode it returns another tenant's row**. Take `TenantBound<Post>` instead. It responds 404 unless the row belongs to the current tenant:

```rust
async fn show(TenantBound(post): TenantBound<Post>) -> String { post.title }
```

### Keep users inside their tenant

Users of every tenant share one table, so without these layers tenant A's user can sign in on tenant B's host with a password, a remember-me cookie, or an API token.

1. **`TenantUsers`** scopes the session guard's lookups. Implement `TenantUser` on the user model, and wrap the provider:

   ```rust
   impl TenantUser for User {
       fn user_tenant_key(&self) -> Option<&str> { Some(&self.tenant_id) }
   }

   Application::configure().with_auth(|auth, _| {
       auth.session::<TenantUsers<model::Users<User>>>();
   });
   ```

   - A password login (`find_for_login`) searches only the current tenant's users, through `for_tenant()`, by `TenantUser::LOGIN_COLUMN` (default `email`). The same email can exist in two tenants, and each user signs in to their own tenant only.
   - A user ID from the session or a remember-me cookie (`find`) resolves only to a user of the current tenant.
   - Outside a tenant scope (central routes), it finds no one.

2. **`EnsureUserBelongsToTenant::<User>`** runs **after** authentication and checks the signed-in user from **any** guard: session, remember-me, or a request guard behind `Authenticate::via`, such as an API-token guard. On a mismatch it logs the user out (rotating their remember token), invalidates the session, and responds `403`. It does nothing in database-per-tenant mode.

The order:

```text
web group (StartSession) → InitializeTenancy → BindSessionToTenant → Authenticate / Authenticate::via::<G>() → EnsureUserBelongsToTenant → handler
```

`TenantUsers` stops logins and lookups across tenants at the source. `EnsureUserBelongsToTenant` is the backstop, and it's the only layer that covers request guards the package doesn't control.

### Tenant-scoped uniqueness validation

Laravel's `unique` rule checks the whole table. In single-database mode, scope it to the current tenant with `filter`, and back it with a composite unique index:

```rust
use laravel::validation::{DatabaseRules, Rule, Rules};

let tenant = tenancy::require_key()?;
let rules = Rules::new().field(
    "slug",
    (Rule::required(), Rule::unique(Post::slug).filter(Post::tenant_id.eq(tenant))),
);
```

```sql
CREATE UNIQUE INDEX posts_tenant_slug ON posts (tenant_id, slug);
```

- When updating, add `.ignore(post.id)`, or `.ignore_route::<Post>("post")`, as usual.
- `exists` rules need the same `filter`, or a request could reference another tenant's row by ID.

## Testing your application

Enable the `testing` feature in your dev-dependencies for two helpers:

```toml
[dev-dependencies]
laravel-rust-tenancy = { version = "0.1.0-beta.1", features = ["testing"] }
```

- **`testing::as_tenant(&tenant, future)`** runs anything awaitable as a tenant, like `tenancy::run`, and boxes it so large framework futures don't overflow a test's stack.
- **`testing::with_tenant_database(&tenant, body)`** creates the tenant's database, runs your registered `TenantMigrations`, runs `body`, and drops the database afterwards, even if `body` panics. Database-per-tenant mode only. It touches only names with your `database_prefix`, and refuses a database that already exists rather than reuse leftover data.

```rust
#[laravel::test(app = create)]
async fn each_team_keeps_its_projects_apart(_app: Application) {
    let team = TestTeam(format!("test_one_{}", std::process::id()));   // unique per test run

    with_tenant_database(&team, async {
        as_tenant(&team, Project::create().name("Rocket skates")).await.unwrap().unwrap();
        let projects = as_tenant(&team, async { Project::for_tenant()?.get().await }).await.unwrap().unwrap();
        assert_eq!(projects.len(), 1);
    })
    .await
    .unwrap();
}
```

Any type that implements `Tenant` works as a test tenant, so you don't need to build model instances. The example app's [`tests/tenants.rs`](examples/saas/tests/tenants.rs) uses both helpers, including through HTTP.

## Testing this package


```bash
cargo test --all-features
```

Tests that need PostgreSQL read the server from **`TENANCY_TEST_DATABASE_URL` only**, never `DATABASE_URL`. If it's unset, they print `SKIPPED …` and pass locally, and they fail when `CI=true`. The `tenancy-redis` tests work the same way with **`TENANCY_TEST_REDIS_URL`** (use a spare database number, such as `redis://127.0.0.1:6379/15`). They only write keys starting with `tenancy_test_`, and check that the store's `flush` leaves a key outside its prefix alone.

The tests only create, migrate and drop databases named `tenancy_test_*`. Each run first sweeps leftovers with that prefix, and each test drops its databases even when it fails. The test database manager is restricted to the prefix, so it refuses to touch anything else.

### Set up a test role

Use a dedicated, non-superuser role. The tests need only `LOGIN` and `CREATEDB`; needing more would be a package bug. With a local PostgreSQL (for example Laravel Herd's), run this once as an admin:

```sql
CREATE ROLE tenancy_test LOGIN CREATEDB;
```

Then:

```bash
TENANCY_TEST_DATABASE_URL=postgres://tenancy_test@127.0.0.1:5432/postgres cargo test --all-features
```

The example URL assumes local trust authentication. Add a password to the role and the URL if your server needs one.

### Docker

[compose.yaml](compose.yaml) starts PostgreSQL on port 54329:

```bash
docker compose up -d
```

```bash
TENANCY_TEST_DATABASE_URL=postgres://tenancy:tenancy@127.0.0.1:54329/postgres cargo test --all-features
```

CI ([.github/workflows/ci.yml](.github/workflows/ci.yml)) runs the full quality bar against a PostgreSQL service container:

- `fmt --check`
- clippy with `-D warnings`
- tests
- doc tests
- rustdoc with `-D warnings`
- a build check on Rust 1.99

## Contributing

Enable the pre-commit hook once per clone. It runs `cargo fmt --check`, `cargo clippy --all-targets --all-features -- -D warnings` and rustdoc with warnings as errors, as CI does:

```bash
git config core.hooksPath .githooks
```

The tests that need PostgreSQL are described under [Testing this package](#testing-this-package).

## Licence

MIT. See [LICENSE](LICENSE).
