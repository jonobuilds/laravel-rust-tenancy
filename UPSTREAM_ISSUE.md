# Draft upstream issue: not posted

Target: https://github.com/laravel/rust-framework (the `repository` in `laravel-rust` 0.1.2's `Cargo.toml`)

---

**Title:** Export `Migrator` so packages can run their own migration set on a named connection

**Version:** `laravel-rust` 0.1.2 to 0.2.0 (the code this concerns is unchanged)

### What I'm trying to do

I'm building a multi-tenancy package with a database for each tenant. Tenant databases have their own schema, separate from the application's central migrations. The package needs to run **a separate set of migrations** (built with `laravel::db::migrations!`) against **a connection it registered at runtime** with `db::manager().add_connection(..)`, and to report that set's status.

### What stops it today

- `Migrator` (`laravel-rust-database/src/db/migrations.rs:170`) has public fields and public `migrate`, `ran` and `has_run` methods. However, `laravel::db` only re-exports the database crate with `pub(crate) use laravel_database::db::*` (`laravel-rust/src/db/mod.rs:41`), and `Migrator` isn't in the public list.
- `Migrations` is public, but its only public operation is `add`. `Migration`'s fields are private, and `by_name` is `#[doc(hidden)]`, so a package can't run the migrations itself.
- `Registrar::migrations()` merges package migrations into the application's single set. That suits central tables but not per-tenant schemas.
- `migrate --database=CONNECTION` runs the application's set on another connection, not a separate one. Commands also can't be invoked from another command through public API.

As a result, the package has to ship its own migrator, duplicating the framework's transaction and bookkeeping logic.

### Proposal

Either of these would be enough:

1. Re-export `Migrator` and `Ran` from `laravel::db`, keeping the current public fields and methods.
2. Or add a method that keeps the type private, for example:

   ```rust
   impl Migrations {
       /// Run this set's pending migrations on `connection`, recording them in `table`.
       pub async fn migrate_on(&self, connection: &AnyConnection, table: &str, starting: impl FnMut(&str)) -> Result<usize>;
       /// The migrations of this set recorded in `table` on `connection`.
       pub async fn ran_on(&self, connection: &AnyConnection, table: &str) -> Result<Vec<Ran>>;
   }
   ```

A configurable bookkeeping table name (defaulting to `migrations`) would let a separate set live beside the central one on a shared database. That matters for tenancy packages in single-database mode.

### Nice to have

- A hook for taking a lock around a run, or documentation saying callers should hold their own (for example a Postgres advisory lock), so that concurrent deploys don't race.

Happy to send a PR for either option.

---

# Draft upstream issue 2: not posted

Target: https://github.com/laravel/rust-framework

**Title:** Let job middleware run before model fields are restored, or let a job opt out of model restoring

**Version:** `laravel-rust` 0.1.2 to 0.2.0 (the code this concerns is unchanged)

### What I'm trying to do

A multi-tenancy package switches the default database connection inside job middleware, so a job runs against its tenant's database. With one database per tenant, a job's model fields must be read from the tenant database.

### What happens today

The worker restores the job before it builds the middleware (`laravel-rust-queue/src/queue/job.rs:374-379`): `restore::<J>(data).await?` reads every model field's row, and only then does `job.middleware()` run. The rows are therefore read on the **default connection outside any middleware**, which is the central database. Two failures follow, and neither surfaces as a tenant error:

1. **Wrong row, silently:** if the central database has a row with the same key in a table of the same name, the job runs with that row.
2. **Deleted, silently:** if there's no such row, the job ends as `MissingModels` and is deleted (`worker.rs:259`), unless it sets `fail_when_missing_models`.

A package can't guard against this:

- `#[derive(Queueable)]` chooses model handling by type through autoref specialization, with no field attribute to store a model as a plain key (`laravel-rust-queue-macros/src/queueable.rs`).
- `#[job]` has no option to skip restoring.
- Job middleware receives only `&Attempt`, which doesn't expose the payload, so it can't tell whether the job has model fields.
- The only signal is the `#[doc(hidden)]` `Queueable::__store` plus `ModelRows`'s `Debug` output, which isn't an API.

### Proposal

Any one of these would be enough:

1. **Restore inside the middleware chain:** run middleware around restoring as well as `handle`, or add a middleware hook that runs before restoring. Context set by middleware (such as `db::using_connection`) would then apply to model reads.
2. **An opt-out:** `#[job(restore_models = false)]`, or a field attribute such as `#[queueable(key)]`, so the model's key is stored and the job loads the row itself.
3. **A signal:** a public `Queueable::HAS_MODELS` constant, or `Attempt::has_model_fields()`, so middleware can refuse jobs that would read models on the wrong connection.

Happy to send a PR.

---

# Draft upstream issue 3: not posted

Target: https://github.com/laravel/rust-framework

**Title:** Let a cache driver wrap a configured store (for per-tenant key segments)

**Version:** `laravel-rust` 0.1.2 to 0.2.0 (the code this concerns is unchanged)

### What I'm trying to do

A multi-tenancy package needs every cache key, lock name and rate-limit key to carry the current tenant, including the framework's own: password reset tokens (`password_reset:web:{id}`), `Throttle` and `rate_limit`, and locks. The cache prefix is fixed at configuration time, so the package registers a driver with `Drivers::extend` whose `Store` prefixes keys per call and forwards to an inner store.

### What stops it today

- The built-in `database` and `redis` stores aren't public, so a driver can't construct one to wrap. Only `MemoryStore` and `DiscardStore` are exported.
- A driver can get another configured store only as a `Repository`. `Repository::compare_and_swap` is `pub(crate)` (`laravel-rust-cache/src/cache/repository.rs:387`), and there's no public way to read a lock's current owner, so a `Repository`-backed wrapper can't implement `Store::compare_and_swap` or `Store::lock_owner`. The rate limiter needs the first, and `Lock`'s ownership checks need the second.

### Proposal

Any one of these would be enough:

1. In `StoreDefinition` or the container, give a driver factory the **raw `Arc<dyn Store>`** of another configured store, for example `definition.inner_store("redis")`.
2. Export constructors for the built-in stores (`DatabaseStore::new(config)`, `RedisStore::new(config)`).
3. A per-call **key hook** on `Repository` or `CacheManager`, such as `with_key_scope(|| -> Option<String>)`, applied after the configured prefix.

---

# Draft upstream issue 4: not posted

Target: https://github.com/laravel/rust-framework

**Title:** Run job middleware around `failed` hooks and batch/chain callbacks, or give them a hook

**Version:** `laravel-rust` 0.1.2 to 0.2.0 (the code this concerns is unchanged)

### What I'm trying to do

A multi-tenancy package switches the database connection and tenant context in job middleware, so a job's `handle` runs as its tenant. A job's `failed` hook, and a batch's or chain's `then`, `catch` and `finally` callbacks, usually touch the same tenant's data, for example marking the tenant's import as failed.

### What happens today

- The job middleware docs say middleware don't wrap the job's `failed` hook.
- The `Callback` trait (`laravel-rust-queue/src/queue/callback.rs`) has no middleware at all.
- These run with whatever context the worker has, which is central. Raw queries and models silently use the central database.

The package works around it with an explicit helper (`JobTenant::scope`), but every application must remember to call it in every hook and callback.

### Proposal

Either of these would be enough:

1. Run the job's `middleware()` around `failed` too, perhaps opt-in with `#[job(middleware_wraps_failed)]`.
2. Add `fn middleware(&self) -> MiddlewareGroup` to `Callback`, as `Job` has, and run it around `then`, `catch` and `finally`.

---

# Draft upstream issue 5: not posted

Target: https://github.com/laravel/rust-framework

**Title:** Let queued mail and notifications carry job middleware (or a payload extension)

**Version:** `laravel-rust` 0.1.2 to 0.2.0 (the code this concerns is unchanged)

### What I'm trying to do

A multi-tenancy package re-enters a job's tenant (database connection and context) in job middleware, from a tenant key the job carries in its own data. That works for application jobs and for queued listeners, which can declare `middleware(event)`. Queued mail and notifications should run as the tenant that queued them too.

### What happens today

- `laravel::mail::queue(..)` renders the message at dispatch (`laravel-rust-notifications/src/mail/pending.rs:310-320`) and pushes `Deliver` (`mail/pending.rs:415-433`), a framework job with only the mailer name and the encrypted email.
- `notification.queue(..)` prepares each channel's message at dispatch (`notification.rs:697-720`) and pushes `__Deliver<C>` (`notification.rs:387-405`), with only the encrypted route and message.
- `PendingQueue` for both offers `on_connection`, `on_queue` and `delay`, and nothing else. Neither job has a `middleware()`, and neither carries any application data.

So the delivery runs on the worker with no tenant, on the central connection. Rendering at dispatch avoids most data problems, but a package channel's `send`, delivery failures and retries, and anything they log run outside the tenant, and there's no way for a package to fix it. Applications have to wrap every queued mail and notification in their own tenant-aware job and send inline.

### Proposal

Any one of these would be enough:

1. `PendingQueue::middleware(impl IntoMiddleware)` for mail and notifications, stored with the job and run around its delivery, as `Job::middleware` is.
2. A **payload extension** hook: a function the application registers that returns extra serialisable data at dispatch (such as `{"tenant": "acme"}`) and a middleware that receives it on the worker, for every job the framework pushes. That would also cover queued listeners, broadcasts and any future framework job.
3. Document that queued mail and notifications run in a fresh central context, and recommend sending from an application job.

---

# Draft upstream issue 6: not posted

Target: https://github.com/launchbadge/sqlx

**Title:** SQLite: a NUL byte in a query makes `execute` spin forever

**Version:** `sqlx-sqlite` 0.9.0 and 0.9.1 (`src/statement/virtual.rs`, `prepare`)

### What happens

```rust
sqlx::raw_sql("DELETE FROM posts -- \0\n WHERE id = 1").execute(&pool).await
```

runs `DELETE FROM posts --` (SQLite stops reading at the NUL, so the `WHERE` is never seen) and then never returns: the connection's worker thread spins at full CPU until the process exits.

### Why

`prepare` loops `while !query.is_empty()`, calling `sqlite3_prepare_v3` and advancing by `tail - query_ptr`. SQLite treats a NUL as the end of the input, so once only the NUL and what follows it remain, `prepare_v3` returns `SQLITE_OK` with no statement and `tail` pointing at the NUL. The advance is zero, and the loop never ends.

### Proposal

- Return an error when `prepare_v3` succeeds without consuming any input, or
- refuse a query containing a NUL up front (SQLite can't run the text after it anyway), which also stops the first statement from running when the caller meant the whole text.

### How we found it

A multi-tenancy package's SQL guard read the whole statement, while SQLite ran only the part before the NUL. The package now refuses any statement with a NUL on every driver (finding V-2 of its fourth security review's verification).

---

# Draft upstream issue 7: not posted

Target: https://github.com/laravel/rust-framework

**Title:** Sign a URL for a host other than the request's or `APP_URL`'s

**Version:** `laravel-rust` 0.1.4 to 0.2.0 (`laravel-rust-http`, `src/routing/signed.rs`: `sign_route`, `sign_path`)

### What I'm trying to do

A multi-tenancy package serves each tenant on its own host: a subdomain (`acme.example.com`) or a custom domain (`app.acme.com`). A queued job or a console command, which has no request, needs to email a tenant's user a **signed** link on that tenant's host, such as an invoice download that only works for that tenant.

### What stops it today

- `url::signed_route` and `url::temporary_signed_route` sign for the origin the URL is built on, and that origin is the context's: the request's, or `APP_URL` outside a request (`Context::origin`). The signature covers the scheme and host, so swapping the host afterwards makes it invalid.
- `sign_path(app, origin, path)` takes an origin, but it isn't exported from `laravel::url`, and there's no public way to change the context's origin for a block of code (nothing like Laravel's `URL::forceRootUrl`).
- A route in a domain group (`route.domain("{tenant}.example.com")`) is built on its own host, so subdomain tenants work. A custom domain can't be matched by a domain pattern, so tenants on custom domains can't get signed links outside a request on their host.

The package's `urls::signed_route` therefore signs only where the framework builds the tenant's host itself, and refuses elsewhere rather than return a URL that won't verify.

### Proposal

Either of these would be enough:

1. Export a function that signs for an explicit origin, keeping the payload format:

   ```rust
   pub fn signed_route_on<H, T>(origin: &str, handler: H, parameters: impl RouteParams) -> Result<String>;
   pub fn temporary_signed_route_on<H, T>(origin: &str, handler: H, expiration: impl Into<Moment>, parameters: impl RouteParams) -> Result<String>;
   ```

2. Or a scoped override of the context's origin for URL generation:

   ```rust
   laravel::url::with_origin("https://app.acme.com", async { url::signed_route(invoices::download, 42) }).await
   ```

Either should check the origin is `http` or `https` with a host, and leave verification (`ValidateSignature`, `Request::has_valid_signature`) unchanged: it already verifies against the request's own origin.

---

# Draft upstream issue 8 (MySQL server): not posted

Target: https://bugs.mysql.com (category: MySQL Server: Security: Privileges, or Prepared statements)

---

**Synopsis:** A prepared `ALTER USER … IDENTIFIED BY RANDOM PASSWORD RETAIN CURRENT PASSWORD`, executed repeatedly, returns a password the account doesn't accept, then fails with 1396 and leaves the account accepting an empty password

**Version:** MySQL Community Server 9.7.4 (macOS, arm64) and 8.4.13 (the `mysql:8.4` Docker image, Linux x86-64).

**Severity:** S2 (serious): the account is left open to anyone who can reach the server from a host its host part allows, with whatever privileges it holds, and nothing reports it.

### How to repeat

Only the `mysql` client. As a user with `CREATE USER`:

```sql
DROP USER IF EXISTS 'probe'@'%';
CREATE USER 'probe'@'%' IDENTIFIED BY 'Initial-Password-0123';

PREPARE s FROM 'ALTER USER ''probe''@''%'' IDENTIFIED BY RANDOM PASSWORD RETAIN CURRENT PASSWORD';
EXECUTE s;  -- 1: returns password P1
EXECUTE s;  -- 2: returns password P2
EXECUTE s;  -- 3: returns password P3
EXECUTE s;  -- 4: ERROR 1396 (HY000): Operation ALTER USER failed for
DEALLOCATE PREPARE s;
```

Then, from a shell:

```bash
MYSQL_PWD='<P3>' mysql -u probe -h 127.0.0.1 -e 'SELECT 1'   # Access denied
MYSQL_PWD='<P2>' mysql -u probe -h 127.0.0.1 -e 'SELECT 1'   # Access denied
mysql -u probe -h 127.0.0.1 --skip-password -e 'SELECT CURRENT_USER()'   # probe@% : logged in with no password
```

A script that runs both variants below and checks every login is in this repository: `scripts/mysql-retain-prepared-repro.sh`.

### Expected

Each execution behaves like the statement run as text: it returns a new password that the account accepts as its primary password, and the previous primary becomes the secondary. After four executions, P4 and P3 log in, and an empty password is refused.

### Actual (9.7.4 and 8.4.13)

| Execution | Result |
|---|---|
| 1st, 2nd | Correct: the returned password logs in |
| 3rd | Reports success and returns P3, which the account doesn't accept |
| 4th | `ERROR 1396 (HY000): Operation ALTER USER failed for ` (the message ends there: the account isn't named), and the account now **accepts a login with an empty password** |
| Later | `Empty password can not be retained` |

None of P1 to P3 logs in afterwards.

### What doesn't reproduce it

- The same statement prepared afresh for each execution (`PREPARE`, `EXECUTE`, `DEALLOCATE` four times): correct every time (forty in a row).
- The statement sent as text: correct every time.
- The prepared statement without `RETAIN CURRENT PASSWORD`: correct every time (three hundred executions of one prepared statement).

So it looks like state kept in the prepared statement between executions (the retained-password handling, or the generated password's buffer) that a re-execution reuses.

### Why it matters

Client libraries cache prepared statements by text and re-execute them, so an application that rotates one account's password a few times in one process runs exactly this sequence without writing `PREPARE` itself. We hit it through Rust's SQLx, which prepares every query with parameters or a result set and caches it on the connection.

### Other versions

- 9.7.4: reproduces, as above.
- 8.4.13 (the `mysql:8.4` Docker image, in GitHub Actions): reproduces identically. Three passwords returned, the fourth execution fails with the same truncated 1396 message, none of the three passwords logs in, and an empty password does. Prepared afresh each time, the same server is correct.

### Workaround

Don't execute an account statement from a prepared statement more than once: send it as text, or prepare it afresh each time.

---

# Draft upstream issue 9: not posted

Target: https://github.com/laravel/rust-framework

---

**Title:** A per-scope configuration override, like `db::using_connection` for the default connection

**Version:** `laravel-rust` 0.1.5 to 0.2.0

### What I'm trying to do

In a multi-tenancy package, each tenant may need a few settings of its own while its work runs: the mail sender (`mail.from`), the application name (`app.name`), and the application's own sections read with `config().section::<T>()`, such as a locale or timezone (0.1.5 has no framework setting for either). Mail and notifications should then pick them up without every caller passing them. Laravel's tenancy packages do this by changing `config()` while a tenant is initialised and restoring it after.

### What stops it today

- `laravel::config()` returns one `Arc<Config>` for the application, from the context (`laravel-rust-core/src/config/mod.rs:167`), and every caller shares it. There's no way to give one async task a different value, and changing the shared one would leak a tenant's settings into every other request running at the same time.
- The framework already scopes one setting per task: the default database connection, through a task-local (`laravel-rust-core/src/db/defaults.rs`, `db::using_connection`). Nothing similar exists for configuration.

### Proposal

A task-local overlay that `config()` consults, with the same shape as `using_connection`:

```rust
/// Run `future` with `config` in place of the application's configuration: `laravel::config()`
/// inside it, and in tasks the framework starts from it, returns this value.
pub async fn using_config<F: Future>(config: Arc<Config>, future: F) -> F::Output;
```

A caller builds the override from the current value: `let mut config = (*laravel::config()).clone(); config.app.name = tenant.name.clone(); using_config(Arc::new(config), work).await`. `config()` returns the innermost override, or the application's value outside one.

It should be carried the way the default connection is: into tasks spawned with `laravel::task::spawn`, and into queued jobs only when the job asks for it, never implicitly, so a job dispatched in one scope can't run with another's settings.

### Nice to have

- Document which settings are read once at boot (and so ignore an override), such as pool sizes and the cache store, and which are read on each use, such as `mail.from` and `app.name`.

Happy to send a PR.

---

# Draft upstream issue 10: not posted

Target: https://github.com/laravel/rust-framework

---

**Title:** Workflows: a hook around each advance, a setting to not mount `/_workflow/resume`, and the store types exported for wrapping

**Version:** `laravel-rust` 0.2.0 (`laravel-rust-workflow` 0.2.0). Checked again on 0.7.0: nothing wraps an advance (`advance_run`, `workflow/advance.rs:73`, claims the run and then polls `advance_claimed` at `:102`), and the resume route is still always mounted (`laravel-rust/src/foundation/mod.rs:1274`)

### What I'm trying to do

Some state that work depends on lives outside `Context`: a task-local that a middleware sets for the request and that must not be copied around freely. A multi-tenancy package keeps the current tenant this way, so that the tenant's database connection, cache segment and scope checks follow the work and can't leak into a task that wasn't given them. An auth or audit package might do the same with an acting user.

Jobs handle this today: a package adds job middleware that reads what it needs from the job's payload and re-enters the state around `handle`. Workflows have no equivalent. A workflow step that queries a model runs with whatever state the worker has, not the state of the code that started the run.

A second, related need: an application that serves its routes behind middleware (tenant identification, auth, an allow-list of hosts) wants resume links served behind the same middleware. Today the resume route is always mounted, on every host, without any of it.

A third: a package that wraps the framework's workflow store (to namespace tokens per tenant, add auditing, or encrypt values) has to build the store it wraps. Cache stores can be wrapped through `laravel`; workflow stores can't.

### What stops it today

- **Nothing runs around an advance.** `workflow::advance` (`laravel-rust-workflow/src/workflow/advance.rs:68`) restores the run's context values and then drives the run. `Advance` is the framework's own job, so a package can't attach job middleware to it.
- **The workflow can't wrap itself.** `handle` can't await anything outside a step: the drive loop fails the run. So the only place left to restore state is inside each step, by hand, in every workflow (`run.step("charge", restore_state(&self.state, charge()))`). It's easy to forget, and code outside steps (the `failed` hook, `RunCompleted` and `RunFailed` listeners) still runs without the state.
- **`/_workflow/resume` is always mounted.** `laravel-rust/src/foundation/mod.rs:1190` adds `workflow::routes` to every application, outside the application's middleware groups, and no setting turns it off. `workflow::routes` is public, so an application could mount it inside its own group, but it can't remove the global copy.
- **The store a wrapper needs isn't reachable through `laravel`.** `laravel::workflow` re-exports a fixed list (`laravel-rust/src/workflow.rs:55-59`) that leaves out `ErasedStore` and `Manager`, though both are public in `laravel-rust-workflow` (`src/workflow.rs:39`, `:406`). The framework's `DatabaseStore` and `MemoryStore` are in private modules (`src/workflow/store.rs:39-41`), and `DatabaseStore::new` is `#[doc(hidden)]`. So a wrapper registered with `Drivers::extend` can't construct the store it wraps. Today a package has to depend on `laravel-rust-workflow` directly, pinned to the framework's exact version, build the store through `Manager::new` with a config holding only that store, and call the hidden `workflow::now()` and `Factories` to do it.
- **The docs suggest it already works.** `docs/workflows.md:268` and `:945` say context values "like the active tenant" are restored on every advance. That's true of values in `Context`, but not of state a package keeps elsewhere, and a reader would assume their tenancy package is covered.

### Proposal

1. **Advance middleware**, registered by a service provider, in the shape job middleware already has:

   ```rust
   app.workflow().middleware(|advance: &AdvanceInfo, next: NextAdvance| async move {
       // Read what you need from the run, re-enter it, then advance inside it.
       let tenant = advance.attributes().get("tenant").cloned();
       enter(tenant, next.run()).await
   });
   ```

   `AdvanceInfo` gives the run's ID, workflow name and attributes. The middleware runs inside the restored context, around the whole advance: replay, steps, the `failed` hook and the run events. Awaits in the middleware are outside the drive loop, so they're allowed. It can return an error to fail the attempt, or a "not now" answer (as `Claim::Held` does for stores) to put the advance off, for example while the state's owner is in maintenance.

2. **A setting to not mount the global resume route**, such as `workflow.routes = false` (default `true`). An application that turns it off mounts `workflow::routes` itself, inside whatever middleware its other routes use.

3. **Export the store types from `laravel::workflow`**: `ErasedStore`, `Manager`, `DatabaseStore` and `MemoryStore`, with public constructors (`DatabaseStore::new(database, &config)`, `MemoryStore::default()`), and `now()` or an equivalent clock for store code. Better still, a supported way to build a named configured store, such as `Manager::build_store(name)` returning `Arc<dyn ErasedStore>`, which is what a wrapper actually wants. Either lets a package wrap the framework's stores using only `laravel`, with no second framework crate to pin and no hidden APIs.

4. **A sentence in the docs** where they mention restoring context values: state kept outside `Context` isn't restored, and an application running workflows for several tenants or accounts should keep their wait tokens and unique keys apart, since both are global to the store.

All of these are backwards compatible: with no middleware registered, the setting left at its default and the new exports unused, behaviour is unchanged.

### Why not something else

- **A store wrapper** can namespace tokens and scope lookups (a tenancy package can do that today with `Drivers::extend`), but it sees store calls, not the advance, so it can't enter state around the steps.
- **Putting the state in `Context`** would restore it, but `Context` values are copied into every job, log line and spawned context. For a tenant that's the wrong default: work that should be refused for having no tenant would silently carry one.

Happy to send a PR for any part.

# Draft upstream issue 12: not posted

Target: https://github.com/laravel/rust-framework

---

**Title:** A way to wrap the task that `PendingPrompt::stream` spawns

**Version:** `laravel-rust` 0.5.0 (`laravel-rust-ai` 0.5.0)

### What I'm trying to do

Keep state that lives in a task-local, such as a multi-tenancy package's current tenant, while an agent's reply streams, so that its tools read the right tenant's data.

### What stops it today

`.stream()` calls `tokio::spawn` itself, with the current `Context` and nothing else. Agent middleware wraps the call to the model, not the tools, and the stream it returns only reads a channel. So the tools, the stored conversation and `on_finish` run with none of the caller's task-locals, though the same prompt awaited has them all. `.broadcast(channel)` does the same, even when it's awaited.

### Proposal

Either poll the prompt from the returned stream rather than from a task, or accept a wrapper: `prompt.stream_in(|run| my_scope(run))`, called with the future before it's spawned.

---

# Draft upstream issue 13: not posted

Target: https://github.com/laravel/rust-framework

It gathers drafts 2, 4 and 5 into one hook. Post this one in their place.

---

**Title:** Let a service provider add middleware to every queued job

**Version:** `laravel-rust` 0.7.0 (`laravel-rust-queue` 0.7.0)

### What I'm trying to do

Run every queued job with the state it was dispatched with, when that state lives outside `Context`. A multi-tenancy package keeps the current tenant this way: the job must run on that tenant's database connection. A package for auditing or for an acting user needs the same.

### What stops it today

A package can write job middleware, but the application has to put it on every job, and there are places where it can't:

- **Model fields are restored first.** `run` (`laravel-rust-queue/src/queue/job.rs:404`) restores the job, which reads its models' rows, and only then calls `job.middleware()` (`:409`).
- **`failed` has no middleware** (`job.rs:433`, called from `run_failed_hook`, `queue/payload.rs:337`), and neither do batch and chain callbacks (`queue/callback.rs:98`).
- **The framework's own jobs take none**: queued mail, notifications, broadcasts, and the workflow advance.
- **Nothing says what was forgotten.** A job without the middleware runs with no tenant, on the central database.

Wrapping a queue driver with `Drivers::extend` doesn't help. A driver sees a payload, not the job running, and `Payload` is private.

### Proposal

Two hooks, registered together by a provider:

```rust
app.queue().middleware(
    // At dispatch: what to store beside the job. Small and serialisable.
    || Ok(current_tenant().map(|key| json!({ "tenant": key }))),
    // On the worker: around the whole attempt.
    |stored: Option<Value>, attempt: Arc<Attempt>, next: Next| async move {
        enter(stored, next.run()).await
    },
);
```

- The first runs where the job is dispatched, and its value is stored in the payload under a name of the package's own. Retries and releases keep it, and so do the later links of a chain and a batch's callbacks.
- The second wraps everything the worker does for the job: restoring its models, its own middleware, `handle`, `failed`, and callbacks. It runs for the framework's own jobs too.
- It returns what job middleware returns, so it can release the job, for example while the tenant is down for maintenance.
- A job dispatched inline (`sync`, or `dispatch_now`) gets the same.

With nothing registered, payloads and behaviour don't change.

Happy to send a PR.

---

# Draft upstream issue 14: not posted

Target: https://github.com/laravel/rust-framework

---

**Title:** Register custom storage drivers, as `cache`, `queue` and `workflow` do

**Version:** `laravel-rust` 0.7.0 (`laravel-rust-http` 0.7.0)

### What I'm trying to do

Store files on a service the framework has no driver for, such as Dropbox, SFTP or Azure Blob Storage, through the same `Disk` the rest of the application uses.

### What stops it today

`DiskConfig` has four variants (`laravel-rust-core/src/config/filesystems.rs:104`) and no `Custom` one, unlike `cache::StoreConfig`, `queue::ConnectionConfig` and `workflow::StoreConfig`. Behind it, `Backend` and `Store` are `pub(crate)` enums (`laravel-rust-http/src/storage/disk.rs:72`, `:82`), so a package can't make a `Disk` of its own either.

### Proposal

The shape the other managers have:

```rust
app.storage().extend("dropbox", |app, definition| async move {
    Ok(DropboxDisk::new(definition.settings::<DropboxSettings>()?))
});

config.filesystems.add_disk("files", DiskConfig::custom("dropbox").settings(..));
```

The factory returns a type that implements a public `storage::Driver` trait. Its required methods could be few: read a stream, write a stream, delete, metadata, and list. `copy`, `move`, `url` and `temporary_url` can have defaults, the last two returning the error a local disk returns today. `storage::build` should accept such a configuration too: that's how an application makes a disk for one customer.

Happy to send a PR.

---

# Draft upstream issue 15: not posted

Target: https://github.com/laravel/rust-framework

---

**Title:** Broadcast through credentials chosen when the event is dispatched

**Version:** `laravel-rust` 0.7.0 (`laravel-rust-events` 0.7.0, `laravel-rust-http` 0.7.0)

### What I'm trying to do

Give some customers a Reverb application of their own, with its own key, secret and limits. The credentials are in the database, and customers are added while the application runs.

### What stops it today

- `PendingBroadcast::via` takes the name of a configured connection. The delivery job carries the name and looks it up in `config()` on the worker (`laravel-rust-events/src/broadcast.rs:235`), so a connection that isn't in the configuration can't be used.
- `Channels` signs a subscription with the default connection from `config()` (`laravel-rust-http/src/broadcast/channels.rs:262`).
- `broadcasting::ConnectionConfig` has no `Custom` variant (`laravel-rust-core/src/config/broadcasting.rs:84`), and `config()` can't change after boot.

A package has to publish over Reverb's HTTP API itself and sign the response again. It can do that only for events dispatched through its own function, not for `event.dispatch()`.

### Proposal

A resolver a provider registers, asked wherever a connection is looked up by name:

```rust
app.broadcasting().resolve_connections(|name: String| async move {
    // `None`: use the configured connection of this name.
    Ok(connection_for_current_customer(&name).await?)
});
```

- It's called on dispatch for the name to store, and on the worker for the credentials, so the job never holds a secret. For the worker to know which customer, the stored name can be one the resolver chose, such as `customer:42`.
- `Channels` asks it too, so a subscription is signed for the same application.

Smaller steps would already help: `broadcast::build(connection)`, as `storage::build` does for disks, and `Channels::via(..)`.

Happy to send a PR.

---

# Draft upstream issue 16: not posted

Target: https://github.com/laravel/rust-framework

---

**Title:** Run one command from another, and events around `migrate:fresh`

**Version:** `laravel-rust` 0.7.0 (`laravel-rust-console` 0.7.0, `laravel-rust-database` 0.7.0)

### What I'm trying to do

Clean up before `migrate:fresh` drops the tables. A multi-tenancy package has a database for each row of a `tenants` table: once the table is gone, nothing says which databases to drop.

### What stops it today

- **The migration commands emit no events**, so nothing can run before the tables go (`laravel-rust/src/db/commands.rs:200`).
- **A command can't extend another.** `Commands::add` replaces a command of the same name (`laravel-rust-console/src/console/mod.rs:417`), and the replaced one can't be run.
- **No public way to run a command from a command.** The scheduler has one (`Invoke`, `console/mod.rs:697`), but `laravel` doesn't export it.

Packages can copy `migrate:fresh` and keep the copy up to date, or ask people to run another command first.

### Proposal

Either would do, and both are useful:

1. **Events**, as Laravel has: `MigrationsStarting { method: Fresh | Up, connection }`, dispatched after confirmation and before anything is dropped, and `MigrationsEnded`. An error from a listener should stop the command.
2. **`console.call("migrate", ["--seed"]).await`**, Laravel's `$this->call()`, returning the exit status and writing to the same console.

Happy to send a PR.
