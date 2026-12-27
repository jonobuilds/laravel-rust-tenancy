# Milestone 0 findings

Read against `laravel-rust` 0.1.2 on 1st December 2026, with Rust 1.100.1.

Paths are relative to `~/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/`. `umbrella/` stands for `laravel-rust-0.1.2/src`. Other crates are written as `<crate>/`, meaning `laravel-rust-<crate>-0.1.2/src`.

## Summary

| # | Question | Answer | Effect on the plan |
|---|---|---|---|
| 1 | Provider hooks; registering migrations, commands and middleware aliases | Clean, except that **middleware has no aliases** | Middleware is attached by value |
| 2 | Running a migrator on a named connection with a separate migration set | **Not possible through the public API** | Blocks the tenant-migration part of milestones 3 and 5. A decision is needed |
| 3 | Defining console commands | Clean: clap plus `#[command]` | `tenants:run` cannot call another command in-process. A decision is needed |
| 4 | Sending a test request with a custom `Host` | Clean | None |
| 5 | Whether `using_connection` also moves sessions, the database cache and the database queue | **Yes, unless each has an explicit connection.** This is a data-leak risk | The provider must fail closed at boot |
| 6 | A statement that runs before each query, for row-level security | No per-query SQL hook. There is per-connection `init_sql`, plus a veto-only `before_executing` hook | Deferred to 0.2, with a transaction-scoped `set_config` design (see Decisions). The per-tenant-pool option in section 6 is rejected |

---

## 1. ServiceProvider and registration

- Trait: `umbrella/foundation/provider.rs:66`. Every method has a default.
  - `fn config(&self, config: &mut Config, env: &Env)` at `:71`. It sets section defaults, and the application's config files override them afterwards.
  - `fn register(&self, app: &mut Registrar)` at `:80`. Config is final by this point.
  - `fn boot(&self, app: &Container) -> impl Future<Output = Result<()>> + Send` at `:109`. Returning an error stops the application from booting.
- Registrar accessors (`umbrella/container/registrar.rs`):
  - `app.middleware() -> &mut MiddlewareConfig` at `:335`
  - `app.commands() -> &mut Commands` at `:386`, used as `.add::<C>()` (`console/console/mod.rs:344`)
  - `app.migrations() -> &mut db::Migrations` at `:437`, used as `.add(laravel::db::migrations!("dir"))`. **Migrations added here run with the application's central `migrate`** (doc comment at `:428`). They suit the package's central tables, such as a `tenants` table, but not per-tenant migrations.
- **There are no middleware aliases.** `MiddlewareConfig` (`http/http/middleware/pipeline.rs:687`) only has `append`, `prepend`, `replace`, `remove`, `web` and `api` (`:758`–`:795`). Routes attach middleware by value: `router.middleware(..)` at `http/routing/router.rs:338` and `route.middleware(..)` at `:454`. The framework docs say this is deliberate, so that parameters are checked by the compiler (`pipeline.rs:44`). The usage is therefore `.middleware(InitializeTenancy::new(SubdomainResolver::new(..)))`.
- `router.domain(..)` exists (`http/routing/router.rs:333`, `:436`) and may be enough for `EnsureCentral` route groups.
- Correction to the spec: `Next::run` returns `Response`, not `Result` (`pipeline.rs:114`), so middleware ends with `Ok(next.run(request).await)`. `next.run` awaits the downstream service inline (`call_next`, `pipeline.rs:226`), so wrapping it in `tenancy::run` / `using_connection` scopes the handler as intended.

## 2. Running a migrator for a named connection and a custom directory: blocked

- `Migrator { pub connection: AnyConnection, pub migrations: &Migrations }` with `migrate(&self, starting)` is defined at `database/db/migrations.rs:170`, `:232`.
- **The umbrella does not export it.** `umbrella/db/mod.rs:41` brings in `laravel_database::db::*` only as `pub(crate)`. The public list at `:48`–`:58` includes `Migrations` but not `Migrator` or `migrations::*`.
- I also can't run the migrations without `Migrator`. `Migration`'s fields `name` and `step` are private (`migrations.rs:134`), and `Migrations::by_name` is `#[doc(hidden)]` (`:122`). The only public operation on `Migrations` is `add`.
- The built-in commands build the migrator internally (`umbrella/db/commands.rs:507`). `migrate --database=X` runs the **application's** migration set on X, not a separate tenant set.
- The spec says to depend only on the umbrella, so the internal crates can't be used to get around this.

**Options (decision needed before milestone 3 or 5):**

- **A. Recommended for now:** the package ships its own small tenant migrator. Tenant migrations are listed explicitly, for example `TenantMigrations::new().add("2026_12_01_000001_create_projects", m1::migrate)`, where each migration is `async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()>`. The migrator records them in a `migrations` table inside each tenant database. It only needs public API: `db::connection(name)`, `transaction` and the schema builder. The drawback is that it doesn't scan a directory the way `migrations!` does, unless the package also adds a proc-macro crate.
- **B. In parallel:** open an upstream issue or PR asking `laravel/rust` to export `Migrator`, or to add `Migrations::migrate_on(&AnyConnection)`. Switch to it after a future re-pin.

## 3. Console commands

- `Command: clap::Parser + Send + 'static` with `fn handle(self, console: &mut Console) -> impl Future<Output = Result<u8>> + Send`. It's defined at `console/console/mod.rs:168`, and the umbrella re-exports it at `umbrella/console.rs:67`.
- In practice you derive `clap::Parser` with `#[command(name = "tenants:migrate")]` and put `#[laravel::console::command]` on the `impl` block's `async fn handle(self, ..)` (example at `umbrella/container/registrar.rs:366`–`:384`). Arguments and options are plain clap fields, such as `#[arg(long)] tenant: Option<String>`. A handler can return `()`, `u8`, `Result<()>` or `Result<u8>`, so a non-zero exit code is just returning a `u8` (`mod.rs:261`–`:290`).
- Each command run boots the application and gets a fresh context (`mod.rs:165`).
- **`tenants:run <command>` has no public in-process API.** The framework's way to run another command, `Invoke`, is reached through `pub(crate) use` (`umbrella/console.rs:65`), and `Application::run_command` is `pub(crate)` (`umbrella/foundation/console.rs:105`). The alternatives are:
  - (a) Spawn the app binary (`std::env::current_exe()`) for each tenant. There's no public hook around a command, though, so the child process can't enter tenancy without the app's cooperation.
  - (b) Limit `tenants:run` to commands that implement a package trait such as `TenantCommand`.
  - (c) Defer it to 0.2.

  **Recommendation: (c).** Ship `tenants:list`, `tenants:migrate` and the create and drop commands in v0.1.

## 4. HTTP tests with a custom Host

- `app.get(uri)` returns a `TestRequest`. `TestRequest::header(name, value)` is at `umbrella/testing/request.rs:195`.
- Either pass a full URL such as `app.get("http://acme.example.test/dashboard")`, or send a path with a `Host` header: "When the request has a `Host` header, it goes to that host instead" (`request.rs:38`–`:41`). `Request::host()` reads the effective origin (`http/http/request.rs:453`).
- `TrustHosts` checks nothing in `local` and `testing`, so tests aren't affected (`http/http/middleware/hosts.rs:14`). **In production it trusts only the `APP_URL` host and its subdomains**, which means requests for custom tenant domains get a 400 unless the app calls `middleware.trust_hosts(..)` (`pipeline.rs:748`). The README needs to cover this for `DomainResolver`.

## 5. What `using_connection` covers: risk confirmed

`using_connection` overrides `default_connection_name()` for the task (`database/db.rs:575`, `:634`). Every framework driver that falls back to the default connection therefore follows the tenant connection:

| Subsystem | Fallback | Config to pin it |
|---|---|---|
| Sessions (database driver) | `umbrella/session/database.rs:53` | `SESSION_CONNECTION` / `session.connection` (`core/config/session.rs:37`) |
| Cache (database store) | `umbrella/cache/database.rs:65` | `DB_CACHE_CONNECTION` (`core/config/cache.rs:274`, `:307`) |
| Queue (database driver) | `queue/queue/database.rs:346` | `DB_QUEUE_CONNECTION` (`core/config/queue.rs:23`) |
| Job batches | `queue/queue/batch.rs:210` | queue config |
| Feature flags (database store) | `core/config/features.rs:17` | `DB_FEATURE_CONNECTION` |
| Workflows (database store) | `core/config/workflow.rs:215` | `DB_WORKFLOW_CONNECTION` |

These connections are `None` by default, which means "use the default connection". Without a fix, a tenant request in database-per-tenant mode writes its session row and dispatched jobs to the **tenant** database, and the worker on the central connection never sees those jobs.

**Plan:** in `boot`, while in `Database` mode, the provider checks each enabled database-backed driver. If one has no explicit connection, the provider either fails to boot with a clear error, or (an option) pins it to `central_connection` in `config`. Failing closed matches the spec's goal. I'll add a test for each subsystem in milestone 3.

## 6. A statement before each query, for row-level security

- **`Builder` has no per-query SQL hook.**
- `DatabaseManager::before_executing(Fn(&QueryInfo) -> Result<()>)` (`database/db/diagnostics.rs:233`) runs before every query, but it's synchronous and can only **inspect or veto**. It can't run SQL. `QueryInfo.connection` gives the connection name (`diagnostics.rs:28`–`:30`). This is still useful as an extra fail-closed guard. For example, it can reject a query on a `tenant_*` connection when the context's tenant doesn't match. I plan to use it from milestone 3.
- `ConnectionConfig::init_sql` / `.initialize(sql)` runs trusted SQL on **every new physical connection** (`core/config/database.rs:189`, `:327`; applied in `database/db/pools.rs:561`).
- **Rejected on 1st December 2026, kept for the record:** in single-database plus RLS mode, register one connection per tenant, cloned from the central config, with `.initialize(format!("SET app.tenant_id = '{key}'"))`. Wrap the SQL in `sqlx::AssertSqlSafe`, which is safe because keys are validated against `[A-Za-z0-9_-]{1,64}`. Then reuse the same `using_connection` and LRU machinery as database-per-tenant mode. Each tenant has its own pool, so a connection can't carry another tenant's setting.
- Caveats:
  - Every tenant gets its own pool, which the LRU size bounds.
  - Postgres table owners bypass RLS unless the table uses `FORCE ROW LEVEL SECURITY`, so the migration helpers must emit that.
  - The setting is lost behind a transaction-mode PgBouncer.

  RLS is deferred to 0.2 with a different design. See Decisions.

## Decisions (1st December 2026)

1. **Tenant migrations: option A, on condition.** First check whether the built-in `migrate` command accepts a connection or path flag. If it does, report back before building anything. See "Built-in migrate flags" below for the result. It accepts a connection flag. After seeing that, Jonathan confirmed the package migrator anyway, scheduled for milestone 3 with tenant migrations registered explicitly. The agreed design:
   - Migrations use the same function signature as framework migrations.
   - Migrations run forward only, and there's also a status command.
   - Each migration runs in its own transaction.
   - Each tenant database has its own `tenant_migrations` table.
   - A Postgres advisory lock is taken for each tenant while its migrations run.
   - An upstream issue asks for `Migrator` to be exported.
2. **`tenants:run` is deferred to 0.2.**
3. **Boot check: agreed.** It's enforced only in database-per-tenant mode, and it lists every missing connection setting in a single error.
4. **RLS moves to 0.2, and connection-per-tenant RLS will not be built.** The intended design is a transaction-scoped helper that runs `SELECT set_config('app.tenant_id', $1, true)` with the tenant key as a **bound parameter**, as the first statement of each tenant transaction. The third argument, `is_local = true`, scopes the setting to that transaction, so it can't leak to the next user of the pooled connection. That makes it safe behind a transaction-mode PgBouncer, and it needs no per-tenant pools. Open questions for 0.2: how to make sure every tenant query runs inside such a transaction (with a `before_executing` guard?), and the `FORCE ROW LEVEL SECURITY` migration helper.

## Built-in migrate flags (checked for decision 1)

- `migrate` and `migrate:fresh` share `MigrateOptions` (`umbrella/db/commands.rs:186`):
  - `--database <CONNECTION>` at `:188`
  - `--force`
  - `--schema-path <PATH>` at `:238`. This is a **schema dump (SQL) file** to load into a new database, not a migrations directory.
  - `--schema-only`
  - `--seed`
- `migrate:status` has `--database <CONNECTION>` (`commands.rs:282`).
- `--database` builds the migrator on that connection and runs the command inside `using_connection(name, ..)` (`commands.rs:507`, `:522`–`:531`). It always runs the **single application `Migrations` set** injected from the container (`:148`). Nothing selects a different migration set or directory.
- So the built-in command could run the application's own migrations against a tenant connection. It can't run a separate tenant set. Two practical limits also apply:
  - A tenant connection only exists after `add_connection` at runtime. A plain `migrate` process wouldn't have it unless the package registers tenant connections in `boot`.
  - Running `migrate` from inside `tenants:migrate` has no public in-process API (finding 3), so it would need one process per tenant.

## Milestone 1 findings

- **The Laravel context is shared, not copied, by `laravel::task::spawn`** (`core/task.rs:186`–`:212`; `Context::scope`, `core/context/mod.rs:254`). Context values are therefore per request, not per task. If two concurrent tasks in one request each call `context::add("tenant", ..)`, the last write wins.
- So the authoritative tenant scope is a `tokio::task_local!` owned by the package (`src/tenancy.rs`). `tenancy::run` and `central` mirror the key into context value `tenant` only for log lines and job payloads, and restore it on drop. `current_key`, `require_key` and `current` never read the context. A test covers this (`the_context_value_alone_does_not_set_a_tenant`).
- `laravel::task::spawn` does **not** carry the package's scope, though it does carry `using_connection`. `tenancy::spawn` carries both. Tests cover both cases.
- **Decided for milestone 4:** `TenantAware` captures the key from the package task-local at dispatch and serialises it in the job's own data. The worker re-enters the scope from that field and never reads the context payload. A test covers one request dispatching jobs for two tenants concurrently.

## Milestone 2 findings

- An `Application::configure()` with no env is **not** in the `testing` environment, so `TrustHosts` rejects every host with 400. HTTP tests use `.replace_env(Env::from_iter([("APP_ENV", "testing")]))` to get a hermetic env.
- The `web` route group needs `APP_KEY`, because of sessions and cookies. The tests register routes with `Routing::routes` (no group), which needs no key. The example app in milestone 7 must document `key:generate`.
- Unresolved requests return `TenancyError::TenantNotFound` (404). Invalid keys from resolvers are treated as unresolved (404), never as 500.
- A missing `TenancyServiceProvider` fails closed with `TenancyError::NotConfigured` (500), instead of panicking in `Config::section`.
- `EnsureCentral` with no central domains configured fails closed with 500 (`NoCentralDomains`). It also runs the stack inside `tenancy::central`.
- `PathResolver` leaves the segment in the path, so routes are declared as `/{tenant}/...`.

## Milestone 3 findings

- **Eviction uses `remove_connection`, not `purge`.** `purge` swaps in new pools but keeps the name registered (`database/db.rs:718`). `remove_connection` (`:732`) unregisters it, and existing handles and transactions keep working until they finish. A scope that is still running holds a lease, so its connection is never evicted. `connection_cache_size` therefore bounds idle connections only (see README).
- `DatabaseManager::connect(config)` (`database/db.rs:689`) creates an unregistered, on-demand connection. The test sweep uses one for its admin queries.
- `AnyConnection::outside_transaction()` (`database/db/neutral.rs:175`) keeps the migrator and database manager from joining a transaction the caller has open on the same name. A transaction open on a name is joined by every query on that name in the task.
- **Advisory lock:** since 0.3.0-beta.1 (`laravel-rust` 0.3 has no `sqlx`), the lock is taken on a dedicated session: a connection of one, from a private `DatabaseManager` (`src/session.rs`), used for nothing else and closed when the lock is released, so the lock can't outlive its holder in a shared pool. (Before, it was a pool connection `detach()`ed from sqlx's pool.) Advisory locks are scoped to their database, so one constant key gives one lock per tenant.
- `CREATE DATABASE` and `DROP DATABASE` run with `.unprepared()` (the simple query protocol). Drops use `WITH (FORCE)`, which ends the tenant pools' open sessions.
- **No superuser needed.** All 8 database tests pass as a role with only `LOGIN CREATEDB` (`tenancy_test`, created on Herd's PostgreSQL 18.6 on 1st December 2026). `DROP DATABASE … WITH (FORCE)` works for the owner because the sessions it ends belong to the same role.
- Test connections use a 5-second acquire timeout. The default 30 seconds made the unreachable-URL test wait that long.
- **Verified after the first runs:** Herd's 25 pre-existing databases were unchanged, and no `tenancy_test_*` databases were left behind.

## Milestone 4 findings

- **Job middleware wraps `handle` inline.** `MiddlewareGroup::run` (`queue/queue/middleware.rs:100`) builds the `handle` future first and passes it down as `Next`. A middleware that awaits `next.run()` inside `tenancy::run` therefore polls the job body inside the tenant scope and `using_connection`. `Next::run` uses `errors::panic::catch` (`core/errors/panic.rs:104`), which doesn't spawn.
- The `#[job]` macro accepts a `middleware(&self)` method that returns any `Middleware` (`queue/queue.rs`, job macro docs). The method reads the job's own data, so `TenantAware::new(&self.tenant, finder)` sees the dispatch-time key.
- **The tenant travels as a `JobTenant` field in the job's data.** It serialises as the key, or `null`, and a stored key that fails `TenantKey` validation fails deserialisation. `JobTenant::current`/`require` read the package's task-local. The context payload is never consulted.
- A missing tenant fails the job for good with `attempt.fail(TenantNotFound)` (`queue/queue/attempt.rs:132`), with no retries.
- **Limitation, documented in `src/jobs.rs`:** a job's model fields are reloaded (`Queueable::__restore`, `queue/queue/queueable.rs`) before its middleware runs, so outside the tenant scope. In database-per-tenant mode, tenant jobs should carry model keys rather than models.
- **The test proves the hazard is real:** in `one_request_dispatching_for_two_tenants_runs_each_job_as_its_own_tenant`, the shared context's `tenant` label named the other tenant for some dispatches (the test asserts this happened), yet all 10 jobs ran as their own tenant on their own database.
- Job tests keep the queue tables in a per-test `tenancy_test_q_*` database and use a per-test queue name, so the central `postgres` database is never written to. `queue:work database --queue=<q> --stop-when-empty --sleep=0` runs a real worker in tests.

## Milestone 5 findings

### Guarding model fields in tenant jobs: no workable guard

- **(a) The job macro can't skip model reloading.** `#[derive(Queueable)]` decides per field, by type, whether to store a model key or a JSON value. It uses autoref specialization on `Field<T>`, and the only field attributes are serde's `default`, `rename` and `alias` (`queue-macros/src/queueable.rs`). `#[job]` has no option either.
- **(b) `TenantAware` can't detect model fields robustly.** The worker restores the job, models included, at `queue/queue/job.rs:376`, *before* it calls `job.middleware()` at `:379`. Middleware gets `&Attempt`, which doesn't expose the payload. The only signal is to call the `#[doc(hidden)]` `Queueable::__store` and inspect `ModelRows`'s `Debug` output, whose fields are private. That isn't an API and could change in any patch release. It also can't catch the second failure mode: a missing central row makes the worker delete the job as `MissingModels` (`worker.rs:259`) before any middleware runs.
- Outcome: drafted upstream issue 2 in `UPSTREAM_ISSUE.md`, which is not posted. The README, the `jobs` module docs and SPEC.md now say plainly that the failure is silent: either a wrong central row, or a silent delete.

### Eviction closes pools

- The test `an_evicted_tenant_connection_closes_its_sessions` checks `pg_stat_activity` for the evicted tenant's database. Before eviction it sees the idle pool's sessions, which proves the check works; after eviction, zero. It passed with `remove_connection` alone, because the pool closed once its last handle dropped. Eviction now also calls `manager.disconnect` first, so the pool closes even when application code still holds a handle to that connection. Evicted connections are idle, so nothing checked out is interrupted.

### Enumeration and commands

- `TenantFinder::chunk(after, limit)` is keyset pagination: the next `limit` tenants after `after`, in key order. Its default returns `TenancyError::NotEnumerable`. `Tenants::chunk` checks that each chunk is strictly ascending after the cursor and fails with `ChunkOutOfOrder` rather than loop. `FindWith::chunk_with` adds it to closure finders.
- `Tenants` erases the tenant type for commands. Each `TenantEntry` runs work with the application's own tenant value, so `tenancy::current::<AppTenant>()` works inside commands.
- Commands resolve `Tenants` (always) and `TenantMigrations` (only when they migrate) from the container. The application registers both with `with_services`.
- `console.success` and `console.info` write to **stderr**, and `console.line` and `console.table` write to stdout.
- `tenants:create-database --migrate` is idempotent: a database that exists is skipped, and migrations that ran are skipped. The test runs it four times. The first run creates the database, applies two migrations, then fails. The second run before the fix changes nothing. After the fix, the third run keeps the database and applies only the rest. The fourth run has nothing to do.
- `tenants:drop-database` needs `--tenant` and `--force`. Before dropping, it closes this process's pool for the tenant.

## Milestone 6 findings

- **Models:** the attribute is `#[model]`, not `#[derive(Model)]` as the original spec said. The generated `query()`, `find()` and so on are inherent methods that call the `#[doc(hidden)]` `laravel::model::__query` (`model-macros/src/model.rs:653`). To stay on public API, `TenantModel::unscoped()` is supplied by the application, through `tenant_model!` or `belongs_to_tenant!`.
- **Write guard:** `Hooks` (`database/model/lifecycle.rs:59`) has `creating(&mut Draft)`, `updating(&mut self, &Changes)` and `deleting(&self)`, and an `Err` stops the write. Hooks don't run for query-level writes (`query().delete()`, `insert`, `upsert`), which is documented. An update whose values already match the instance writes nothing and runs no hook; a test confirms the row is untouched.
- **Route model binding:** `#[model]` implements `RouteModel` and `FromRequestParts`, which find by route key with the unscoped query (`model/route.rs`, `__find_by_route_key`). A test shows tenant B reading tenant A's post through it. `TenantBound<M>` puts the tenant in the lookup itself (`src/binding.rs`), so another tenant's row is never read. Before 0.4.0-beta.2 it wrapped `Bound<M>` and compared `row_tenant()` afterwards, which returned 404 for a tenant's own row when another tenant's row with the same key came first.
- **Unique rule:** `Rule::unique(col)` / `unique_in(..)` have `.filter(condition)` (`laravel/validation/database.rs`), which is enough to scope them to a tenant. This is documented, not wrapped.
- **Cache:** `Repository::lock(name, ttl)` and `laravel::rate_limit::{attempt, check, hit, clear}` use names and keys as given (`cache/rate_limit.rs:248` hashes the key, with no tenant), so `TenantCache` wraps both. `Throttle` keys are `throttle…|user:{id}` or `|ip:{ip}` (`http/middleware/throttle.rs:183`), which isn't tenant-aware; this is documented, not wrapped.
- **`TenantRef<M>`** is `#[serde(transparent)]` over `M::Key`. The `Queueable` derive picks `SerdeField` for it, because it isn't a `Model`. The test checks the stored payload holds `"invoice":1`.
- **Stack overflow in tests:** the framework's query futures are tens of kilobytes in debug builds (clippy `large_futures` reported up to 49 KB). Nesting them inside the test helpers overflowed the 2 MB test-thread stack. The helpers now `Box::pin` test bodies. This doesn't affect applications, whose handler futures are boxed by axum and run on runtime threads, but it's worth knowing when composing deep async helpers.
- **Database check after milestone 6:** the original databases are unchanged, and no `tenancy_test_*` databases remain. Two new databases appeared, owned by another role. The tests can only create databases as `tenancy_test`, and only `tenancy_test_*` names, so these came from outside this package; no database is owned by `tenancy_test`.

## Review follow-up (1st December 2026)

### Deferred findings

- **F9 (low), fixed after REVIEW-2: `tenants:drop-database` dropped any prefixed database, tenant or not.** Now the finder must know the key, or `--orphan` must be passed (and is refused for a known tenant), and the central and template connections' databases are never dropped. The original note follows. It doesn't ask the finder whether the key is a tenant, so an operator typo, or a non-tenant database that has the prefix (for example a template named `tenant_template`), can be dropped. Planned fix: require the finder to know the key, or an explicit `--orphan` flag, and refuse names equal to the template's or central connection's database. Test: `f9_drop_database_refuses_a_key_that_is_not_a_tenant`, un-ignored.
- **F11 (low), fixed by REVIEW-2 item 3: `tenancy::spawn` tasks didn't hold a connection lease.** A detached task that outlives its `tenancy::run` can have its tenant connection evicted, after which its queries fail with "connection isn't defined". It fails closed. Planned fix: carry a `Lease` clone into the spawned task. Test: `f11_a_spawned_task_keeps_its_tenant_connection_after_the_scope_ends` (ignored).
- **F12 (low): relations and eager loads aren't tenant-scoped.** Deferred to row-level security in 0.2, with composite foreign keys documented meanwhile.

### Framework details relied on

- **User provider:** `UserProvider` is public, and its own docs suggest scoping `find_for_login` by tenant. `TenantUsers<P>` forwards the `#[doc(hidden)]` `__resolve` and `__id_column` to the inner provider, because `model::Users` builds itself rather than coming from the container (`laravel-rust-http/src/auth/mod.rs:431`, `:779`). These hidden methods may change between releases; check them on each re-pin.
- **`EnsureUserBelongsToTenant`** reads the user with the public `Request::user`, which covers the session guard and `Authenticate::via` request guards. To log out it consumes the rejected request (`Request::into_http`) and uses the public `Auth` extractor, because `Request::parts` is crate-private.
- **Cache stores:** `Drivers::extend` takes any `Store`, but only `MemoryStore` and `DiscardStore` are public, and `Repository::compare_and_swap` is crate-private. So `TenantStore` wraps raw stores, not the built-in database and redis stores (upstream issue 3).
- **Queue:** `#[derive(Queueable)]` decodes a missing field as `null` (`queueable.rs:448-453`), so `JobTenant` stores central jobs as `{"central":true}` and rejects `null`.
- **Write guard:** `before_executing` sees SQL but not bound values (only `bind_visible` values are shown). Model `create` is `insert … returning *`, bulk `insert` has no `returning`, and `upsert` uses `on conflict`.
- **Pre-commit hook:** git may run hooks without the login shell's PATH, so `.githooks/pre-commit` loads `~/.cargo/env` itself.

## Second review follow-up

- **Known limit, single-database mode (F13):** a task that loses the tenant scope can't be detected, because no connection identifies the tenant there. A per-tenant alias connection was considered and **not built** (it needs a pool per active tenant). Row-level security in 0.2 resolves it.
- **Central-connection rule:** `before_executing` gives `QueryInfo.connection` and the SQL, but not bound values, and not whether the default or a named connection was used. So the rule matches the central connection by name. A second name, or an on-demand connection to the same database, isn't watched.

- **Single-database allowlist:** `for_tenant()` puts the key in the SQL as a literal through the `#[doc(hidden)]` `laravel::db::Raw::__verbatim`, because the builder binds every condition value invisibly. The key is validated, so it can't escape the literal. Recheck this on every re-pin, along with `__resolve` and `__id_column`. If the table or column isn't a plain lower-case identifier, `for_tenant()` binds the key instead, and mass writes on that table are refused.
- The framework's `model::Users::update_remember_token` writes with a bare update, which the allowlist refuses inside a tenant scope. In single-database mode, applications must use `TenantUsers`, which vouches for those writes.

## Third review follow-up

- **Known limit, single-database mode (R3-2):** the `updating` and `deleting` hooks check the tenant column of the instance in memory, while the framework's statement is `WHERE id = $1` with the instance's key, bound (invisible to the guard). An instance whose key was reassigned updates or deletes another tenant's row. The package can't add a predicate to the framework's statement or see the bound key. Documented in the README; closed by row-level security in 0.2. Tests: the two `r3_2_*` tests in `tests/review3.rs`, ignored.

## Hidden and undocumented framework APIs relied on

Checked against `laravel-rust` 0.1.2 on 1st December 2026, and again against 0.1.3, 0.1.4, 0.1.5, 0.1.6, 0.2.0, 0.3.0, 0.4.0, 0.5.0 and 0.7.0 after each re-pin (0.7.0 on 27th December 2026: every item is still there, with the same status, and the last two rows are new; the framework line numbers below are 0.7.0's). The framework lines are unchanged through 0.2.0 (`expr.rs`, `lib.rs` and `auth/mod.rs` are identical in 0.2.0, at the same lines, and `UserProvider` is identical). The package lines were rechecked on 4th December 2026 for 0.2.0. Recheck every item on each re-pin; a hidden item can change or disappear in a patch release. Paths on the framework side are relative to each crate in `~/.cargo/registry/src/index.crates.io-*/`.

| API | Status | Framework | Used in the package | Why |
|---|---|---|---|---|
| `laravel::db::Raw::__verbatim(SqlStr)` | `#[doc(hidden)]` | `laravel-rust-database-0.7.0/src/db/builder/expr.rs:1701` | `src/models.rs:628` (`literal_predicate`, called by `scoped_predicate` for `for_tenant()`); `src/resolvers.rs:499` (`__byte_ordered`, which the finder `tenant_finder!` generates calls to) | The only way to put runtime SQL text into a builder condition. The single-database guard can't see bound values, so `for_tenant()` writes the tenant key as a literal; the key is re-validated as a `TenantKey` immediately before. The finder macro's `chunk` orders and compares keys by their bytes (`COLLATE "C"`, `CAST(… AS BINARY)`), which the builder has no method for; the column is an identifier from the macro, not runtime input (R4-14) |
| `UserProvider::__id_column()` | `#[doc(hidden)]` trait method with a default | `laravel-rust-http-0.7.0/src/auth/mod.rs:544` | `src/auth.rs:218` (`TenantUsers<P>` forwards it) | `model::Users` overrides it to return the model's key column. Without forwarding, `TenantUsers<model::Users>` would report `id` |
| `UserProvider::__resolve(Container)` | `#[doc(hidden)]` trait method with a default | `laravel-rust-http-0.7.0/src/auth/mod.rs:551` | `src/auth.rs:224` (`TenantUsers<P>` forwards it) | `model::Users` builds itself rather than coming from the container. Without forwarding, resolving `TenantUsers<model::Users>` fails |
| `laravel::axum` (re-export of the `axum` crate) | Public, but the re-export has no documentation | `laravel-rust-0.7.0/src/lib.rs:135` | `src/binding.rs:31-33` (`TenantBound<M>` implements `FromRequestParts`, and gives the framework a `Request` made from its parts), `src/auth.rs:34` (the `Auth` extractor, to log a mismatched user out), `src/impersonation.rs:58` and `src/handoff.rs:64` (the `Auth` extractor, to sign the user in) | The framework's route-model binding and `Auth` extractor are `axum` extractors; there's no framework-level trait to implement instead |
| `laravel::model::{__RouteBinding, __RouteScope, __Side}` | `#[doc(hidden)]`, collected with `inventory` | `laravel-rust-0.7.0/src/model/route.rs:38` (`__RouteScope`), `:70` (`__RouteBinding`), `:89` (read when a nested route is bound), `:143` (`scope`, the rules for choosing a relationship) | `src/binding.rs` (`__tenant_binding`, which `belongs_to_tenant!` submits for `TenantBound<M>`; `__tenant_scope`, a relationship from every tenant model to the marker type `CurrentTenant`; `relationship`, a copy of the framework's private `scope`; `plain_children`, which reads the framework's own bindings to refuse a plain child of a tenant model) | The framework recognises a bound parent by its extractor's `TypeId`: `M`, `Bound<M>` and `Result`s of them. Without a binding of its own, a `TenantBound<Parent>` was missed, and a `{child:key}` below it was looked up in every parent (0.4.0-beta.2). There is no public way to register an extractor. The scope puts the tenant's condition in the framework's own lookup, which has no public way to add one |
| `laravel::routing::{RouteModel::__find_in_route, __Parameter}` | `#[doc(hidden)]` trait method and type; `RouteModel` is public | `laravel-rust-http-0.7.0/src/routing/model.rs:66` (`__find_in_route`), `:99` (`__Parameter`) | `src/binding.rs` (`Located`, a `RouteModel` that returns the parameter and its parents instead of a row; `Located::find`, which calls the model's own `__find_in_route` with the tenant added to the parents; `Place`, the same for any of the route's parameters) | `TenantBound` must find the row by the route's own key, inside its parents and the tenant, in one query. `Bound<M>` finds the first row with that key in any tenant, so a tenant's own row was a `404` when another tenant's came first (0.4.0-beta.2) |
| `laravel_workflow::workflow::Factories` and the crate itself | `Factories` is `#[doc(hidden)]`; `ErasedStore`, `Manager`, `Drivers` and `DriversInternals::register` are public in `laravel-rust-workflow` but not re-exported by `laravel` | `laravel-rust-workflow-0.7.0/src/workflow.rs:37-39` (`Factories`, `Drivers`, `DriversInternals`, `ErasedStore`), `:524` and `:568` (`Manager`, `Manager::store`) | `src/workflows.rs:170-171`, `:882-889`, `:1202` (the `tenancy` store builds the framework's `database` or `memory` store through `Manager` and wraps the `Arc<dyn ErasedStore>`). 0.3 made `now()` private: a cancellation is timestamped with `laravel::now()` in a context, else the system clock | The framework's `DatabaseStore` and `MemoryStore` can't be constructed through `laravel`, and the wrapper must call the store it wraps. The package depends on `laravel-rust-workflow` directly, pinned to the same version as `laravel-rust`; the re-pin scripts move both pins together |
| `laravel_workflow::console::Invoker` and `laravel_workflow::context::Internals::request` (with `RequestState::path`) | `#[doc(hidden)]` re-exports of `laravel_console::console` and `laravel_core::*` in `laravel-rust-workflow`; `Invoker` and `Internals` are public in their own crates, not re-exported by `laravel` | `laravel-rust-workflow-0.7.0/src/lib.rs:11-14`; `laravel-rust-console-0.7.0/src/console/mod.rs:709` (`Invoker`), set for every command at `laravel-rust-0.7.0/src/foundation/console.rs:131`; `laravel-rust-core-0.7.0/src/context/mod.rs:768` (`Internals::request`), `:351` (`RequestState::path`) | `src/workflows.rs:460-475` (`in_command`, `framework_route_without_scope`); `src/login.rs` (`RequestLogin::current`, to answer `LoginOrigin::Unknown` outside a request) | The store refuses a workflow call with no scope (R9-1). The framework's `workflow:*` commands can't carry one, so a lookup inside a console command (its context holds a set `Invoker`) is central. A request to the framework's `/_workflow/resume`, which has no scope, is answered "no run waits" rather than an error, so old links answer `404`, not `500`. Neither has a public equivalent |
| `laravel_workflow::context::Internals::local` | `#[doc(hidden)]` re-export of `laravel_core::*` in `laravel-rust-workflow`; `Internals` is public in `laravel-rust-core`, not re-exported by `laravel` | `laravel-rust-workflow-0.7.0/src/lib.rs:14`; `laravel-rust-core-0.7.0/src/context/mod.rs:775` (`Internals::local`, a `T` per context, shared by its clones), `:965` | `src/tenancy.rs` (`Mirror::set`); `src/login.rs` (`RequestLogin::current`) | In `src/login.rs`, the request's session and whether a handoff signed its user in, for `auth::login_origin()`, which must be synchronous. In `src/tenancy.rs`, the context's running tenant scopes, which decide its `tenant` log label so overlapping scopes leave no stale value (0.2.0-beta.7). It must be synchronous: `laravel::once` does the same but is async, and awaiting it in every scope grew nested scopes' futures past a 2 MiB stack in a debug build (`tests/review.rs`, `sound_run_inside_central_inside_run_switches_and_restores_connections`). If `local` goes, fall back to `once`, boxed, and measure that test's stack again |
| `laravel_workflow::context::Internals::{with_locale, locale, set_locale}` | `#[doc(hidden)]` re-export, as above | `laravel-rust-core-0.7.0/src/context/mod.rs:822` (`with_locale`), `:829` (`locale`), `:836` (`set_locale`) | `src/tenancy.rs` (`in_own_language`, `CarryLanguage`) | A tenant scope's own language: a copy of the context that differs only in where `lang::set_locale` writes. The public functions change the shared context. If `with_locale` goes, save the language before the scope and restore it after, which can't keep tenants running at once apart |
| `laravel_workflow::context::Internals::sync_scope` | `#[doc(hidden)]` re-export, as above | `laravel-rust-core-0.7.0/src/context/mod.rs:869` | `src/tenancy/handover.rs` (`Handover::enter_sync`, and its `Drop`) | `on_abort` is called while a stream is dropped, where nothing can be awaited, and `Context::scope` is async |
| `laravel_workflow::context::Internals::part` with `laravel::routing::RouteTable`, and the type names of the framework's `StatefulApi` middleware and `not_found` handler | `part` is a `#[doc(hidden)]` re-export, as above. `RouteTable` is public. The other two are private, so they're found by name | `laravel-rust-core-0.7.0/src/context/mod.rs:904`; `laravel-rust-http-0.7.0/src/routing/table.rs:182` (`RouteTable`), `:792` (`not_found`); `laravel-rust-http-0.7.0/src/auth/middleware.rs:46` (`StatefulApi`) | `src/provider.rs` (`check_stateful_api`) | Refuses to boot while a route with `stateful_api()` doesn't bind its session. `Application::routes` needs the application, which a provider doesn't have. Were a name to change, the check would find nothing: `an_api_that_doesnt_bind_its_sessions_is_refused_at_boot` in `tests/api_auth.rs` would fail |
| The names `remember_web` (the remember-me cookie) and `url.intended` (the session key of `Redirect::intended`) | Private constants | `laravel-rust-http-0.7.0/src/auth/guard.rs:48`; `laravel-rust-http-0.7.0/src/auth/mod.rs:205` | `src/middleware.rs` (`REMEMBER_COOKIE`); `src/handoff.rs` (`INTENDED`) | `BindSessionToTenant` drops the cookie from a request without a session, and a handoff that asks for a two-factor code keeps its path for after it. `tests/api_auth.rs` and `tests/two_factor.rs` fail if either changes |

Checked and found **public and documented**, so not listed: `DatabaseManager::{before_executing, connection_names, add_connection, remove_connection, disconnect, configuration, connect, default_connection_name, using_connection}`, `QueryInfo`, `laravel::db::{Connection, Transaction, DatabaseError, is_unique_violation}` and `laravel::config::database::{ConnectionConfig, Source, PostgresOptions, SslMode}` (0.3; `laravel::db::sqlx` is gone), `Context::{current, scope}`, `task::spawn`, `Drivers::extend`, `StoreDefinition::{name, settings}`, `RedisManager::connection`, `laravel::redis::client`, `Request::{host, has_valid_signature, into_http}`, `Model::META`, `RouteHandler`, `RouteParam::to_route_param`, and `url::{signed_route, temporary_signed_route}`.

**Tripwire:** `tests/tripwire.rs` reads `UserProvider` from the framework source this crate builds against (found with `cargo metadata`) and compares its items with a reviewed snapshot. It fails, with instructions to review `TenantUsers`, when the framework adds, removes or renames an item, which catches a new defaulted method that `TenantUsers` would otherwise silently not forward. It also compares `scope` in the framework's `model/route.rs` with its copy, `relationship` in `src/binding.rs`, and fails when the framework changes its rules for choosing a nested route's relationship.

Not used, deliberately: `Request::validate_signature` (hidden; `ValidateTenantSignature` uses the public `has_valid_signature`), `laravel::url::__private` and `RouteParams::into_params` (hidden; the signed-URL helpers take named pairs instead), and `sign_path` (not exported).

Test-only: the tests use the documented `laravel::queue::tables!` (`laravel-rust-0.1.4/src/queue.rs:117`) and nothing hidden.

Undocumented framework *behaviour* the package relies on (rather than APIs) is listed under "Framework details relied on" above, and in the second-review notes.

## Workflows (0.2.0-beta.6)

The tenant-aware workflow store (`src/workflows.rs`) relies on these framework details, all in `laravel-rust-workflow` 0.2.0 unless named. Recheck each on every re-pin; `tests/workflows.rs` fails if most of them change.

- **The `Store` trait's methods** (create, claim, record, wait, stop_waiting, resume, waiting, set_attributes, renew, release, find, entries, list, cancel, retry, overdue, prune). The store forwards every one; a new method with a default would bypass the segments. Compare the trait on each re-pin.
- **`Claim::Held`** makes `Advance` schedule a new advance 10 seconds later (`advance.rs:422-430`), after looking the run up with `store.find` on the worker, with no scope. The maintenance hold answers `Held`, and the store remembers each run it held so that one lookup is let through (`held`). Without it the lookup fails, and the queue retries the failed job instead (`a_tenant_in_maintenance_has_its_runs_held` checks for a clean reschedule).
- **A queued job runs in a fresh `Context`**, without the `Invoker` the command that works the queue holds, so a workflow step isn't a "console command" to the store. A job on the `sync` queue runs in its dispatcher's context, so inside a command its lookups are central (Known limits).
- **`NewRun.context` is saved in the run's row, in the same insert as the run** (`store/database.rs:332`), and `RunRecord.context` is read back with it; attributes are written in a statement of their own afterwards. The store keeps each run's segment there, as the hidden context value `tenancy.segment` (R9-3). `Advance` restores the context's hidden values into the step's context, so the value is visible there, harmlessly. A finished run with `purge` has its context replaced (`store/database.rs:302-305`), so the store falls back to the attribute.
- **`workflow_attributes` holds names and values of up to 255 characters**, and its primary key `(run_id, name)` compares by the table's collation (case-insensitive on MySQL's default). `set_attributes` deletes the run's attributes and then inserts the new set. The store refuses what would fail before either.
- **`Advance` restores only context values**, has no hook around a run's advance, and is the framework's own job, so the package can't add job middleware to it. Hence `as_tenant`. UPSTREAM_ISSUE.md asks for a hook.
- **Root `db::transaction` commits run after-commit callbacks in a `tokio::spawn` task** (`laravel-rust-database` `transaction.rs:399-430`), so a start or resume inside a transaction loses the task-local scope, tenant or central. The store refuses it, since a missing scope is never central (`WorkflowWithoutScope`, or `WorkflowScopeLost` when the context's `tenant` label is set; the label only picks the message).
- **`/_workflow/resume` is mounted on every host with no middleware** (`laravel-rust` `foundation/mod.rs:1190`), and nothing turns it off. A request there has no scope, so the store answers `Delivery::NotFound` and the route `404`. UPSTREAM_ISSUE.md asks for a setting.
- **`ResumeUrl::respond` finds the route by its handler's identity** (`workflow/url.rs:183-198`), so `central_routes` has a handler of its own (`central_accept`), distinct from `routes`' `accept`.
- **Providers' `config` hooks run after `Config::from_env` and before the application's `with_config` closures** (`laravel-rust` `foundation/mod.rs:1012-1024`, `read_config`). `TenancyServiceProvider::config` wraps the default workflow store there, so it wraps what `WORKFLOW_STORE` chose (`memory` under `for_testing`, `foundation/mod.rs:442`) and the application needs no line; an application whose config later changes the default gets `WorkflowStoreNotTenantAware` naming `workflows::configure`. The workflow `Manager` is built from the final config, after every closure (`foundation/mod.rs:1259`).
- **`Drivers::extend` replaces a driver registered under the same name.**
- **`Filter` can't be built outside the crate** (it's `non_exhaustive`), so `list` changes the filter it's given rather than building one.

## When `WithoutOverlapping` lands (laravel/rust-framework#388)

As of 2nd December 2026 the pull request adding the `WithoutOverlapping` job middleware is open and not merged, and 0.1.3 doesn't have it, so nothing was built. When it lands: **`TenantAware` must run before it**, that is, come first (outermost) in the job's middleware group:

```rust
fn middleware(&self) -> MiddlewareGroup {
    MiddlewareGroup::new()
        .with(TenantAware::new(&self.tenant, Teams))   // first: re-enters the tenant
        .with(WithoutOverlapping::new(self.import_id)) // then: its lock is in the tenant's cache segment
}
```

The overlap lock is a cache lock. Taken inside the tenant scope, it goes through `TenantStore` and is named `tenant:{key}:…`, so two tenants' jobs with the same overlap key don't block each other. Taken before `TenantAware`, it's in the central segment: one tenant's job would hold up another's, and a release could free another tenant's lock. Re-check the order against the merged API (and whether it releases in a `failed` path, which job middleware doesn't wrap), add a test with two tenants and the same key, and say it in the README's queued-jobs section.

## Re-pin to 0.7.0

Done by hand on `port-laravel-rust-0.7` on 27th December 2026, following the v0.6.0 and v0.7.0 sections of the framework's `docs/upgrade.md`. Starts the package's 0.7 line (0.7.0-beta.1). 0.6.0 was out for less than a day before 0.7.0, so it has no release of this package.

| Area | Version | Effect on the package |
|---|---|---|
| `isolation_lock_expires_at` renamed to `isolated_for` | 0.6, breaking | `src/tenant_commands.rs`. The old name compiles, so `tests/isolated_commands.rs` checks the lock's length |
| Plural and singular rules (`laravel-rust-inflector`) | 0.6 | None in `src/`: every model names its table, and nothing uses `constrained`. `relationship` in `src/binding.rs` uses the framework's own `plural()` |
| `scope` in `model/route.rs` | 0.6 | The tripwire caught it. `relationship` has the new rules; `tests/tenant_bound_relationships.rs` has a route that behaves differently under them |
| `UserProvider::update_two_factor` | 0.6 | The tripwire caught it. `TenantUsers` forwards it with `vouch_for_write`; the framework's compare-and-write rule is the inner provider's |
| `RelationCount` → `RelationAggregate<u64>`, new fields in config and AI structs | 0.6, breaking | None: the package names none of them |
| Default login limit | 0.6 | Counted in the default store, so per tenant. Tests in `tests/login_throttle.rs` |
| `stateful_api()`, personal access tokens, two-factor authentication | 0.6 | See [below](#sessions-on-api-routes) |
| MySQL upserts fail on another unique index | 0.6 | None: `tenancy-database` upserts into tables with one unique index, `upsert_for_tenant` updates row by row, and the `ON DUPLICATE KEY UPDATE`s in `src/provisioning.rs` are the package's own SQL on one-row tables |
| The database cache store hashes keys over 255 characters | 0.7 | `stored` in `src/cache/database.rs` does the same. A short key spelled like a hash is hashed too |
| `update_from`, `lock_only`, `lock_for_no_key_update`, relationship aggregates | 0.6 | No change to the guard. Tests: `tests/single_update_from.rs`, `tests/single_unscoped.rs` |
| `queue::retry` | 0.6 | Takes the lock of the tenant in scope. Documented, with a test |
| `Disk::delete_many` | 0.6 | Added to `TenantDisk`. `s3_bucket()` isn't: the bucket knows nothing of the tenant's prefix, so use `storage::path` with the framework's disk |
| `ai::tables!()` on MySQL | 0.6 | Fixed upstream. The written-out migration and its known limit are gone |
| Files in AI conversations kept by reference | 0.7 | The reference is the path given, so `storage::path(..)` keeps it in the tenant's directory. Tests in `tests/ai.rs` |
| `.env` loaded into the process environment earlier | 0.7 | None: the package reads the environment only in `tenants:server-add --password-env`, long after |
| HTTP/2 client types in the framework's futures | | `tokio::spawn` of `deprovision` overflowed the compiler's `Send` check (E0275) in a test, and would in an application. `provision` and `deprovision` box their future |
| Hidden APIs | | All still there with the same status. Table above updated, with two more rows |

### Sessions on API routes

`stateful_api()` puts a middleware first in the `api` group, which starts the session from the cookie before `InitializeTenancy` runs. The session holds the user's ID and a fingerprint: an HMAC, with `APP_KEY`, of the password hash and two-factor secret. It's the same for every user without a password, and for a copied one, so those sessions pass on another tenant. That's why the check is at boot, not a warning: whether it leaks depends on the data.

A provider can't put a middleware into the application's groups after `InitializeTenancy`, so the package can't bind these routes itself.

`BindSessionToTenant` can't tell a request that has no session on purpose from one whose `StartSession` comes later. It drops the two cookies that sign a browser in, and fails the response if a session was started after all.

### Two-factor authentication, impersonation and handoff

- **An impersonation asks for no code**, since an operator can't have the user's device, and an operator who may impersonate is authorised centrally. `login` clears any password confirmation from the session.
- **A handoff asks**, because it signs the user in as themselves, and the central login may have been a password alone. `two_factor_confirmed` is a purpose of its own in the token table (`handoff_2fa`), so it needs no migration, and an older process refuses it rather than skip the code unasked.
- `HandoffCompleted` stays before the sign-in, where a failing listener can still stop it, so it's dispatched before the code.

## Re-pin to 0.5.0

Done by hand on `port-laravel-rust-0.5` on 22nd December 2026, following the framework's `docs/upgrade.md` for 0.5.0. Starts the package's 0.5 line (0.5.0-beta.1); 0.4.0-beta.2 stays the last release for `laravel-rust` 0.4.

| Area | 0.5.0 | Effect on the package |
|---|---|---|
| `queue::dispatch`, `bulk`, `chain` return `Option`s | Breaking | `tests/unique_jobs.rs` only. No documentation used a `JobId` |
| `retry_on_lost_connection` removed | Breaking | Two calls in `src/cache/database.rs`, removed |
| `config::app::App` gains `locale` and `fallback_locale` | Breaking for literals | None: the package has no `App` literal |
| Every pooled statement is sent once more after a lost connection, except cursors and transactions | Behaviour | See [below](#writes-that-may-run-twice) |
| `lang` (`set_locale`, `locale`, `Internals::with_locale`) | New. The language is on the shared context | Leaked between tenants. See [below](#the-language) |
| `laravel::ai` | New | See [below](#the-ai-sdk) |
| IPv6 clients count by `/64` | Behaviour | None: the framework builds the keys, and `TenantStore` prefixes them. The package never calls `request.ip()`. Tests in `tests/login_throttle.rs` |
| `Auth::validate` without a session | Behaviour | `TenantUsers` finds only the current tenant's user, in both modes. Outside a tenant it finds no one. Tests in `tests/login_throttle.rs` |
| `Context::scope` and `panic::catch` box their future | Fixed upstream | `tests/scheduled.rs` passes on a 2 MiB stack in a debug build, on every driver, so the known limit and the 8 MiB thread are gone. The package's own boxes stay: scopes nested in scopes still multiply their future |
| The query hook, the `UserProvider` and workflow `Store` traits, `bound_model` and `scope` in `model/route.rs` | Unchanged from 0.4.0 | None |
| Hidden APIs | All still there with the same status | Table above updated, with two more rows, for the language and AI streams |

### Writes that may run twice

A write that committed but lost its reply is sent again. What the second run sees decides what goes wrong: `insert_or_ignore`, a compare-and-set and a guarded `UPDATE` all report "nothing changed", which the package read as "someone else has it". The rules used, so the next write follows one of them:

1. **The row carries a random value only this run knows** (an identity, a pending database's name): on "nothing changed", read the row back. If it holds our value, we wrote it. Used by `swap_identity`, `claim_marker`, the markers and pending databases.
2. **The row count is the answer, and the value may be there from before** (a lock's owner): run the statement in a transaction, which the framework never repeats, and know the count before the commit. `once` in `src/cache/database.rs`. A read-back alone would let one owner acquire a lock twice. After a lost commit, read back only what tells our row from an equal one: an owner and a time to the microsecond do, a count doesn't, so `increment` returns the error (R10-5). Nor does a time everyone shares (`for_ever`) or one the column rounded: "can't tell" is an error, never "no" (V10-7). A commit can also still be running when it's looked for: if the second try then finds a row in the way, look for the first try's again.
3. **It can't be in a transaction** (`CREATE DATABASE`): `session::send` repeats it and says so, and the caller decides whether "already exists" can be its own. It can for a tenant whose identity was stored first, never for an untracked one.
4. **A repeat would do harm** (`ALTER USER … RETAIN CURRENT PASSWORD`, `DROP DATABASE`): `session::rows_once`, through a cursor, which the framework doesn't repeat. "It's gone already" makes a repeated drop look harmless, but another process may have made the database again in between (R10-1), so `session::drop_database` looks instead of dropping again. A drop can therefore fail with the database still there, and every caller must leave a state a command gets out of (V10-3 to V10-6): keep the row that names the database until it's gone. A MySQL account's name is random, so its drop can be repeated.

Locks: a wait's timeout must be on the session that waits, and count from when the first try began. `pg_advisory_lock` runs in a transaction with `SET LOCAL lock_timeout`, `GET_LOCK` through `rows_once`, and the central lock sets `innodb_lock_wait_timeout` inside its transaction. The caller asks again for what's left of the time. Likewise a cache lock's expiration is worked out once its try is connected (R10-7). `LOCK TABLES` is refused by the prepared protocol, so by a cursor: `definers.rs` runs it in a transaction, which keeps to one connection and repeats nothing (V10-9).

A row found *cleared* says nothing of who cleared it, so a deprovision that lost that reply is an `IdentityConflict`, with nothing dropped: two deprovisions must not both go on to drop.

`rate_limit` uses `get` and `compare_and_swap`, one statement each, left as they are: a transaction per throttled request costs more than an attempt counted twice.

Tests go through `tests/support/lossy_proxy.rs`, a proxy that passes a statement on and drops the connection in place of its answer. It can also `hold` a statement, and then let it go or lose its client first, so that it arrives late. The PostgreSQL role statements need a role with `CREATEROLE` (`TENANCY_TEST_ROLES_URL`).

### Two owners

What the third pass over the tenth review's fixes taught (the pass that found two ways to lose a database, and then more in the first version of this lock):

- **A check and a `DROP DATABASE` can't be one statement**, so nothing short of a lock makes the pair safe: `src/drop_lock.rs`. Reading the marker again right before the drop only makes the gap smaller. It's still done, for processes that don't take the lock (an older version, a person).
- **The lock belongs on the session that sends the drop.** A statement can reach the server after its client has given up. On the same session, it still holds the lock when it runs; with the lock elsewhere, someone else has it by then.
- **A pool of one isn't one session.** It opens another when it finds the first closed, before it sends the statement, and says nothing. So a check, then a `DROP DATABASE` on "the lock's session", could send the drop on a session without the lock: 10 times in 20 when the session was lost between the two. The pool asks the connection's password provider before each login, so `session::Sealed` has one that refuses once the lock is taken. If the framework ever logs in without asking it, `a_drop_isnt_sent_on_a_session_without_the_lock` fails.
- **A name two processes share needs the lock for every statement about it**, the harmless ones too: a repeated `RENAME`, a late drop of a leftover copy. So each PostgreSQL restore's scratch database has a name of its own, and a rename that was lost is settled by the database's OID, with the lock held again.
- **A client tool is a session of its own**, and can outlive the process that started it. The `mysql` client that loads a restore by the tenant's name begins with a statement that takes a second lock and fails unless the first is still held; whoever takes the first then waits for the second.
- **Any lock can be lost while it's held**: its session ends, and nobody says so. So look again right before each step that depends on it, and make the last write a compare-and-set on what was read (`still_ours` and `store_rotated`, for passwords).
- **PostgreSQL shows every role the advisory locks that are held** (`pg_locks`), and a tenant's role can connect to `postgres`. So with a role per tenant the drop's session isn't locked but marked, by its `application_name`, and only the admin account's sessions count. MySQL shows `GET_LOCK` names to privileged accounts only, so there a name under `APP_KEY` is enough.
- **A MySQL `INSERT` in the transaction that then holds the row also locks the gap beside it**, and the next tenant's first lock waits for it. So the row is made in a transaction of its own.
- **Making a database needs the lock as much as dropping one.** Between a drop and the new database's marker, another process sees "no database" or "no marker", and acts on it: two `tenants:migrate-fresh` could both fail and leave nothing, and a `tenants:create-database` could slip an empty database into a restore. So provisioning holds the lock from "does it exist" until the marker and the identity are written.
- **After losing a lock, put back what's stored now**, not what was read before. A rotation that finds it was overtaken has already changed the account, so leaving it alone locks the tenant out as surely as undoing the other's.
- **Taking a lost lock again isn't enough.** While nobody held it, another process may have finished something: removed the tenant, or made it anew. So after `keep`, look at whose the tenant is (`drop_lock::Wanted`), not only at whether a database is there: a removed tenant has none, and neither has a restore between its drop and its create.
- **What goes with a database goes only while it's gone**: the account and the files are named by the tenant's key, so they're the next tenant's too. The account's check is made under the lock that making one takes, so there's no moment between them.
- **A statement that marks or repairs something checked earlier goes in a transaction.** The framework sends any other statement again on a new connection, which may be minutes later and in the next tenant's database of the same name. A transaction isn't sent again, and can be rolled back when what it reads back isn't what was checked.
- **After losing a lock, giving up isn't always the safe choice.** A failed run that stopped cleaning up as soon as its lock was gone left a database behind after a single lost reply (`provisioning_survives_every_lost_reply`). Take the lock again, then let the marker say what may go.
- **A restored database has the identity it had.** So a compare-and-set on the identity can't tell a tenant from the same tenant restored since. Look at the drop lock as well, inside the transaction where there is one.
- **An identity says which database, not whose turn it is.** Two runs for one tenant share the identity on its row, so a failed run may mark the database `dropping` only over `provisioning`, never over `ready`, and only while it holds the migration lock.
- **A tenant's database always needs a marker**, since every command that would repair or remove it asks the marker whose it is. MySQL commits each `CREATE`, `DROP` and `INSERT` a dump makes, so a dump's `DROP TABLE` and `CREATE TABLE` of the marker is a gap. A restore loads it under another name and swaps with one `RENAME TABLE`, which also renames the `CHECK` constraint MySQL named after the table: constraint names are unique in a database.
- **`mysqldump --routines` with a table's name still dumps every routine**, after the table. So a backup's marker isn't the last thing in it.
- **"It didn't log in" isn't "the password is wrong."** Lock an account only on the server's own refusal.
- **Sealed sessions are for `CREATE` and the first marker too**, not only for `DROP`: anything the framework would send again on a new session can arrive in the next owner's database.
- **`--init-command` goes on after a `SELECT` that fails** in the `mysql` client, but not after a `SET`. So the load's check is a `SET SESSION sql_mode = IF(…)`. It's on the command line, since an `init-command` in `~/.my.cnf` would take the place of one in the option file the package writes.
- **The compiler follows nested futures only so far** (`recursion_limit`, 128). One more `async fn` around provisioning was enough to stop an application that spawns it from compiling, so `DropLock::take` returns a boxed future. `tests/spawned_claim.rs` is a crate of its own, because what the compiler has worked out for other code hides the limit.
- **A lock file that's deleted can have two owners** (one holds the deleted file, one the new one), so SQLite's stay. There's a fixed number of them: with a single one, a drop that waited for its own tenant's migration held up every other tenant.

### The language

`Internals::with_locale` gives a context a language cell of its own, and shares everything else. Each scope runs in such a copy, so there's nothing to restore on an error, a panic or a drop. The copy is made outside the scope's `using_connection`, because entering a context restores the default connection it was copied with.

The tenancy middleware carries the language back to the request's context when the rest of the stack ends (`carrying_language`), since the response is finished there. It does so on drop, so after a panic or a timeout too. A job's isn't carried: the framework gives each job a context of its own, and a `failed` hook in the language of a half-run `handle` would be a new surprise.

### The AI SDK

- **`.stream()` spawns inside the call**, with `Context::current()` and no hook. Agent middleware wraps the model call only, not the tools. So the scope is handed over through the one thing that belongs to a single copy of a context: a `DatabaseManager`'s default connection. `src/tenancy/handover.rs` has a manager of its own, with no connections, whose default connection's name is a ticket for the scope. If the framework ever stops copying defaults per context, `tests/ai.rs` fails. Inline jobs start with a fresh context, so an `on_start` hook also records the stream's task ID, for as long as the prompt lives (R10-2). That's the first hook there is, and the agent's `messages` and the application's own `on_start` hooks run before it (V10-1). Entering a scope blanks the ticket, or a task started there would find the stream's (R10-3).
- **`ConversationStore` is a public trait, but nothing in 0.5.0 takes one**, so a tenant-scoped store can't be plugged in. Hence `ai::participant`.
- **`ai::tables!()` doesn't work on MySQL**: `agent_conversations_participant_type_participant_id_updated_at_index` has 68 characters and `agent_conversation_messages_conversation_id_status_created_at_index` 67, and MySQL allows 64. Fixed upstream after 0.5.0, by [laravel/rust-framework #1406](https://github.com/laravel/rust-framework/pull/1406), merged on 22nd December 2026: with its change applied to a copy of the macro's crate, the migration runs on MySQL. **Done at 0.7.0.** The plan was: remove the written-out migration from the documentation and `known_limit_the_sdks_tables_macro_fails_on_mysql`, which fails then. An application that used the written-out one has the same tables, with its own names for two indexes.
- **`ai::fake_embeddings()` keeps a cache of its own**, so the embeddings test fakes the HTTP client instead.

## Re-pin to 0.4.0

Done by hand on `port-laravel-rust-0.4` on 21st December 2026, following the framework's `docs/upgrade.md` for 0.4.0. Starts the package's 0.4 line (0.4.0-beta.1); 0.3.0-beta.1 stays the last release for `laravel-rust` 0.3.

| Area | 0.4.0 | Effect on the package |
|---|---|---|
| `#[validate]` choices take arrays; `laravel::str::Ulid` is lowercase; `TypesenseEngine` gains a field; models get `load_where` | Breaking, in the framework's guide | None: the package uses none of them |
| `RequestGuard::user` takes `&mut Request` | Breaking | `tests/auth_replay.rs`'s `TokenGuard` only |
| `S3Disk` gains `prefix`, `connect_timeout` and `timeout`; scoped route bindings reject unrelated children | | None: the package builds no `S3Disk` literal and uses no scoped binding |
| Unique jobs (`#[job(unique)]`, `unique_for`) | New. The lock is taken through the default store at dispatch and released on the worker outside every job middleware (`laravel-rust-queue-0.4.0/src/queue/worker.rs:343`, `payload.rs:130`), with `cache::restore_lock` | Broke with the in-memory record of a tenant lock's segment: a worker in another process released in the central segment and the tenant's lock stayed held, so later dispatches were skipped silently. `TenantStore` now keeps the record in the wrapped store (`lock-owner:{hash}` of owner and name). Also exposed `tenancy-redis` refusing `Duration::MAX`. Tests: `tests/unique_jobs.rs` |
| `queue:retry` re-takes a unique lock | From a console command, with no scope | Taken centrally: documented as a known limit (`known_limit_queue_retry_takes_a_tenants_unique_lock_centrally`) |
| Loaders query each model's own connection (#1191) | Fixed upstream | A mixed list is refused by the package's scope check rather than mixed. Test: `tests/eager_loading.rs` |
| Futures | `using_connection` and the query futures grew | Nested `tenancy::run`/`central` multiplied the inner future (60 KB for three levels) and overflowed `tests/review.rs`'s stack; both now box the future once |
| `schedule:run` futures | A task's attempt future (`laravel-rust-schedule-0.4.0/src/schedule/commands.rs:246`, `:373`, `:415`) takes about 1.7 MB of stack in a debug build, polled through three task-local scopes | `scheduled_tenant_work_reaches_each_tenants_database` overflows a 2 MiB test thread in a debug build on every driver (it passes on 0.3 and in a release build, and with `RUST_MIN_STACK=4194304`). Measured with lldb: the package's own frames are 24 KB of the 2.1 MB, so boxing in the package can't fix it. Documented as a known limit; worth reporting upstream |
| `UserProvider::find_by_email` | New, defaulted: calls `find_for_login` when the user type logs in by `email`, and fails otherwise. `Passwords` calls it for resets (`laravel-rust-0.4.0/src/auth/passwords.rs:195`, `:240`) | The tripwire caught it. `TenantUsers` overrides it with the same tenant-scoped query as `find_for_login`, by a new `TenantUser::EMAIL_COLUMN`, rather than forwarding: the inner provider's lookup isn't limited to the tenant in single-database mode. Test: `tests/password_reset.rs` |
| Hidden APIs | All still there with the same status; framework lines moved | Table above updated to 0.4.0's lines. The `UserProvider` tripwire passes after `find_by_email` was reviewed |

What was expected of the next framework release is in [Re-pin to 0.5.0](#re-pin-to-050).

### 0.4.0's new features, audited for tenant safety

Each has a test in both modes, on all three drivers.

| Feature | What happens | Outcome | Test |
|---|---|---|---|
| `auth.attempt(..).throttle(limit)` | Counts `login:{login}|{ip}` through `laravel::rate_limit` in the default store (`laravel-rust-http-0.4.0/src/auth/guard.rs:1076`, cleared on success at `:1120`). Per tenant with a `TenantStore`; shared with a plain store, including a success on one tenant clearing another's count | Fixed by the boot check: the application refuses to boot without a `TenantStore` default in either mode (single-database mode too, from this release). Shared only with `allow_shared_default_cache`, a documented known limit; the package can't rekey the framework's attempt | `tests/login_throttle.rs`, `tests/cache_boot_check.rs` |
| Password providers (`ConnectionConfig::password_provider`) | The template's provider was dropped from every Postgres tenant connection built through `postgres_login_config`, so the admin's dedicated login as the template role lost it | Fixed in `src/connections.rs`: kept when the connection logs in as the template's user, dropped when it uses per-tenant credentials | unit tests in `src/connections.rs`, `tests/password_provider.rs` |
| Isolated commands | `tenants:run` called the command's `handle` directly, skipping the framework's isolation lock, and rejected `--isolated` | Fixed in `src/tenant_commands.rs`: the per-tenant lock is taken in the tenant's segment; `--isolated` is accepted; central runs use the central segment | `tests/isolated_commands.rs` |
| `context::on_finish`, `on_finish_for` | Run after the package's scope ends: central | Documented, with the re-enter pattern | `tests/finish_callbacks.rs` |
| Guard fallbacks, `Option<Authenticated<U>>`, auth events | Work with `EnsureUserBelongsToTenant`; listeners run in the tenant scope | Pinned | `tests/guard_fallbacks.rs` |
| `in_transaction`, `observe_transaction`, `after_commit`, SQLite `BEGIN IMMEDIATE` | `in_transaction` follows the tenant connection; the observer and `after_commit` follow the innermost transaction on any connection; a held SQLite write delays a tenant migration, which then succeeds | Documented, pinned | `tests/transactions.rs` |
| Precognition | Validates inside the route's middleware, so in the tenant scope; `unique`/`exists` query the default connection | Pinned; single-database mode needs the documented `tenant_id` filter | `tests/precognition.rs` |

### Follow-ups, not built in 0.4.0-beta.1

- **Package provider registration** (framework #976). Packages can now register their own service providers; the package still asks apps to call its builder methods. Move to it once its order against the app's own `with_config` is clear.
- **Per-tenant social login clients** (framework #1205, `social::provider(..).client(..)`). A tenant's own OAuth client and callback URL could come from its settings, at both `redirect()` and `user()`.
- **Reverb middleware** (framework #1163, `with_reverb(|reverb, _| reverb.middleware(..))`). Runs before the WebSocket upgrade and the HTTP API; a tenant-identifying middleware there could scope Reverb's own connections, beyond the `/broadcasting/auth` route the package already covers.

## Re-pin to 0.2.0

Compared file by file with 0.1.6 on 4th December 2026. The daily re-pin workflow found it first and opened issue #12 ("Framework re-pin needed"), but its run was misleading (see below). This re-pin was done by hand on `repin-0.2.0`. 0.2.0 is the first framework release with an upgrade guide of its own, `docs/upgrade.md` in the crate and the repository (its `UPGRADE.md` stops at 0.1). 23 source files changed: in `laravel-rust` (`container/registrar.rs`, `db/mod.rs`, `foundation/mod.rs`, `validation/mod.rs`), `-core` (`config/database.rs`, `numeric.rs`), `-database` (`db/neutral/row.rs`, `db/neutral/value.rs`, `model/write.rs`), `-database-macros` (`binding.rs`, `migrations.rs`, `tables.rs`), `-http` (`http/input.rs`, `http/middleware/limits.rs`, `http/request.rs` and six validation files), `-notifications` (`mail/ses.rs`) and `-validation-macros`. `-cache`, `-queue`, `-console`, `-schedule`, `-events`, `-redis`, `-reverb`, `-client`, `-feature`, `-search`, `-workflow` and the other macro crates changed only their version numbers. **One breaking change reached the package, `migrations!`; nothing the safety model depends on changed.**

**The package's minor version now follows the framework's**: this re-pin releases 0.2.0-beta.1, and 0.1.0-beta.10 stays the last release for `laravel-rust` 0.1 (0.1.6). `scripts/repin_bump.py` refuses a new framework minor, so the automated pull request only ever re-pins a patch release.

| Area | 0.2.0 | Effect on the package |
|---|---|---|
| `migrations!` | Now declared at module level: `laravel::db::migrations!([vis] fn name = "dir");` generates a hidden module with one `mod` per file and `fn name() -> Migrations`. The expression form `migrations!("dir")` is gone | The only compile errors: the five call sites in `src/` (`default_tenant` twice, `impersonation`, `mysql_users`, `syncing`) and `examples/saas/src/app.rs`. Each public function keeps its name and calls a private generated one declared beside it. The `packages.md` guide shows the new form, so the departures table quotes it |
| The query hook (`before_executing`), the statement path, connection pools and the statement cache | `db/diagnostics.rs`, `db/neutral.rs`, `db/pools.rs`, `connection.rs`, `backend.rs`, `query.rs` and the builder are identical; `neutral/row.rs` and `neutral/value.rs` keep a zero decimal's scale | None |
| Sticky reads | `ConnectionConfig::sticky` (`DB_STICKY`) now defaults to `true`: after a write, a request, job or command reads a connection with read replicas from its writer | None by default. With replicas on the central connection and `DB_STICKY=false`, a tenant read back from a replica right after provisioning can lack its new identity and is refused with `DatabaseIdentityMismatch` (or, with the compare-and-set identity write, provisioning fails with a spurious `IdentityConflict`). Both fail closed. Documented in UPGRADE.md and the known limits. Tenant templates with read or write endpoints are still refused (`connections.rs`) |
| Model writes | `first_or_create` and `update_or_create` call `use_write_connection` | None: the `*_for_tenant` versions call them and inherit it |
| `Context::current` and `Context::scope` | The context code is identical; only `config/database.rs` (sticky) and `numeric.rs` changed in `-core` | None |
| Jobs: restore order (issue #413), job middleware, inline and `sync` dispatch | `laravel-rust-queue` is identical. `queue::tables!()` now also indexes `jobs` on `(queue, id)` | None. #413's behaviour is unchanged |
| Migrations and the migrator | `db/migrations.rs` is identical; the migrator is still not exported | None beyond the macro |
| Cache stores | `laravel-rust-cache` is identical | None |
| Sessions, cookies, signed URLs, trusted proxies and the request host | `session/`, `cookie/`, `routing/signed.rs`, `url.rs` and `middleware/proxies.rs` are identical. `request.rs` and `middleware/limits.rs` cap a JSON body's keys at ten times `LimitBody` | None |
| Console commands, the schedule runner, broadcasting, errors | `laravel-rust-console`, `-schedule`, `-reverb` and `foundation/errors` are identical | None |
| The `UserProvider` tripwire and the hidden APIs | `auth/mod.rs`, `expr.rs` and `lib.rs` are identical, at the same lines | None. The package-side lines didn't move either |
| Manifests | Only the version numbers and the exact `=0.2.0` pins between the framework's crates changed | None |
| Guides | `upgrade.md` is new; `database.md`, `development.md`, `middleware.md`, `migrations.md`, `packages.md` and `queues.md` changed for the macro and sticky reads | `packages.md`'s migrations example now uses the module-level form, so the departures table was updated; the departures themselves stand |

**The upstream drafts** (UPSTREAM_ISSUE.md): nothing they ask for landed in 0.2.0. Job models are still read before job middleware (#413); the migrator is still not exported; the built-in cache stores still can't be wrapped; the signed URL origin is unchanged; there is still no per-scope configuration override. `WithoutOverlapping` (laravel/rust-framework#388) isn't in 0.2.0 either.

**The re-pin workflow tested the wrong thing**, found by this re-pin. `repin.yml` relaxed only the pin that writes `version` before `package`, so the dev-dependency (which writes `package` first) stayed at `=0.1.6`: the run built a graph holding both framework versions, failed, and reported "Tested: 0.1.6" in issue #12. It also didn't set `TENANCY_TEST_ROLES_URL`, so under `CI=true` the PostgreSQL runtime-role tests failed whatever the framework did, and its PostgreSQL admin was the image's superuser, not `ci.yml`'s `tenancy_admin`. `scripts/repin_relax.sh` now relaxes both pins, refuses a graph with more than one `laravel-rust`, and reports the version the tests actually use; the workflow sets the roles URL and makes the same admin and PostgreSQL client tools as `ci.yml`. `scripts/repin_bump.py` no longer moves a snippet that pins an older line (the "stay on 0.1" example).

The hidden APIs are unchanged and the `UserProvider` tripwire passes. The quality bar passes (`cargo fmt --check`, clippy with `-D warnings` on `--all-features` and on each driver alone, rustdoc with `-D warnings`, 111 doctests). The full suite passes with `CI=true` on PostgreSQL 18.6, MySQL 9.7.4 and SQLite: 508 passed on each, 15 ignored, all documented. The example app passes `cargo fmt --check`, clippy, `smoke.sh` and its tests. `cargo publish --dry-run` accepts 0.2.0-beta.1.

## Re-pin to 0.1.6

Compared file by file with 0.1.5 on 3rd December 2026, the day 0.1.6 was published (17:43 UTC). The daily re-pin workflow hadn't run since (its last run was at 05:03), so it opened no issue or pull request; this re-pin was done by hand on `repin-0.1.6`. Every crate's version changed; eleven source files changed, in `laravel-rust` (`validation/mod.rs`, documentation only), `-database` (`db.rs`, documentation only; `model/join_row.rs`, `model/loaded.rs`, `model/morph.rs`: `Send` and `Sync` for loaded relations), `-database-macros` (`binding.rs`: a `db::Json` struct with named fields validates field by field) and `-http` (`middleware/input.rs`, `middleware/pipeline.rs`, `middleware/proxies.rs`, `request.rs`, `upload.rs`). `-core`, `-cache`, `-queue`, `-console`, `-schedule`, `-events`, `-notifications`, `-redis`, `-client`, `-feature`, `-search`, `-workflow`, `-reverb` and the other macro crates changed only their version numbers. **None of it changes behaviour the safety model depends on, and no package code had to change.**

| Area | 0.1.6 | Effect on the package |
|---|---|---|
| The query hook (`before_executing`), the statement path, connection pools and the statement cache | `db/diagnostics.rs`, `db/neutral.rs`, `db/pools.rs`, `connection.rs`, `transaction.rs` and the builder are identical | None |
| `Context::current` and `Context::scope` | `laravel-rust-core` is identical | None |
| Jobs: restore order (issue #413), job middleware, inline and `sync` dispatch | `laravel-rust-queue` is identical | None. #413's behaviour is unchanged |
| Migrations and the migrator | `db/migrations.rs` and the schema builder are identical; the migrator is still not exported | None |
| Cache stores | `laravel-rust-cache` is identical; the built-in `database` and `redis` stores still can't be constructed by a package | None: `TenantStore` and the package's own Redis store stay |
| Sessions and cookies | `session/` and `cookie/` in `laravel-rust-http` are identical, as is the middleware order `ScopeSessionCookies` relies on (it runs before `EncryptCookies` in the `web` group) | None |
| Signed URLs | `routing/signed.rs` and `url` are identical; the signature still covers the scheme and host | None |
| Trusted proxies and the request host | `TrustProxies` with `*` (and on Laravel Cloud) now trusts only the proxy that calls the application, so the reported client address is the last forwarded address that isn't the caller, not the furthest. The `X-Forwarded-Host`/`Host` precedence and `Request::host` are unchanged | None: the package reads the host, never the client address |
| Request bodies | Form and multipart bodies are read into one buffer (`request.rs`, `upload.rs`), so a body sent in tiny pieces no longer holds a buffer per piece; `TrimStrings::except` matches nested fields by their dot path | None |
| Console commands and the schedule runner | `laravel-rust-console` and `laravel-rust-schedule` are identical | None |
| The `UserProvider` tripwire and the hidden APIs | `auth/mod.rs`, `expr.rs` and `lib.rs` are identical, at the same lines | None. One package-side line number in the table moved (`src/resolvers.rs:409` to `:407`) |
| Manifests | `laravel-rust-http` now depends on `multer` `=4.0.0-rc.1` (was `3`), a pre-release, for multipart uploads. No other dependency or feature changed | None: the package doesn't use `multer`. Applications on 0.1.6 get the pre-release through the framework |
| Guides | 48 pages changed, almost all copy-editing ("such as" becomes "like" or "for example"). `packages.md` changed wording only, so the departures listed below stand | None |

**The upstream drafts** (UPSTREAM_ISSUE.md): nothing they ask for landed in 0.1.6. Job models are still read before job middleware (#413); the migrator is still not exported; the built-in cache stores still can't be wrapped; the signed URL origin is unchanged; there is still no per-scope configuration override (draft 9). `WithoutOverlapping` (laravel/rust-framework#388) isn't in 0.1.6 either. So no package code can be simplified yet.

**The re-pin script had a bug**, found by this re-pin: `scripts/repin_bump.py` bumped only the first `laravel-rust` pin in `Cargo.toml`, not the dev-dependency added in 0.1.0-beta.8 (which writes `package` before `version`), so the workflow's pull request wouldn't have resolved. It now bumps every pin and refuses if one is left, also bumps the database and testing pages' install snippets, and without `--release-url` links only the crate rather than guessing a GitHub release page (0.1.6 has none).

**Left as it is:** the comment in `src/database/sqlite.rs` that says "`laravel-rust` 0.1.5 parses SQLite URLs…" is still true of 0.1.6, but the file is reserved, so it wasn't edited.

The hidden APIs are unchanged and the `UserProvider` tripwire passes. The quality bar passes (`cargo fmt --check`, clippy with `-D warnings` on `--all-features` and on each driver alone, rustdoc with `-D warnings`, 111 doctests). The full suite passes with `CI=true` on PostgreSQL 18.6, MySQL 9.7.4 and SQLite: 619 tests each, 16 ignored, all documented. The example app passes `cargo fmt --check`, clippy, `smoke.sh` and its tests.

## Re-pin to 0.1.5

Compared file by file with 0.1.4 on 3rd December 2026: 72 source files changed, in `laravel-rust`, `-core`, `-database`, `-database-macros`, `-feature`, `-http`, `-queue`, `-search` and `-console`. `-cache`, `-client`, `-events`, `-notifications`, `-redis`, `-schedule`, `-workflow` and the other macro crates changed only their version numbers. Most of the change is a request fast path: the kernel no longer fills request extensions, and the framework reads the same values from the `Context`. **None of it changes behaviour the safety model depends on.** By the checklist's items, and the areas the safety model rests on:

| Area | 0.1.5 | Effect on the package |
|---|---|---|
| The query hook (`before_executing`) and when it runs | `Query`'s methods (`select`, `select_one`, `select_result_sets`, `statement`, `unprepared`, `update`, the `*_returning*` family) now go through a sealed `Backend::run_operation`, boxed once per backend; each still calls `Query::run` → `run_query`, which is unchanged, as are `db/diagnostics.rs` and `db/neutral.rs`. Transactions' begin, commit and rollback are boxed the same way. No new execution API: `Operation`, `Outcome`, `Lease` and `Side` are `pub` or `#[doc(hidden)]` but in private modules or behind the sealed trait | None. Every statement still reaches the hook with its final SQL and connection name |
| `truncate` | Refused when the query has a filter, join, `having`, order, limit or offset ("`truncate` deletes every row…"), before the query is built. This is laravel/rust-framework#423 | The package's single-database refusal of `truncate` stays as a second layer: it still catches an unfiltered `truncate` and raw `TRUNCATE` in a tenant scope. A filtered `for_tenant().truncate()` (R2-4) is now refused by the framework first. `r2_4_the_guard_still_refuses_a_truncate_the_framework_allows` (`tests/review2.rs`) checks both layers |
| Aggregates on a locked query | `count()` etc. on a query with `lock_for_update` or a shared lock keep the lock, inside an `aggregate_table` derived table, on PostgreSQL and MySQL; 0.1.4 dropped the lock | The SQL text the guards see changes for that case only. The package locks nothing itself; the tenant predicate stays inside the derived table |
| `Context::current` and `Context::scope` | Unchanged in what they capture and restore (the database defaults and the transaction scope). The context's state is now created lazily, and an empty set of database defaults is `None` rather than an empty list; `sync_scope` skips setting a task-local that would be empty both before and after | None: `tenancy::spawn`, `tenancy::stream` and the scope check see the same values |
| The request kernel | Builds the request's `Context` and polls the handler inside it on every poll (`ScopedFuture`), rather than `Context::scope`; the global middleware group runs fused into the kernel when it has no Tower layers or limits; `Services`, `Config`, the encrypter, `AuthCache` and `RequestId` are no longer put in request extensions. `CurrentRoute` lives in the request's context for routes without parameters | None. The package reads no request extensions (checked by search). The framework helpers it calls (`Request::host`, the `Auth` extractor, route-model binding, `config_of`, `crypt`) now fall back to the context |
| Trusted proxies and the request host | `TrustProxies` still runs first in the kernel. `lazy_origin` replaces `origin` with the same precedence: a valid `X-Forwarded-Host` (first value), then a valid `Host`, then the URI authority, then `localhost`. `TrustHosts` compares hosts ASCII-case-insensitively | None: `Request::host` returns what it did |
| Sessions and the auth guard | Session code is unchanged. `Auth::of` and `Authenticate` keep the per-request auth cache in the request's context (`Context::local`) when the request has none in its extensions, which is now always | None: one context per request, as the extension was. `TenantUsers`, `BindSessionToTenant` and the impersonation sign-in are unaffected |
| Jobs: restore order, job middleware, inline and `sync` dispatch | `laravel-rust-queue` changed one function: `dispatch::send` returns a boxed future | None |
| Signed URLs | `routing/signed.rs` and `url` unchanged | None |
| The cache store trait | `laravel-rust-cache` unchanged; `passwords.rs` still uses the default store | None |
| Connection management | `pools.rs`, `connection.rs` and `transaction.rs`: the same acquisition, reader routing and transaction code, boxed in the sealed backend trait instead of at each call | None |
| Migrations and the schema builder | `ulid` columns are `varchar(26)` on PostgreSQL (were `char(26)`); SQLite's table rebuild parses comments in a `CREATE TABLE`; decimal column defaults are written as text. The migrator (`db/migrations.rs`) is unchanged and still not exported | None: the package declares no `ulid` column, and its SQLite migrations pass |
| The model macro and lifecycle hooks | `laravel-rust-model-macros`, `model/lifecycle.rs` and `model/update.rs` unchanged. `ModelKey` gains `AGGREGATES`; `of_many` relations pick their row with an uncorrelated, grouped subquery | None: the package declares no `of_many` relation. In single-database mode relations were never tenant-scoped (F12) and still aren't |
| The filesystem API | Unchanged | None |
| SQLite URLs | A connection URL may set `journal_mode`, `synchronous` and `busy_timeout` | The package's template check still accepts only `mode`, `cache` and `immutable=false`, so a template using the new options is refused at boot (fails closed). Tenant connections are built from typed options with WAL, so template pragmas wouldn't reach them anyway. Allowing the three is a possible follow-up |
| Manifests | `serde_json`'s `arbitrary_precision` feature is replaced by `raw_value` in every framework crate; decimals bound as JSON stay exact through `RawValue` | None found: the package doesn't depend on `arbitrary_precision` |
| Guides | `docs/database.md` documents the SQLite options; `docs/queries.md` documents the `truncate` refusal. `docs/packages.md` is unchanged, so the departures listed below stand | None |

The hidden APIs are unchanged and the `UserProvider` tripwire passes. The full quality bar passes, and the suite passes on PostgreSQL, MySQL and SQLite with `CI=true` (394 tests each, before the truncate test above was added; six ignored, all documented limits). No package code had to change; only comments naming the framework version were updated. The boot check's list of database-backed drivers needs nothing: the only config change is `config_of` falling back to the context.

**The re-pin workflow's first real run** (3rd December 2026, 05:03 UTC, after 0.1.5 was published at 01:46) passed on PostgreSQL and SQLite and failed on MySQL, and opened issue #3. The MySQL failure wasn't the framework: `repin.yml` still created the MySQL test user as beta.3 did, without the `CREATE USER` and grant-option privileges `mysql_tenant_users` needs, so `tests/mysql_users.rs` failed. The step now matches `ci.yml`'s.

## Re-pin to 0.1.4

Compared file by file with 0.1.3, seven source files changed. The rest of every crate's `src/` is identical.

| File | Change | Effect on the package |
|---|---|---|
| `laravel-rust-database/src/db/pools.rs` | When acquiring a connection, a pool with no open connections probes the server directly after 3 seconds (`ConnectOptions::connect`, then close), so a refused connection fails fast instead of waiting out `acquire_timeout`. A refused connection's error now reads "couldn't connect to database `…` at `host:port`" | None on isolation. The probe uses the pool's own options, so for a tenant pool it reaches the tenant's database, and it runs no query. Tenant registration's database check (`verify_tenant_database`) is a separate on-demand connection and is unaffected. No test matched the old message |
| `laravel-rust-database/src/model/update.rs` | The update builder applies changes to a copy of the model, writes from the copy, and copies it back only after the database confirms the write. `save` is split into `write_changes` and `dispatch_updated`; an `Updated` listener's error no longer leaves the model unwritten | None on isolation. The `updating` hook still runs on the values about to be written, immediately before the `UPDATE`, with no statement between them, so the write-token timing (R3-1) holds. The statement still filters by the instance's key only (R3-2 unchanged). After a failed hook (such as `WrongTenant`), the instance now keeps its previous values |
| `laravel-rust-database/src/model/lifecycle.rs`, `laravel-rust/src/model/mod.rs`, `laravel-rust-model-macros/src/model.rs` | Documentation of the update change above | None |
| `laravel-rust-database/src/pagination/mod.rs` | Page URLs keep a `#fragment` at the end | None |
| `laravel-rust/src/foundation/connections.rs` | Accepted HTTP connections set `TCP_NODELAY` | None |

Against UPGRADE.md's re-pin checklist: `before_executing` (`db/diagnostics.rs`, `db/neutral.rs`, the query paths) is unchanged; `Context::current` and `Context::scope` (`laravel-rust-core`) are unchanged; inline jobs and model-field reloading (`laravel-rust-queue`) are unchanged; every config field the boot check reads (`laravel-rust-core/src/config`) is unchanged; the hidden APIs are unchanged, and the `UserProvider` tripwire passes. The full suite passes on 0.1.4.

## Re-pin to 0.1.3, and departures from the package development guide

**What 0.1.3 changed.** Compared file by file with 0.1.2, every crate's `src/` is identical. The only differences are version numbers in the manifests and the umbrella crate's `docs/` directory, which 0.1.2 excluded from the package. No connection-pool, model-update or dependency change is in 0.1.3; if those were expected, they are in a later release (0.1.4 is published). The full suite passes on 0.1.3, and the hidden-API table above still holds line for line.

**The guide:** `laravel-rust-0.1.3/docs/packages.md` ("Package Development"). Where this package departs from it, and why:

| Guide says | This package | Why |
|---|---|---|
| Depend on `laravel-rust = { version = "0.1", default-features = false, … }` | `laravel = { package = "laravel-rust", version = "=0.1.3", default-features = false, features = ["database"] }` | An exact pin: the package relies on `#[doc(hidden)]` items and on framework behaviour (see above), which can change in a patch release. The dependency is renamed to `laravel` to match the crate's library name, as every example writes `laravel::` |
| Derive `Section` with `#[env(..)]` fields and call `config.discover(env!("CARGO_CRATE_NAME"), env)` | `config.set(TenancyConfig::default())` in `ServiceProvider::config`; no environment variables | The guide allows `config.set` for sections built in Rust. Tenancy settings (mode, central connection, prefix, rules) are deployment structure, set in `src/app.rs`, not per-environment secrets. Env support could be added without breaking anything |
| Ship migrations with `laravel::db::migrations!(fn name = "dir");` and `app.migrations().add(name())`; `migrate` runs them | Tenant migrations are a `TenantMigrations` service, run per tenant by `tenants:migrate` with the package's own migrator | Tenant tables live in every tenant database, not the application's. The framework's migrator isn't public and runs only against the default connection (upstream issue 1) |
| Give domain errors a status with `#[derive(Status)]` | `TenancyError` derives `thiserror::Error` and maps statuses itself (`TenancyError::status`), returned as `laravel::Error` through `into_error()` | Written before the guide was available. `#[derive(Status)]` fits a struct per error with a fixed status; `TenancyError` is one enum with per-variant statuses. Worth revisiting so applications can use `?` on `TenancyError` directly |
| Reserve `boot` for startup checks; keep registrations in `register` | `boot` also installs the query hooks (`DatabaseManager::before_executing`) and resolves `TenantConnections` | The hooks need the resolved `DatabaseManager`, which `register` can't resolve (services are lazy). There is no `register`-time builder for query hooks |
| A package may add its middleware with `app.middleware()` | The package adds none; the application adds `InitializeTenancy`, `BindSessionToTenant`, `EnsureUserBelongsToTenant` and the rest to its own groups | Order is security-relevant (after `StartSession`, before authentication), and only some routes are tenant routes. Adding them globally would be wrong for central routes |
| Tests build the app with `Application::configure().for_testing(env!("CARGO_MANIFEST_DIR"))`, helpers in `tests/common/mod.rs` | `Application::configure().replace_env(Env::from_iter([("APP_ENV", "testing")]))`, helpers in `tests/support/mod.rs` | Written before the guide was available. `for_testing` also sets a fresh key and in-memory fallbacks; the tests set what they need explicitly (several set their own `APP_KEY`). Switching is mechanical and left for after the beta |
| Discover `#[command]` functions and `#[singleton]` services with `app.discover` | Command structs added with `app.commands().add::<T>()`, services with `app.singleton` | Both forms are in the guide. Explicit registration keeps the `postgres` feature gate on the commands visible |

Everything else in the guide (default features off, provider method order, `Clone` on the config section so applications can use `section_mut`, custom cache drivers through `app.cache().extend`, boot failures that name the provider, integration tests in `tests/`) the package follows.

## Milestone 7 findings

- **The example is its own crate** (`examples/saas`, `[workspace]` of its own, `[lib] name = "app"` as Laravel applications need), depending on the package by path. It's excluded from the published package. It builds separately, so a root `cargo test` doesn't compile it; CI's `example` job runs its `smoke.sh` against a fresh PostgreSQL.
- **`Json<T>` needs `T: FromInput`**, which a plain `Deserialize` struct isn't: derive `laravel::validation::Validate` too (`validation/mod.rs:524-557`).
- **`.env` values with spaces must be quoted** (`APP_NAME="Tenancy example"`); otherwise the application refuses to start with "line 1 (`APP_NAME`) is invalid".
- **Console success and info messages go to standard error**, so a script that checks `tenants:doctor` output must capture `2>&1`.
- `*.localhost` resolves to the loopback address in curl and browsers, so the example needs no `/etc/hosts` entries for `acme.localhost`.
- **The spec's `testing` feature** wasn't built in milestone 7; it was added before publishing as `laravel_rust_tenancy::testing` (`as_tenant`, `with_tenant_database`), exercised by `tests/testing_feature.rs` and the example's `tests/tenants.rs`. The path is `laravel_rust_tenancy::testing::as_tenant`, not the spec's `tenancy::testing::as_tenant`, because `tenancy` is a module of the crate, and `as_tenant` takes anything awaitable so a model's create builder can be passed directly.

## 0.1.0-beta.3: Postgres assumptions inventory (2nd December 2026)

Taken before any change for MySQL and SQLite support. Line numbers are against commit `b79fd4d`.
What replaced each assumption is recorded under "0.1.0-beta.3: what replaced them" below.

### In `src/`

| # | File and line | Assumption |
|---|---|---|
| S1 | `Cargo.toml` `[features]`; `src/lib.rs:43`, `:53`; `src/provider.rs:66` | `commands` and `migrations` (and so every console command) compile only with `postgres` |
| S2 | `src/database.rs:69`–`:220` | The only `TenantDatabaseManager` is `PostgresDatabaseManager`: `CREATE DATABASE "x"` (`:192`), `DROP DATABASE "x" WITH (FORCE)` (`:202`), `pg_database` with `$1` (`:213`), and `NotPostgres` for any other admin connection (`:117`) |
| S3 | `src/database.rs:35`; `src/config.rs:136`–`:137`; `src/error.rs:152`–`:153` | One database name limit, PostgreSQL's 63 bytes, for every driver |
| S4 | `src/connections.rs:219`–`:245` | `database_of` understands PostgreSQL URLs and `Source::Postgres`; any other source falls back to the URL path or `None`, so a MySQL typed source or an SQLite file has no database name |
| S5 | `src/connections.rs:253`–`:257` | `verify_database` runs `current_database()::text`, and returns `Ok` for SQLite without checking anything |
| S6 | `src/connections.rs:325`–`:347` | `tenant_config` swaps the database in a URL path or in `Source::Postgres` only; there is no model of an SQLite tenant as a file in a directory |
| S7 | `src/migrations.rs:189`–`:196`, `:215`, `:241`, `:294`–`:333` | `tenant_migrations` DDL uses `BIGSERIAL`, `TIMESTAMPTZ` and `now()`; bookkeeping uses `$1, $2`; `status` uses `to_regclass`; the lock is `pg_advisory_lock` on `typed::<Postgres>`; and the design assumes a failed migration's DDL rolls back with its transaction |
| S8 | `src/commands.rs:28`, `:175`, `:299`, `:391` | `tenants:list`, `tenants:create-database` and `tenants:drop-database` build `PostgresDatabaseManager` directly |
| S9 | `src/commands.rs:449`–`:457` | `tenants:doctor` reads `pg_catalog.pg_class`, `pg_namespace`, `current_schemas`, `quote_ident` and `string_agg` |
| S10 | `src/testing.rs:5`, `:43`, `:69`, `:97` | `with_tenant_database` uses `PostgresDatabaseManager`; the doc comment's dependency line names `0.1.0-beta.1` |
| S11 | `src/sql.rs:24`, `:346`–`:366` | `/* */` comments nest. They nest in PostgreSQL only; in MySQL and SQLite the first `*/` ends the comment |
| S12 | `src/sql.rs:296`–`:300` | `--` always starts a comment. MySQL needs whitespace or a control character after it, and also has `#` comments |
| S13 | `src/sql.rs:316`–`:318`, `:385`–`:410` | `$$ … $$` and `$tag$ … $tag$` are skipped as dollar-quoted bodies in every dialect. In MySQL `$` is an identifier character (`$$` is a name); in SQLite `$name` is a parameter |
| S14 | `src/sql.rs:311`–`:314` | `"…"` is always an identifier. In MySQL it is a string unless `ANSI_QUOTES` is set; in SQLite it may fall back to a string |
| S15 | `src/sql.rs:301`–`:304`, `:368`–`:383` | `'…'` has no backslash escapes. MySQL has them unless `NO_BACKSLASH_ESCAPES` is set |
| S16 | `src/sql.rs` lexer | No backtick identifiers (MySQL, SQLite), no `[…]` identifiers (SQLite), no MySQL `/*! … */` and MariaDB `/*M! … */` executable comments, and no MySQL identifiers that start with a digit |
| S17 | `src/sql.rs:76`–`:80` | Table keywords miss MySQL's `INSERT t …` and `REPLACE t …` without `INTO`, and modifiers between the verb and the table (`LOW_PRIORITY`, `HIGH_PRIORITY`, `DELAYED`, `IGNORE`, `QUICK`) |
| S18 | `src/single_guard.rs:243`–`:260`, `:326` | `top_level_find` and `is_scoped` know `'` strings and `"` identifiers only, not backticks or brackets |
| S19 | `src/single_guard.rs:188`–`:209` | `target_of` reads the first table after `DELETE FROM` and doesn't refuse MySQL's multi-table `DELETE FROM a, b USING …` |
| S20 | `src/models.rs:561`–`:567` | The scoped predicate `table.column = 'key'` is valid in all three dialects; no change, but its meaning depends on the column's collation on MySQL |
| S21 | `src/connections.rs:131`, `src/commands.rs:384`–`:393` | The central and template protections compare database names; an SQLite tenant is a file, so identity is a path |
| S22 | `src/error.rs:325`–`:331` | `NotPostgres` is the only wrong-driver error |

Not Postgres-specific, found while reading the guard for this inventory: `single_guard::check` returns early for any statement whose first word is `select`, so `SELECT 1; DELETE FROM posts` passes the single-database guard wherever the driver runs more than one statement per call (PostgreSQL's `.unprepared()` simple protocol, and SQLite, which runs every statement in a string).

### In `tests/`

| File | Lines | What |
|---|---|---|
| `tests/support/mod.rs` | 23, 36, 185, 230, 240, 281, 357 | `PostgresDatabaseManager`, a `postgres://` unreachable URL, and `pg_database` in `sweep` |
| `tests/database.rs` | 16, 41, 44, 54, 102, 105, 170, 190, 204, 211, 218, 219, 240, 475, 545 | `current_database()::text`, `BIGSERIAL`, `$1`, `pg_sleep`, `to_regclass`, `pg_stat_activity`, `PostgresDatabaseManager` |
| `tests/registry.rs` | 16, 212, 234, 254, 263, 278 | `PostgresDatabaseManager`, the 63-byte limit, the name `postgres` |
| `tests/commands.rs` | 17, 55, 68, 78, 86, 271, 380 | `BIGSERIAL`, `to_regclass`, `PostgresDatabaseManager` |
| `tests/testing_feature.rs` | 12, 22, 40, 58, 65, 101 | `BIGSERIAL`, `current_database()`, `count(*)::text`, `PostgresDatabaseManager` |
| `tests/jobs.rs` | 62, 67, 129 | `current_database()::text`, `$N`, `TEXT` DDL |
| `tests/review.rs` | 32, 174, 244, 249, 563, 637, 864, 869, 971, 1062 | `BIGSERIAL`, `TEXT` in a `UNIQUE` index, `current_database()`, `postgres://` URLs with `dbname`, `PostgresDatabaseManager` |
| `tests/review2.rs` | 377, 383, 989, 1110, 1167, 1204 | `TEXT` DDL, `$N`, double-quoted identifiers in guard SQL |
| `tests/review3.rs` | 148, 284, 292, 570, 581, 1146 | `BIGSERIAL`, `$N`, `current_database()` |
| `tests/review3_suspicions.rs` | 75, 136, 181, 216 | a `postgres://` URL, a quoted mixed-case table, `BIGSERIAL`, the `$$ … $$` attack |
| `tests/suspicions.rs` | 46, 49, 75 | `current_database()::text` |
| `tests/single.rs` | 69 | `BIGSERIAL`, `TEXT` in a `UNIQUE` index |
| `tests/auth_replay.rs` | 71, 210, 214, 221, 234 | `BIGSERIAL`, `TEXT PRIMARY KEY`, `$N` |
| `tests/tenant_ref.rs` | 49, 108, 111, 135 | `TEXT` DDL, `$N` |
| `tests/central_rule.rs` | 150, 152, 161 | `TEXT` DDL |

## 0.1.0-beta.3: what replaced them

Each assumption from the inventory above, and what replaced it on each driver.

| # | PostgreSQL | MySQL | SQLite |
|---|---|---|---|
| S1 | `commands`, `migrations` and `testing` compile with any driver feature (`postgres`, `mysql`, `sqlite`); `default-tenant` adds the built-in model | same | same |
| S2 | `PostgresDatabaseManager`, unchanged; `AnyDatabaseManager::from_config` picks it | `MySqlDatabaseManager`: `` CREATE/DROP DATABASE `x` ``, `information_schema.SCHEMATA` | `SqliteDatabaseManager`: `{name}.sqlite` in `sqlite_directory`, created with `O_CREAT|O_EXCL`, checked with `PRAGMA database_list`, dropped with its sidecars |
| S3 | 63 bytes (`driver::max_database_name_len`, `TenancyConfig::database_name_for`) | 64 characters | 128 characters (a file name with room for suffixes) |
| S4 | `PgConnectOptions` from the URL or typed source, defaulting to the user name | `MySqlConnectOptions` from the URL (percent-decoded) or typed source; no database means none | the file's stem, percent-decoded as `SQLx` decodes it |
| S5 | `SELECT current_database()` | `SELECT DATABASE()` | `SELECT file FROM pragma_database_list WHERE name = 'main'` against the canonical path |
| S6 | database swapped in the URL or `PgConnectOptions` | in the URL or `MySqlConnectOptions` | typed `SqliteConnectOptions` on the checked path, WAL, never create-on-open; the template must be a file URL (no memory, `ro`, `immutable`, `vfs`) |
| S7 | unchanged SQL; `pg_advisory_lock` on a detached connection | `AUTO_INCREMENT` DDL with a `status` column; `GET_LOCK('tenancy_migrate:' + hash of DATABASE(), -1)`; a failed migration is recorded as partially applied (`PartiallyApplied`) | `AUTOINCREMENT` DDL; `BEGIN IMMEDIATE` on a lock table in `{name}.sqlite-lock` |
| S8 | `AnyDatabaseManager` | same | same |
| S9 | unchanged | `information_schema.TABLES`, names in backticks | `sqlite_master`, names in double quotes |
| S10 | `AnyDatabaseManager`, through `provisioning::provision` and `deprovision`; the dependency line is generated from `CARGO_PKG_VERSION` | same | same |
| S11 | nested `/* */` | unnested; `/*! */` and `/*M! */` read as SQL and flagged | unnested |
| S12 | `--` | `--` before whitespace only; `#` | `--` |
| S13 | `$1`, `$$ … $$` | `$` is an identifier character | `$name`, `:name`, `@name` are parameters |
| S14 | identifier | read as an identifier for table detection and flagged opaque (string unless `ANSI_QUOTES`) | identifier |
| S15 | only in `E'…'` | read both ways; tables collected under both readings, and flagged opaque | none |
| S16 | — | backticks; digit-leading identifiers | backticks and `[…]` |
| S17 | — | `INSERT`/`REPLACE` name tables; modifiers skipped for detection and refused for writes | `OR <conflict>` skipped for detection and refused for writes |
| S18 | `'` and `"` | plus backticks | plus backticks and brackets |
| S19 | a comma after the target is a multi-table write, refused | plus `UPDATE a JOIN b` writing elsewhere | same as PostgreSQL |
| S20 | unchanged | unchanged; collation caveat documented (PAD SPACE) | unchanged |
| S21 | names, as before | names, as before | stems, plus the path check, hard links refused, and the canonical-path verification |
| S22 | `NotPostgres` kept | `WrongDriver`, `MixedDrivers`, `DriverNotEnabled`, `UnsupportedDriver` | plus `SqliteDirectory`, `OutsideDirectory` |

The guard gaps found while reading (several statements in one call; `OR(`; `BETWEEN`; `XOR` and MySQL's `||`) are closed on every driver, from tokens rather than spaced text.

### SQLite URL options in `laravel-rust` 0.1.4

Read in `laravel-rust-database-0.1.4/src/db/backend.rs` (`impl Backend for sqlx::Sqlite`, `options`) and `sqlx-sqlite-0.9.1/src/options/parse.rs` (`from_db_and_params`). The framework parses an `sqlite:` URL with `SQLx`'s `FromStr`, then joins a relative file to the application's base path (not public). `SQLx` accepts exactly `mode` (`ro`, `rw`, `rwc`, `memory`), `cache` (`private`, `shared`), `immutable` and `vfs`, and errors on anything else; `:memory:` or an empty file is in memory. The package relies on none of them for tenants: tenant connections are typed options it builds, and the template is checked for `memory`, `ro`, `immutable` and `vfs`. Typed `SqliteConnectOptions` templates are refused because `SQLx` has no getters for `in_memory` or `vfs`.

### Not-ready tenants: the design

A one-row `tenant_provisioning` marker in each tenant database, written `provisioning` straight after creation and `ready` last, under the tenant's migration lock. Requests read it only when registering the tenant's connection (once per tenant per process, until eviction), alongside an existence check and the identity check that registration already ran. Alternatives considered:

- **A column on the central tenant row.** Free to read (the finder loads the row on every request), but the package doesn't own the application's model, so it can't write the column for custom models.
- **"Ready unless the marker says otherwise."** Keeps hand-made databases working, but leaves a window between `CREATE DATABASE` and the marker in which a request would register an empty database.
- **Comparing `tenant_migrations` with the registered migrations.** A deploy with a new migration would make every tenant unready at once.

Within one process, a connection registered by provisioning is flagged not ready in the registry until provisioning finishes, so a concurrent request can't reuse it. A database with `tenant_migrations` but no marker counts as ready, for tenants from before the marker.

## Other notes for later milestones

- `context::*` and job payload context were listed as verified in the spec. I didn't re-check them here. I'll confirm them, along with how job middleware is registered, at the start of milestone 4.
- `Cargo.toml` pins `laravel = { package = "laravel-rust", version = "=0.1.4" }` (`=0.1.2` until the third review, then `=0.1.3`). The `rust-version`, licence and lint settings will come in milestone 1.
