# Adversarial review: laravel-rust-tenancy

Reviewed on 1st December 2026 at commit `cd2af12` (milestone 6), against `laravel-rust` 0.1.2.

The only goal was to find a way for one tenant to read, write or affect another tenant's data, or for tenant-scoped code to run with no tenant set. No file under `src/` was changed. The evidence is in [`tests/review.rs`](tests/review.rs).

**Conflict of interest:** this review was done by the same agent that wrote the package. I attacked it as an outsider would, and checked each "sound" claim with a test or a source reference rather than from memory. Still, an independent reviewer may find what I'm blind to. I formed these findings before re-reading NOTES.md. The overlap is listed at the end.

## How to run

```bash
TENANCY_TEST_DATABASE_URL=postgres://tenancy_test@127.0.0.1:5432/postgres cargo test --all-features --test review -- --include-ignored
```

- **Each finding** has a test marked `#[ignore = "REVIEW Fn: …"]`. The test asserts the *safe* behaviour, so it **fails** until the finding is fixed: 14 fail today. They're ignored so that the normal quality bar stays green. Use `-- --ignored` to run only them.
- **The four `sound_*` tests** check areas found sound, and pass.
- **Database safety:** every test ran as `tenancy_test` and only created or dropped `tenancy_test_*` databases. Herd's 25 original databases were identical before and after.

## Summary

| ID | Rating | Finding | Precondition |
|---|---|---|---|
| F1 | **Critical**, fixed for sessions (F1b open) | Sessions aren't bound to a tenant. A session from tenant A is accepted on tenant B, so a login carries across tenants | None. This is the default setup, and any mode is affected |
| F1b | **High**, fixed | Single-database mode: tenant A's user is accepted on tenant B through remember-me cookies, password login and API-token guards (`tests/auth_replay.rs`, 3 ignored tests) | Single database with a shared users table |
| F2 | **High**, fixed | A template URL with `?dbname=` sends every tenant to the template's database | The template URL uses the `dbname` query parameter |
| F3 | **High**, mitigated | Writes started from `for_tenant()`, and `Model::upsert`/`insert`, don't check the tenant column. Tenant B can overwrite tenant A's rows or move rows into A. The README presents `for_tenant()` as the safe path for these writes | Single-database mode. Code passes a tenant column value it didn't take from `require_key()`, or uses `upsert` |
| F4 | **High**, fixed | `database_prefix = ""` is accepted. It turns off the manager's guard and lets a tenant key name any database, including the central one | The prefix is configured empty |
| F5 | Medium, fixed | A job's `failed` hook and batch or chain callbacks run with no tenant, on the central connection | Tenant jobs use `failed`, or batches with callbacks |
| F6 | Medium, fixed | Framework features that use the plain cache share keys across tenants. Password reset tokens are keyed by user ID, and user IDs repeat across tenant databases | Database-per-tenant mode with Laravel's password broker, or any other framework cache use keyed by user ID |
| F7 | Medium, mitigated | `Model::first_or_create` searches every tenant's rows and can return another tenant's row | Single-database mode, and the condition matches another tenant's row |
| F8 | Medium, fixed | The connection registry reuses a registered name without checking which tenant it was registered for, so two tenants with the same `connection_name()` share a database | An overridden `connection_name()` that isn't one-to-one |
| F9 | Low | `tenants:drop-database` drops any prefixed database, even one no tenant owns | An operator typing a wrong key, or a non-tenant database that has the prefix |
| F10 | Low, fixed | A job payload without its `tenant` field decodes as a central job | A tampered payload, or a job struct that gained the field while jobs were queued |
| F11 | Low, fixed | A task from `tenancy::spawn` that outlives its scope holds no lease, so its connection can be evicted under it. It then fails closed | A detached `tenancy::spawn` task |
| F12 | Low, deferred to 0.2 | Relation queries filter by foreign key only, so a child row of another tenant attached to a parent is returned | A cross-tenant foreign key already exists, for example one written through F3 |
| F13 | Low, fixed | Inside a spawned task, `JobTenant::current()` records a central job, while the task's queries still go to the tenant's database | A job built inside `laravel::task::spawn` or a context-scoped `tokio::spawn` |

---

## Findings

### F1: Critical. Sessions are shared across tenants

**Test:** `f1_a_session_from_one_tenant_is_not_accepted_by_another`

A request to `acme.example.test/login` stores `"admin of acme"` in the session. Replaying acme's session cookie on `globex.example.test/whoami` returns `admin of acme` under globex's tenant scope.

**Why:**
- Session middleware (the `web` group) runs outside `InitializeTenancy`.
- The default session driver is `Cookie` (`core/config/session.rs:19`), encrypted with the single application `APP_KEY`.
- With the `database` driver, the boot check *requires* one central sessions table.
- Nothing records which tenant a session belongs to, or checks it.

**Impact, corrected after the follow-up in [`tests/auth_replay.rs`](tests/auth_replay.rs):**
- **Session data** (anything an application stores in the session) crossed tenants in every mode.
- **Database per tenant, authentication:** my original claim that an attacker "becomes user 1 of the victim tenant" was **wrong**. Laravel's session guard stores `{id, fingerprint}`, where the fingerprint is an HMAC of the user's password hash (`laravel-rust-http/src/auth/guard.rs:653`, `:837`). Tenant B's user 1 has a different hash, so a replayed session resolves to a guest, even without `BindSessionToTenant`. Remember-me cookies are checked against the user's own remember token (`guard.rs:712`) and are rejected too. API tokens live in each tenant's database.
- **Single database, authentication:** the users table is shared, so tenant A's user is the same row on every host. Session replay is now rejected by `BindSessionToTenant`. But three paths **still log tenant A's user in on tenant B's host**, because the user lookup isn't tenant-scoped:
  1. a remember-me cookie, which starts a fresh session bound to B and then logs in from the cookie
  2. a password login on B's host
  3. an application API-token guard

  These are recorded as F1b.

**F1b fixed** with two layers:
- `TenantUsers<P>` wraps the user provider. Logins search only the current tenant's users, and session or remember-me IDs resolve only to the current tenant's users.
- `EnsureUserBelongsToTenant::<U>` runs after any guard (session, remember-me, or `Authenticate::via` request guards), and logs out, invalidates and returns 403 on a mismatch.

The three tests are un-ignored and pass. New tests cover the same email in two tenants (each user signs in to their own tenant only), and the middleware alone rejecting a replayed remember-me cookie.

Browsers keep host-only cookies apart, but an attacker controls their own browser and can copy the cookie.

**Fixed:** `BindSessionToTenant` middleware. The test now asserts that the replay is rejected with 403, that the session is invalidated, and that the session still works on its own tenant.

**Original direction:** bind the session to its tenant. For example, `InitializeTenancy` stores the tenant key in the session on first use and rejects (and regenerates) a session whose stored key differs. Alternatively, scope the session cookie name or ID by tenant. Document that an application must also check that the authenticated user belongs to the current tenant.

### F2: High. `?dbname=` in the template URL overrides the tenant database

**Test:** `f2_a_tenant_connects_to_its_own_database_even_with_dbname_in_the_template`

**Evidence:** `current_database()` inside the tenant's scope returned `tenancy_test_dbn_tpl_…` (the template's database) instead of `tenancy_test_dbn_a_…`.

**Why:** `connections::with_database` rewrites only the URL **path**. sqlx applies the `dbname` query parameter after the path (`sqlx-postgres-0.9.1/src/options/parse.rs:83`), so it wins. Every tenant registered from that template shares one database, with no error.

`host`, `user` and `options` query parameters are kept as they are too. That's intended, but `options=-c search_path=…` could also point tenants at shared schemas.

**Fixed:** a template URL with a `dbname` query parameter (in any case, or percent-encoded) is refused with `UnsupportedTemplate`. Every new tenant connection is also connected once before it's registered, and refused with `DatabaseMismatch` unless `current_database()` (or MySQL's `DATABASE()`) is the tenant's database. `verify_tenant_database` turns that off, for tests without a server only. The F2 test now asserts the refusal, and `a_new_tenant_connection_is_verified_once_before_registration` checks that the verification runs exactly once.

### F3: High. Writes from `for_tenant()`, and upserts, bypass the tenant column

**Tests:** `f3_a_scoped_mass_update_cannot_move_rows_into_another_tenant`, `f3_an_upsert_inside_tenant_b_cannot_overwrite_tenant_as_row`

**Evidence:**
- Inside tenant B, `Post::for_tenant()?.filter(..).update().tenant_id("tenant_a")` returned `Ok(1)`. B's row moved into tenant A, where A's scoped queries now return content B wrote.
- Inside tenant B, `Post::upsert([row!(Post { tenant_id: "tenant_a", slug: "hello", .. })], [tenant_id, slug], [title])` returned `Ok(1)` and overwrote **A's** post title.

**Why:** model hooks run only for single-model writes (`database/model/lifecycle.rs:50`). `for_tenant()` adds a `WHERE` clause, which constrains *which rows match*, not *which values are written*. `insert` and `upsert` have no `WHERE` at all. The README and `models.rs` docs say query-level writes should "start from `TenantModel::for_tenant`, which filters them to the current tenant", which is misleading for `update` (setting the tenant column), `insert` and `upsert`.

The first attempt at the mass-update test was blocked by the `(tenant_id, slug)` unique index, which is incidental protection only.

**Mitigated:**
- In single-database mode, a `before_executing` guard refuses, inside a tenant scope, the writes whose values can't be checked on tables registered by `belongs_to_tenant!`: mass updates that set the tenant column, upserts, and bulk inserts. Bound values aren't visible to the hook, so the guard judges the SQL's shape; a model `create` (`… returning *`) is allowed because its hooks check it.
- New scoped helpers: `insert_for_tenant`, `upsert_for_tenant`, `first_or_create_for_tenant` and `update_or_create_for_tenant`.
- The README's claim about `for_tenant()` is corrected, and single-database mode is marked experimental until row-level security in 0.2.
- Both F3 tests now assert the guard's `UncheckedTenantWrite`, and `scoped_helpers_and_the_write_guard` covers the helpers.

### F4: High (requires configuration). An empty `database_prefix` disables the guard

**Test:** `f4_an_empty_prefix_is_refused`

**Evidence:**
- `PostgresDatabaseManager::from_config()` with `database_prefix = ""` has no restriction, and `drop("postgres")` went past the guard. The admin connection pointed at a closed port, so nothing reached a server.
- `tenancy::run` for a tenant whose key equals the central database's name registered a connection to that database.

**Why:**
- `check_database_prefix` accepts `""`, and `from_config` deliberately skips the restriction for an empty prefix (`database.rs`).
- `database_name(key)` is then just the key.
- Tenant keys often come from signup forms (subdomains), so a tenant called `laravel`, `postgres` or `app` gets the central database, and `tenants:drop-database` can drop it.

**Fixed:**
- In database-per-tenant mode, an empty `database_prefix` fails boot with `EmptyDatabasePrefix`.
- `PostgresDatabaseManager::from_config` always restricts to the prefix, and fails when it's empty.
- A tenant whose database name equals the central connection's database is refused with `TenantIsCentral` before registration. The central database is read the way SQLx reads it, so `?dbname=` on the central URL counts.
- Tests: `f4_an_empty_prefix_refuses_to_boot`, `f4_a_tenant_whose_database_is_the_central_one_is_refused` and `f4_the_central_database_is_read_the_way_the_driver_reads_it`.

### F5: Medium. `failed` hooks and batch or chain callbacks run outside the tenant

**Test:** `f5_failed_hooks_and_batch_callbacks_run_as_the_tenant`

**Evidence:** with a real `database` queue worker:
- `handle` and the batch's job ran as the tenant, on its database.
- `failed` and the batch's `then` callback ran with `current_key() == None`, on the **central** database (`postgres`).

**Why:** Laravel doesn't wrap `Job::failed` in job middleware (the framework's middleware docs say so). The `Callback` trait (`then`, `catch`, `finally`) has no middleware hook at all (`queue/queue/callback.rs`). `TenantAware` therefore can't reach them.

Tenant helpers fail closed (`NoTenant`). Raw queries, and models in database-per-tenant mode, **silently use the central database**: a `failed` hook that marks a tenant's invoice as failed writes to central.

**Fixed:** `JobTenant::scope(&finder, future)` re-enters the stored tenant, or runs centrally for a central job, inside `failed` and callbacks. The README documents the pattern, and upstream issue 4 asks for middleware around both. The F5 test uses the helper and passes: all four steps run as the tenant, on its database.

### F6: Medium. Framework features keyed by user ID share the plain cache

**Test:** `f6_framework_cache_entries_are_not_visible_across_tenants`

The test writes `password_reset:web:1` to the default store inside tenant A, and reads it back inside tenant B.

**Why:** `laravel::auth` password resets use the **default cache store** with key `password_reset:web:{user_id}` (`laravel-rust/src/auth/passwords.rs:116`, `:290`). In database-per-tenant mode, user 1 exists in many tenants. Then:
- A reset request in tenant B **overwrites or consumes** user 1's pending reset in tenant A.
- The resend window (`passwords.rs:190`) suppresses B's reset email when A's user 1 requested one recently.

A token can't be used across tenants unless the email also matches, because it's signed over `token + email`. Any other framework or app feature that uses the plain cache with per-tenant IDs has the same collision. `TenantCache` only helps code that uses it.

**Fixed:** `TenantStore<S>` is a cache `Store` that segments every key and lock name by the current tenant at call time (`central:` outside a tenant). The package registers it over `MemoryStore` as `tenancy-memory`. With it as the default store, tests show password-reset keys, framework locks, the rate limiter and HTTP `Throttle` are all isolated per tenant, and a tenant can't flush the shared store.

**Limitation:** the built-in `database` and `redis` stores can't be wrapped in 0.1.2 (upstream issue 3). `TenantCache` stays as an explicit wrapper for those.

### F7: Medium. `first_or_create` returns another tenant's row

**Test:** `f7_first_or_create_never_returns_another_tenants_row`

**Evidence:** inside tenant B, `Post::first_or_create(Post::id.eq(1), ..)` returned tenant A's post (`"A secret"`).

**Why:** `__first_or_create` uses the unscoped `__query::<M>()` (`database/model/write.rs:557`). This is the same class as `query()` and `find()`, which are documented as unscoped, but it's surprising for a "write" API, and conditions on non-key columns (slug, email) easily match another tenant's row.

`update_or_create` is safe: it updates through the instance hooks (see the sound checks).

**Mitigated:** `first_or_create_for_tenant` and `update_or_create_for_tenant` add the tenant condition. The framework's own `first_or_create` stays unscoped, like `find`, and is documented as such. The F7 test now uses the helper: B gets a new row of its own, and A's row is untouched.

### F8: Medium. A registered connection name is reused regardless of tenant

**Test:** `f8_two_tenants_never_share_a_registered_connection`

**Evidence:** a `Tenant` whose `connection_name()` lowercases the key. Tenant `acme` was routed to `…/tenancy_test_Acme`, tenant `Acme`'s database.

**Why:** `TenantConnections::enter` reuses an existing entry by name without recording or checking its key or database. The taken-name check also looks only at *configured* connections (`laravel::config().database.connections`), not connections an application registered at runtime.

**Fixed:** each registry entry records its tenant key and database. A second tenant asking for the same connection name is refused with `ConnectionNameConflict`, and the registered connection is left unchanged. A name already registered with the database manager by anything else, such as application code at runtime, is refused with `ConnectionNameTaken`. The final check and the registration happen under one lock. Tests: `f8_two_tenants_never_share_a_registered_connection` and `f8_a_connection_registered_at_runtime_cannot_be_taken_over`.

### F9: Low. `tenants:drop-database` doesn't require a known tenant

**Test:** `f9_drop_database_refuses_a_key_that_is_not_a_tenant`

The finder knows no tenants, yet `tenants:drop-database --tenant=rv_notatenant --force` dropped `tenancy_test_rv_notatenant_…`. Any database that has the prefix can be dropped, for example a template database named `tenant_template`.

**Direction:** require the finder to know the key, or require an extra `--orphan` flag. Refuse names that equal the template's or central connection's database.

### F10: Low. A payload missing its `tenant` field runs centrally

**Test:** `f10_a_missing_tenant_field_is_rejected`

The `Queueable` derive decodes a missing field from `null` (`queue/queue/queueable.rs:453`), and `JobTenant` accepts `null` as central. A tampered payload, or a job that gained the field while old jobs were queued, runs centrally. Anyone who can write the jobs table can already pick any tenant, so this matters mostly for schema changes.

**Fixed:** a central job is stored as `{"central":true}`, and a tenant job as its key. `null` fails to deserialise, and so does a missing field, which the `Queueable` derive decodes as `null`. This deviates from "explicit `null` means central": the derive can't tell a missing field from an explicit `null`, so `null` can't mean central if a missing field is to fail. Payloads queued before this change with `null` will fail, which is acceptable for an unreleased package.

### F11: Low. `tenancy::spawn` tasks don't hold a connection lease

**Test:** `f11_a_spawned_task_keeps_its_tenant_connection_after_the_scope_ends`

**Evidence:** with a cache size of 1, a detached task spawned in tenant `a`'s scope failed with ``database connection `tenant_a` isn't defined`` after another tenant evicted `a`. It fails closed, with no leak, but it breaks the documented pattern.

**Fixed** as a side effect of REVIEW-2 item 3: the tenant scope now owns the connection lease, so a task from `tenancy::spawn` (and a body from `tenancy::stream`) keeps the connection registered for as long as it runs. The test is no longer ignored.

### F12: Low. Relations aren't tenant-scoped

**Test:** `f12_a_relation_only_returns_the_current_tenants_children`

**Evidence:** tenant A's `post.comments()` returned tenant B's comment that points at A's post.

This needs a cross-tenant foreign key to exist already (for example through F3, or raw SQL), so it's defence in depth. Eager loading (`with(Post::comments)`) uses the same relation definition. That was read in source, not tested separately.

**Deferred to 0.2:** relations and eager loads can't be scoped without global scopes or row-level security. The README documents composite foreign keys `(tenant_id, post_id)` as a defence. The test stays ignored, with its reason updated.

### F13: Low. Jobs built in a spawned task are recorded as central

**Test:** `f13_a_job_built_in_a_spawned_task_keeps_the_tenant`

`Context::scope` re-applies the database default captured with the context (`core/context/mod.rs:254`). So `laravel::task::spawn`, or a `tokio::spawn(context.scope(..))` started inside a tenant scope, keeps the **tenant's database** but loses the **tenant key**. `JobTenant::current()` there records a central job, which then writes to central. `JobTenant::require()` fails closed.

**Fixed:** `JobTenant::current()` is now fallible. When no tenant key is in scope but the default connection reaches a tenant's database (prefixed and not central, read from the connection's configuration), it fails with `TenantConnectionWithoutTenant` instead of recording a central job. The test also checks that `tenancy::spawn` keeps the tenant, and that central code still records central jobs.

---

## Areas attacked and found sound

| Area | What was tried | Evidence |
|---|---|---|
| Scope nesting | `run(A) → central → run(B)`, checking the connection name and key at each level, and after | `sound_run_inside_central_inside_run_switches_and_restores_connections` |
| Panics, early returns, cancellation | `central` and `run` restoring scope and context label after a panic, `?` return, or a dropped future (timeout) | `tests/scope.rs` (4 tests), plus the `Lease` drop on unwind |
| Concurrency | Interleaved `run`s in one task; concurrent HTTP requests against two real tenant databases | `tests/scope.rs`, `tests/database.rs`, `tests/http.rs` |
| Raw `tokio::spawn` and `laravel::task::spawn` | Without a context, there's no database at all. With the context, the task keeps the tenant's database but has no key, so helpers fail closed and no query can reach *another* tenant | `sound_spawned_tasks_stay_on_the_tenant_database_without_the_key` (and F13) |
| Registering the same tenant concurrently | `enter` checks and registers under one mutex with no `await`, so two requests can't both register | Source, `connections.rs` |
| Evicting in-use connections | Entries with active leases are never evicted, and eviction closes pools | `tests/registry.rs`, `tests/database.rs` (`pg_stat_activity`) |
| A key colliding with a configured connection | `connection_name() == "central"` is refused before registration | `tests/registry.rs` (runtime-registered names: see F8) |
| Names reaching SQL | Every `CREATE`/`DROP` validates `[A-Za-z0-9_-]{1,63}` before formatting, then checks the prefix. `exists` binds the name | `database.rs`, `tests/registry.rs` |
| The prefix guard (non-empty) | Names outside the prefix are refused before any SQL, and an empty restriction is refused | `tests/registry.rs` (empty *config* prefix: F4) |
| Instance writes | Cross-tenant `update`, `delete`, `increment`, `destroy`, `update_or_create`, and moving a row's tenant, are all refused. A no-op update writes nothing | `sound_instance_writes_through_other_apis_are_still_refused`, `tests/single.rs` |
| Route binding | Laravel's binding leaks across tenants (documented). `TenantBound` returns 404 | `tests/single.rs` |
| Tampered job keys | An invalid key fails to deserialise. A valid key needs write access to the jobs table, which is out of scope | `jobs.rs` doc tests |
| Retries, jobs from `central()`, concurrent dispatch | Retries keep the tenant. `central()` with `current()` records a central job, and `require()` refuses. Two tenants dispatching concurrently from one request keep their own tenant | `tests/jobs.rs` |
| `TenantCache` separator | Tenant keys can't contain `:`, so `tenant:{key}:{anything}` can't collide between tenants. Locks and rate-limit keys are prefixed too | `sound_cache_prefixes_cannot_collide`, `tests/cache.rs` |
| Boot check coverage | Every framework fallback to the default connection was traced: sessions, cache database stores (the lock connection falls back to the store's), database queue connections, failed jobs, batches, feature flags and workflows. All are checked. Validation rules and `PreventStaleDatabaseReads` *should* follow the tenant. Redis has its own default connection, unaffected by `using_connection` | `grep` across all `laravel-rust-*-0.1.2` crates, `tests/registry.rs` |

## Noted but not demonstrated

- **`forget` and `enter` race:** `TenantConnections::forget` releases the registry lock before `disconnect` and `remove_connection`. A concurrent `enter` for the same name in that window would be unregistered right after registering. It fails closed, with "connection isn't defined". Not reproduced.
- **`HeaderResolver` trusts the client:** this is documented. An application must authorise access to the named tenant. It's the same root issue as F1's "check the user belongs to the tenant".
- **HTTP `Throttle` isn't tenant-aware:** already documented in the README.

## Compared with NOTES.md (read after forming the findings above)

- **Already documented:** the model-field reload problem in jobs (milestone 5, now addressed by `TenantRef`), `Throttle`, and the general `tokio::spawn` caveat, of which F13 is a consequence.
- **New:** F1–F12 aren't recorded in NOTES.md. F3 contradicts a statement in the README and `models.rs` docs. F5 was implied by a framework doc line ("middleware don't wrap the job's `failed` hook") but never recorded as a tenancy risk.
