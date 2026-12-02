# Second review: laravel-rust-tenancy

Reviewed on 1st December 2026 at commit `e8f522b`, against `laravel-rust` 0.1.2, by a reviewer who did not write the package. Nothing under `src/` was changed and nothing was committed. The evidence is in [`tests/review2.rs`](tests/review2.rs).

The only question was whether one tenant can read, write or affect another tenant's data, or whether tenant-scoped code can run with no tenant or the wrong one.

## Verdict

**I would not publish this as it stands.** Database-per-tenant mode is close: its registry, key validation, session binding and job middleware held up to everything I threw at them. But it has one design gap that two ordinary pieces of application code fall into. The tenant *key* and the tenant *connection* are two separate task-locals, and the framework can reset one without the other. A job run inline (R2-1) keeps the key and silently queries the central database, so even `for_tenant()` and `TenantRef::load` pass and return central rows. A streamed response body (R2-2) runs after the scope has ended and sends central rows to a tenant's client. Fix those two, or at minimum make R2-1 fail closed and document R2-2 prominently, and I would publish database-per-tenant mode as a beta. **I would not trust single-database mode with real tenants.** The package already calls it experimental, and that label is right: the write guard is a string match that the query builder itself gets past (R2-3), and a scoped `truncate` empties every tenant's rows (R2-4). It should stay behind the experimental warning until row-level security lands.

## How to run

```bash
export TENANCY_TEST_DATABASE_URL=postgres://tenancy_test@127.0.0.1:5432/postgres
cargo test --all-features --test review2                 # 7 sound_* tests pass, 14 ignored
cargo test --all-features --test review2 -- --ignored    # the 14 finding tests, all fail
```

Each ignored test asserts the safe behaviour, so it fails today, and its panic message states what happened instead.

## Summary

| ID | Severity | Finding | Mode |
|---|---|---|---|
| R2-1 | **High** | A job or queued listener run inline inside a tenant scope keeps the tenant key but queries the central connection. `for_tenant()` and `TenantRef::load` pass and read central rows | Database per tenant |
| R2-2 | **High** | A streamed response body runs after the tenant scope ends: no tenant, central connection. Central rows are sent to the tenant's client | Database per tenant |
| R2-3 | Medium | The write guard misses `insert_get_id`, updates through a table alias, and unquoted raw SQL. Tenant B writes rows into tenant A | Single database |
| R2-4 | Medium | `for_tenant()?.truncate()` empties the table for every tenant | Single database |
| R2-6 | Medium | Where the key is lost but the request continues (`laravel::task::spawn`, `Streamed::channel`), `TenantStore` puts every tenant's entries in one shared `central:` segment | Both |
| R2-5 | Low | The write guard refuses a legitimate update when `where` starts on a new line | Single database |
| R2-7 | Low | `BindSessionToTenant` placed before `InitializeTenancy` silently protects nothing | Both |
| R2-8 | Low | A trailing dot on the central host passes `PreventAccessFromCentralDomains` | Both |
| F6 | Medium, incomplete fix | With the default cache store, framework cache keys still cross tenants. The fix needs an opt-in to an in-memory store | Database per tenant |
| F13 | Low, incomplete fix | In single-database mode, a job built in a spawned task is still recorded as central | Single database |

No critical finding: nothing crosses tenants with default configuration and no application code.

---

## Findings

### R2-1: High. An inline job keeps the tenant key and loses the tenant's connection

**Tests:** `r2_1_a_job_run_inline_inside_a_tenant_scope_keeps_the_tenants_connection`, `r2_1_a_queued_listener_run_inline_keeps_the_tenants_connection`, `r2_1_a_tenant_ref_loaded_in_an_inline_job_reads_the_tenants_row`

**Evidence:**
- Inside `tenancy::run(acme)`, a job dispatched with `dispatch_sync` saw `key=Some("acme") connection=central`. A `#[listener(queued)]` on the `sync` queue connection saw the same.
- With real databases, a job holding `TenantRef<Note>`, the type the package tells tenant jobs to use, loaded `central secret` from the central database instead of `tenant note`. No error was raised.

**Why:**
- `tenancy::run` sets two independent task-locals: the package's `SCOPE` and the framework's default connection (`src/tenancy.rs:156-173`).
- The framework runs every job in a *fresh* context (`laravel-rust-queue-0.1.2/src/queue/payload.rs:334-343`). A fresh context has empty database defaults (`laravel-rust-core-0.1.2/src/context/mod.rs:408-419`), and scoping it replaces the task's defaults (`mod.rs:254-259`). That drops `using_connection`. The package's `SCOPE` is untouched because the job runs in the same task.
- In database-per-tenant mode `for_tenant()` only checks that a key is set (`src/models.rs:77-80`), so it passes. `TenantRef::load` (`src/models.rs:464-470`) goes through it.

**Who is affected:** any job without `TenantAware` that runs inline. That includes jobs the framework builds itself and that have no `JobTenant` field: queued listeners, and by the same code path queued mail, notifications and broadcasts. `sync` is a shipped queue connection, the usual choice in local and test environments, and `dispatch_sync` is ordinary production API. A job *with* `TenantAware` is safe, because the middleware re-enters `tenancy::run` (`sound_a_tenant_aware_job_run_inline_uses_the_tenants_connection`).

The same split happens for anything else that scopes a fresh context inside a tenant scope: `Application::scope` (`laravel-rust-0.1.2/src/foundation/mod.rs:174-178`) and workflow advances (`laravel-rust-workflow-0.1.2/src/workflow/advance.rs:78`). I did not test those two.

**Direction:** record the connection name in `Scope::Tenant`. In database-per-tenant mode, make `require_key`, `current`, `for_tenant` and `JobTenant::current` fail closed when `manager().default_connection_name()` is not that name. That turns this whole class into an error instead of a wrong database, and it also covers R2-6 and F13.

### R2-2: High. A streamed response body runs outside the tenant scope

**Test:** `r2_2_a_streamed_response_body_queries_the_tenants_database`

**Evidence:** a tenant route returns `Streamed::new(stream! { Note::query().get().await … })`. The client received `central secret`. A throwaway probe of the same route shape, run during the review and not kept in the test file, reported `key=None connection=central`.

**Why:** `InitializeTenancy` scopes `next.run(request)` (`src/middleware.rs:100-103`), which returns once the handler has *built* the response. `Streamed::new`, `Download::stream`, `JsonStream` and `EventStream` wrap the stream in `Body::from_stream` (`laravel-rust-http-0.1.2/src/http/streamed.rs:54-62`), and the server polls that body later, after every middleware has returned. A query resolves its connection when it runs (`laravel-rust-database-0.1.2/src/db/builder.rs:204-222`), so a query inside the stream uses the application's default connection.

Tenant helpers fail closed there (`NoTenant`). Plain model queries do not: they read the central database. If a central table has the same name, such as `users`, its rows go to the tenant's client.

**What is safe:** a cursor started in the handler. `Note::query().cursor()` resolves its connection when it is built, so it streams the tenant's rows (`sound_a_cursor_started_in_the_handler_streams_the_tenants_rows`). Its connection lease has been released by then, so eviction can close it mid-stream. That fails closed, and is the same weakness as REVIEW.md F11.

`Streamed::channel` behaves differently again: its producer is spawned with the request context, so it keeps the tenant's connection but has no key. A throwaway probe reported `key=None connection=tenant_acme`; no retained test covers it, so treat the `Streamed::channel` behaviour as observed once, not as a tested claim. See R2-6.

**Direction:** ship a `tenancy::stream(stream)` adapter that captures the scope, the connection name and a lease, and re-enters them around each poll. Document that a stream body must either be wrapped or be built from a cursor started in the handler. Consider a `before_executing` guard in database-per-tenant mode that refuses queries on the central connection for tables registered by `tenant_model!`.

### R2-3: Medium. The write guard is bypassed by the query builder

**Tests:** `r2_3_the_write_guard_refuses_an_insert_get_id_for_another_tenant`, `r2_3_the_write_guard_refuses_an_aliased_update_that_sets_the_tenant_column`, `r2_3_the_write_guard_refuses_raw_sql_that_sets_the_tenant_column`

**Evidence, all inside tenant B's scope:**
- `db::table("posts").insert_get_id(values! { tenant_id: A, … }, "id")` returned `Ok(3)` and created `3:tenant_a:planted:written by B`.
- `db::table("posts as p").filter(…).update(values! { tenant_id: A, … })` returned `Ok(1)` and turned B's post into `2:tenant_a:moved:B public`. This is REVIEW.md F3's attack with an alias added, so the F3 mitigation is incomplete.
- `UPDATE posts SET tenant_id = $1 …` as raw SQL returned `Ok(())` and moved B's rows into A.

**Why:** `guard_write` (`src/models.rs:523-570`) matches on the statement's text.
- An insert is allowed when it contains ` returning ` (`:560`), on the assumption that only a model `create` returns. `insert_get_id` returns too (`laravel-rust-database-0.1.2/src/db/builder/execute.rs:843-851`) and runs no hooks.
- An update is only inspected when `set ` follows the quoted table name directly (`:532-540`). An alias sits in between, so the assignments are never read.
- Only the builder's quoted, lowercase form is recognised (`:529-530`), so unquoted raw SQL never matches. A schema-qualified table would not match either; I did not test that.

The guard is documented as best effort, and raw SQL is arguably out of its reach. The first two are builder calls, not raw SQL.

**Direction:** until row-level security, invert the guard: inside a tenant scope, refuse every `insert` and `update` on a registered tenant table unless it carries a marker the package's own helpers and hooks set (for example a task-local flag set by the `creating`/`updating` hooks). Parse to the first `set`, ignoring an alias. Do not treat `returning` as proof of a hook.

### R2-4: Medium. A tenant-scoped `truncate` empties the table for everyone

**Test:** `r2_4_truncating_a_tenant_scoped_query_leaves_other_tenants_rows`

**Evidence:** inside tenant B, `Post::for_tenant()?.truncate().await` returned `Ok(())` and left no rows at all. Tenant A's post was gone.

**Why:** `truncate` (`laravel-rust-database-0.1.2/src/db/builder/execute.rs:981`) ignores the query's filter, and `for_tenant()` (`src/models.rs:102-105`) is only a filter. The guard does not look at `truncate`. `for_tenant()` is presented as the safe starting point for a tenant's query, and `for_tenant()?.delete()` does behave (`sound_or_conditions_cannot_widen_a_tenant_scoped_query`).

**Direction:** refuse `truncate table` on registered tenant tables inside a tenant scope in the guard, and say so in the README next to `for_tenant()`.

### R2-6: Medium. `TenantStore` shares one central segment wherever the key is lost

**Test:** `r2_6_a_framework_task_inside_a_tenant_scope_does_not_share_its_cache_with_other_tenants`

**Evidence:** with `TenantStore` as the default store, a `laravel::task::spawn` task inside tenant acme wrote `report`. The same kind of task inside tenant globex read `acme's report`.

**Why:** `segment()` (`src/cache.rs:320-325`) uses `central:` whenever no key is in scope. It does not tell "central code" apart from "tenant code that lost its key". REVIEW.md F13 fixed exactly this confusion for `JobTenant::current()` by checking whether the default connection is a tenant's, but the cache was not given the same check, so that fix is incomplete here.

The README warns against `laravel::task::spawn`. It does not warn about `Streamed::channel` and `EventStream` producers, which the framework spawns the same way (`laravel-rust-http-0.1.2/src/http/streamed.rs:193-199`). The retained test uses `laravel::task::spawn`; the producer case is read from source and one probe. Everything the framework caches through the default store in those tasks (rate limits, locks, `remember`) is shared between tenants and with the central application.

**Direction:** in `segment()`, when no key is in scope and `tenant_connection_in_use()` is `Some`, return an error instead of the central segment. The R2-1 direction covers this too.

### R2-5: Low. The write guard refuses a legitimate update

**Test:** `r2_5_the_write_guard_allows_a_tenants_update_of_its_own_rows`

**Evidence:** inside tenant B, `update "posts" set "title" = $1⏎where "tenant_id" = $2 and "slug" = $3` was refused with `UncheckedTenantWrite: it sets the tenant column`. It only filters on that column.

**Why:** the guard separates assignments from the filter with `split(" where ")` (`src/models.rs:539`), which needs a space on both sides. A newline before `where` makes the filter look like an assignment. A `case when "tenant_id" = …` expression in an assignment would be refused the same way; I did not test that. This fails safely, but it blocks correct code, and the natural response is to turn the guard off.

**Direction:** split on a word boundary after normalising whitespace, or tokenise.

### R2-7: Low. `BindSessionToTenant` in the wrong order fails open

**Test:** `r2_7_bind_session_to_tenant_in_the_wrong_order_does_not_pass_requests_unchecked`

**Evidence:** with `.middleware(BindSessionToTenant).middleware(InitializeTenancy::new(…))`, acme's session cookie replayed on globex returned 200 with `admin of Some("acme")`.

**Why:** before `InitializeTenancy` runs there is no scope, so `current_key()` is `None` on every host. The middleware binds every session to `null` and every comparison passes (`src/middleware.rs:245-257`). The documentation states the order, so this is developer error, but the middleware fails with a 500 when there is no session and could do the same here. This is the only layer against session replay in database-per-tenant mode.

**Direction:** `InitializeTenancy` and `EnsureCentral` can mark the request (an extension, or distinguishing "no scope" from `Scope::Central`). `BindSessionToTenant` then responds 500 when neither has run.

### R2-8: Low. A trailing dot passes `PreventAccessFromCentralDomains`

**Test:** `r2_8_prevent_access_from_central_domains_refuses_the_central_host_with_a_trailing_dot`

**Evidence:** `Host: example.test.` reached a route behind `PreventAccessFromCentralDomains` when `example.test` is the central domain. The plain host, another case, and a port were all refused.

**Why:** `is_central_domain` compares the whole host string (`src/config.rs:96-100`, used at `src/middleware.rs:136-143`), and `example.test.` is the same DNS name. The failure is one-sided: `EnsureCentral` and `SubdomainResolver` treat the dotted host as unknown and respond 404 (`sound_the_subdomain_resolver_ignores_host_tricks`). It matters only where this middleware is the one thing keeping central requests off a route, for example with `Unresolved::Central`. In production the framework's `TrustHosts` may reject the dotted host first; tests run with it off, so I could not confirm that.

**Direction:** strip one trailing dot before comparing, in `is_central_domain` and in `key_for_host`.

---

## Incomplete fixes from REVIEW.md

### F6: the cache isolation only exists after an opt-in, and only in memory

**Test:** `f6_incomplete_the_default_cache_store_keeps_framework_keys_apart`

An application that adds the provider and changes nothing else still uses the framework's default store (`memory`, `laravel-rust-core-0.1.2/src/config/cache.rs:58`). Inside tenant acme the test writes `password_reset:web:1`, the password broker's key, and tenant globex reads `acme's token`. The provider registers the `tenancy-memory` driver but does not make it the default or check for it at boot (`src/provider.rs:41-44`). The only store that can be wrapped is per-process memory, which does not work for password resets across more than one server process, and the `database` and `redis` stores a production application would use cannot be wrapped at all. REVIEW.md records that limitation, so "fixed" overstates it: in practice F6 is open for any real deployment. The boot check could at least refuse to boot in database-per-tenant mode when the default store is not a `TenantStore`, unless a config flag acknowledges it.

### F13: the check does nothing in single-database mode

**Test:** `f13_incomplete_a_job_built_in_a_spawned_task_is_not_central_in_single_database_mode`

`tenant_connection_in_use()` returns `None` unless the mode is `Database` (`src/connections.rs:194-205`), so in single-database mode `JobTenant::current()` inside `laravel::task::spawn` returns `Ok(None)` (`src/jobs.rs:112-120`) and the job is recorded as central. The job's `for_tenant()` calls then fail closed, but its unscoped queries run with no tenant. The direction under R2-1 (keep the scope's identity somewhere the framework's spawn carries) would close it.

### F3: see R2-3

The mitigation is bypassed by a table alias and by `insert_get_id`.

---

## Unverified suspicions

None of these has a test, so none is a finding.

- **Queued listeners, mail, notifications and broadcasts on a real worker.** They are framework-built jobs with no `JobTenant` field, so on a worker they would run with no tenant on the central connection. I verified the inline case (R2-1) and not the worker case. A listener can declare `middleware(event)`, so an event carrying a `JobTenant` could use `TenantAware`, but nothing documents that.
- **A stale lease after `tenants:drop-database`.** `TenantConnections::forget` removes an entry while leases may be active (`src/connections.rs:257-264`). If the tenant is entered again, the old lease's drop decrements the *new* entry's count (`:45-52`), so a connection in use could be evicted. It should fail closed.
- **Case-insensitive databases.** Keys keep their case, so `Acme` and `acme` are distinct tenants. On MySQL with case-insensitive database names, or with a case-insensitive collation on a database cache or a `tenant_id` column, they could meet. Not testable here.
- **Signed URLs with `HeaderResolver`.** Signatures cover the host and path (`laravel-rust-http-0.1.2/src/routing/signed.rs`), which binds them to a tenant under subdomain, domain and path resolution. With `HeaderResolver` the tenant is not in the URL, so a signed URL issued in one tenant should verify in another.
- **A tenant keyed `template`.** Its default connection name is `tenant_template`, the template connection, so it should be refused with `ConnectionNameTaken`. That is safe, but one signup key can never work.
- **Commands in single-database mode.** `tenants:migrate` would run the tenant set on the shared database, and `tenants:drop-database` does not check the mode.
- **Schema-qualified tables and `case` expressions in the write guard**, as noted in R2-3 and R2-5.

## Areas attacked and found sound

| Area | What was tried | Evidence |
|---|---|---|
| Inline jobs that follow the instructions | A job with `TenantAware` run by `dispatch_sync` inside a tenant scope | `sound_a_tenant_aware_job_run_inline_uses_the_tenants_connection` |
| Streaming from a cursor | A cursor built in the handler and streamed after the scope ended, against real tenant and central databases | `sound_a_cursor_started_in_the_handler_streams_the_tenants_rows` |
| Sessions across the central domain | A session started centrally replayed on a tenant, and the reverse, with the default cookie driver | `sound_a_session_does_not_cross_between_the_central_domain_and_a_tenant` |
| Host tricks | Case, lookalike suffixes, a host that only contains the central domain, nested subdomains, an empty label, a trailing dot, punycode | `sound_the_subdomain_resolver_ignores_host_tricks` |
| Keys | Empty, fullwidth and combining characters, NUL, `.`, `:`, `/`, space, quote, 65 bytes; case kept; a 64-byte key refused rather than truncated into another database name | `sound_keys_reject_unicode_and_length_tricks_and_keep_case` |
| `TenantStore` | A tenant keyed `central`, central keys that spell a tenant segment, a tenant keyed `tenant`, lock ownership replayed across tenants, flush from a tenant | `sound_tenant_store_segments_cannot_collide_or_share_locks` |
| `for_tenant()` filters | An `or` that matches every row, in `get`, `count` and `delete`; `first_or_create_for_tenant` with an `or` naming another tenant's row. The builder has no way to append an `or` at the top level (`db/builder.rs:500-514`) | `sound_or_conditions_cannot_widen_a_tenant_scoped_query` |
| Template URLs | `host`, `options` and `search_path` parameters apply to every tenant alike and `current_database()` is verified, so they cannot point one tenant at another's database | Source: `src/connections.rs:65-91`, `:231-253`, `:320-335` |
| Database manager | Every name is validated, then prefix-checked, before SQL is built; `exists` binds | Source: `src/database.rs:180-218` |
| Job payloads | `null`, a missing field, an invalid key and `{"central":false}` all fail to decode | Source: `src/jobs.rs:198-212` and its doc tests |
| Boot check | Compared against every framework config field that names a database connection (`core/config/*.rs`: session, cache store and lock, queue, failed jobs, batches, features, workflow). Nothing database-backed is missing. The gap is the cache *store*, not a connection: see F6 | Source |
| Auth layers | `TenantUsers` and `EnsureUserBelongsToTenant` read for null and empty tenants, central users and guest paths. `Some("")` never equals `None`, so an empty tenant fails closed | Source: `src/auth.rs:62-64`, `:123-149`, `:256-282`; existing `tests/auth_replay.rs` |

## Not tested, and why

- **Redis.** Neither the README nor `compose.yaml` describes a Redis instance, so none was used and none was touched. Redis sessions, cache and queues are untested.
- **MySQL, MariaDB and SQLite.** Only PostgreSQL was available under the database rules.
- **Session drivers other than `cookie`.** The database, file and Redis drivers were read, not run.
- **Production host checks.** `TrustHosts` is off in the `testing` environment, so its effect on R2-8 and on forwarded-host headers is unconfirmed.
- **Password reset and email verification end to end.** I read the broker's cache keys and the signed-URL code and did not drive the flows.
- **A real queue worker for R2-1's framework-built jobs.** Listed under unverified.
- **The advisory lock, migrations registered twice or renamed, a tenant dropped mid-run, and the console commands.** I read `src/migrations.rs` and `src/commands.rs` and found nothing new. I relied on the existing tests in `tests/database.rs` and `tests/commands.rs`, which pass, and added none.
- **Eviction races under load and multi-process behaviour.** The registry is per process; nothing here exercises two processes.

## Quality bar with `tests/review2.rs` added

All pass: `cargo fmt --check`, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo test --all-features` (review2: 7 passed, 14 ignored; every other suite unchanged), `cargo test --doc` (56 passed), and `cargo doc --no-deps --all-features` with warnings as errors.

## Database lists

Every connection was made as `tenancy_test`. Tests created and dropped only `tenancy_test_*` databases.

**Before the first run and after the last run (identical, 25 databases, none starting with `tenancy_test_`):**

```text
other_database
other_database
other_database
other_database
other_database
other_database
other_database
other_database
other_database
other_database
other_database
other_database
other_database
other_database
other_database
other_database
other_database
other_database
other_database
laravel
postgres
other_database
other_database
template0
template1
```

The two lists were compared with `diff` and are the same. This compares names only: as `tenancy_test` I could not inspect the contents of other databases, and the tests never connected to them.

---

## Status of fixes

Added by the package author after this review. The findings above are left as the reviewer wrote them.

| ID | Status | Commit |
|---|---|---|
| R2-1 | **Fixed (fails closed).** The scope is one value: key, the tenant's connection, and mode. Every tenant-scoped helper goes through `tenancy::checked_key()`, which fails with `ScopeConnectionMismatch` when the default connection isn't the scope's. Inline jobs and listeners still run on the central connection (that's the framework's fresh context), but `require_key`, `for_tenant` and `TenantRef::load` now error instead of reading central rows. The three R2-1 tests accept "tenant connection, or helpers fail closed", as the reviewer's comments state, and pass | item 1 |
| R2-6 | **Fixed in database-per-tenant mode.** `TenantStore` and `TenantCache` go through the same check, so a task that kept a tenant's connection but lost the key gets `TenantConnectionWithoutTenant` instead of the central segment | item 1 |
| F13 (incomplete) | Database-per-tenant mode is covered by the same check. **Single-database mode: recorded as a known limit of the experimental mode**, to be resolved by row-level security in 0.2. No alias connection was built | known limit |
| R2-2 | **Fixed with a wrapper.** `tenancy::stream(stream)` captures the scope and the request's context (with the tenant's connection) and re-enters both around every poll. The scope now holds its connection lease, so a streaming body keeps the connection registered. An unwrapped stream still runs centrally, which the README warns about prominently, and rule B refuses it on declared tenant tables. The R2-2 test uses the wrapper | item 3 |
| R2-3, R2-4, R2-5 | **Fixed: the guard is now an allowlist.** Inside a tenant scope, a write to a tenant table is allowed only when a model hook vouched for it (a one-use, per-task token), or when it's a mass update or delete whose `WHERE` has the current tenant's literal predicate (which `for_tenant()` now writes) as a top-level conjunct, with no top-level `OR` and no assignment to the tenant column. Everything else is refused: `insert_get_id`, aliased updates, raw SQL, `truncate` and CTE writes. Whitespace is normalised. R2-5 changed: a raw update that binds the tenant (`tenant_id = $2`) can't be verified, so the allowlist refuses it. The rewritten R2-5 test shows the same multi-line statement with the literal predicate allowed, and the bound one refused. `TenantUsers` vouches for its own password and remember-token writes, and `EnsureUserBelongsToTenant` rotates a mismatched user's token centrally | item 4 |
| Item 2 (central rule) | Rule A (default) refuses a declared tenant table on the central connection while a tenant scope is active; rule B (opt-in `CentralTableRule::Always`) refuses it always, except `shared_tables`. `tenants:doctor` lists same-named tables. Tests: `tests/central_rule.rs` | item 2 |
| R2-7 | **Fixed.** `BindSessionToTenant` fails with a `500` (`TenancyError::NoTenancyDecision`, naming the misordering) when neither `InitializeTenancy` nor `EnsureCentral` has run before it. A request without a decision has no package scope at all, so nothing else is needed to detect it. The R2-7 test now expects the `500` on login and replay | item 5 |
| R2-8 | **Fixed.** One function, `resolvers::normalize_host` (lowercase, strip the port and one trailing dot; IPv6 literals keep their brackets), is used by `SubdomainResolver`, `DomainResolver` and `TenancyConfig::is_central_domain`, which `PreventAccessFromCentralDomains`, `EnsureCentral` and `InitializeTenancy` all use. Configured central domains are normalised the same way. The reviewer's host-tricks test expected `acme.example.com.` to resolve nothing; it now resolves `acme`, the same host, and `acme.example.com..` was added as the trick that resolves nothing | item 6 |
| F6 (incomplete) | **Fixed.** In database-per-tenant mode the app refuses to boot (`SharedDefaultCacheStore`) unless the default cache store keeps tenants apart: a `tenancy-memory` or `tenancy-redis` store, `discard`, a failover of such stores, or a driver listed in `tenant_cache_drivers`. The opt-out is `allow_shared_default_cache`. The new `redis` feature adds a `tenancy-redis` driver: `TenantStore` over a package Redis store whose keys all carry a prefix and whose `flush` deletes only that prefix (SCAN + DEL), never `FLUSHDB`. The F6-incomplete test passes because every database-mode test app now defaults to a tenant store, and two boot tests cover the refusal and each way to pass. **The Redis test (`tests/redis_cache.rs`) was not run here: there is no Redis server on this machine.** It runs in CI (a `redis:8` service) and with `compose.yaml` | item 7 |
| Suspicion: queued listeners on a worker | **Confirmed, as described; behaves as documented.** On a real `database` worker, a framework-built queued listener runs with no tenant on the central connection. A listener that declares `middleware(event)` returning `TenantAware` runs as the event's tenant on its database. Mail and notifications weren't run on a worker. From the source: both render their message when queued (inside the scope), then push a framework delivery job (`Deliver`, `__Deliver<C>`) with no tenant and no middleware hook, so delivery runs centrally. The README now says prominently that they can't be made tenant-aware and must be sent from a `TenantAware` job, and `UPSTREAM_ISSUE.md` issue 5 asks for a hook. Test: `a_queued_listener_on_a_worker_runs_centrally_unless_it_uses_tenant_aware` (passes) | item 8 |
| Suspicion: stale lease after `forget` | **Confirmed hole.** A lease taken before `forget` (as `tenants:drop-database` does) and dropped after the tenant is entered again sets the new entry's count to 0, so a connection in use could be evicted. Ignored test: `connections::tests::a_lease_from_before_forget_does_not_release_the_new_entry`. **Fixed:** every registration gets a generation number (the registry's clock at registration), the lease records it, and `Lease::drop` releases only the registration it was taken on. The test is un-ignored | fixed after item 8 |
| Suspicion: case-insensitive databases | **Safe on PostgreSQL**: `Acme` and `acme` get distinct database and connection names, and each reads its own database. MySQL and case-insensitive collations weren't testable here. **Since closed by design:** keys are now lowercase-only (`[a-z0-9_-]{1,64}`), and an uppercase key is rejected, not folded, so two tenants can't differ only in case. Test: `uppercase_keys_are_rejected_not_folded` | item 8, then lowercase keys |
| Suspicion: signed URLs with `HeaderResolver` | **Confirmed hole.** A URL signed in tenant `acme` opens the same route as `globex` when the header says `globex`: the signature covers scheme, host, path and query, not headers. Ignored test: `a_signed_url_from_one_tenant_does_not_verify_in_another_with_header_resolver`. **Fixed:** `signed::signed_route` and `signed::temporary_signed_route` sign the tenant key into a `_tenant` query parameter, and `ValidateTenantSignature` checks the signature and rejects a missing or mismatched `_tenant` with `403` (and refuses to run if `_tenant` is in `signed_url_ignore`). The README warns that `HeaderResolver` trusts a client-supplied header and belongs behind authentication. The test is un-ignored and also covers an edited `_tenant` and a URL signed without one | fixed after item 8 |
| Suspicion: a tenant keyed `template` | **Safe, as predicted.** Refused with `ConnectionNameTaken { name: "tenant_template" }`; that key can never be entered. Test: `a_tenant_keyed_template_is_refused_with_connection_name_taken` (passes) | item 8 |
| Suspicion: commands in single-database mode | **Confirmed hole.** In single-database mode, `tenants:migrate --tenant=acme` runs the tenant migrations on the central (shared) connection, and the database commands don't check the mode. Ignored test: `database_commands_refuse_to_run_in_single_database_mode`. **Fixed:** `tenants:migrate`, `tenants:migrate:status`, `tenants:create-database` and `tenants:drop-database` fail with `RequiresDatabaseMode` (which names the mode) outside database-per-tenant mode. The test is un-ignored and covers all four | fixed after item 8 |
| Suspicion: schema-qualified tables and `case` in the guard | **Safe (fails closed).** A schema-qualified target is the same tenant table. A schema-qualified predicate isn't recognised, so it's refused (a false positive). `case` in `SET` doesn't hide `WHERE` or a tenant-column assignment. A predicate wrapped in `case`, `not`, `= false` or an `or` in parentheses isn't a top-level conjunct. Test: `single_guard::tests::schema_qualified_tables_and_case_expressions_fail_closed` (passes) | item 8 |
| F9 (from REVIEW.md) | **Fixed.** `tenants:drop-database` requires the finder to know the key, or an explicit `--orphan` for a prefixed database whose tenant is gone (refused for a known tenant). It never drops the central or template connection's database. The F9 test is un-ignored and also drops the orphan with `--orphan`; new tests cover `--orphan` on a known tenant and a prefixed central database | fixed after item 8 |
