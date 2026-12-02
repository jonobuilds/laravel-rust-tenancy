# Third review: laravel-rust-tenancy

Reviewed on 1st December 2026 at commit `74cf7e9`, against `laravel-rust` 0.1.2, by a reviewer who did not write the package. Nothing under `src/` was changed and nothing was committed. The evidence is in [`tests/review3.rs`](tests/review3.rs).

The scope was the code added or changed in response to REVIEW.md and REVIEW-2.md: commit `b86859f` (which added REVIEW-2.md together with the first fix) and the 18 commits after it. The question was the same as before: can one tenant read, write or affect another tenant's data, can tenant-scoped code run with no tenant or the wrong one, and are any of the fixes incomplete or bypassable.

## Verdict

**Database-per-tenant mode is safe to publish as a beta.** I found no critical or high finding in it. The unified scope and `checked_key()` held against nested scopes, forced connection mismatches in both directions and `central` inside a mismatch. `tenancy::stream`, the lease generations, the connection registry, tenant-bound signed URLs, lowercase-only keys and host normalisation all held too. The two findings in this mode are low: the central-connection rule, which the README already calls a backstop, misses some ways of naming a table in raw SQL (R3-4), and a `for_tenant()` builder that is awaited after its scope reads the central database (R3-5). **The "experimental" label on single-database mode is accurate, but the README's description of the write guard is too generous.** The allowlist is a real improvement: I could not get past it with the query builder alone. But it still fails open in three ways the README does not admit to. A password change through `TenantUsers` leaves a spare write token that lets the next unchecked update of `users` through (R3-1, medium). The model hooks vouch for a row they never looked at (R3-2). And "raw SQL is refused" is not true for several ordinary spellings (R3-3). None of that should block a release that keeps the experimental warning, but the README should say plainly that the guard is best effort and is not a boundary against raw SQL.

## How to run

```bash
export TENANCY_TEST_DATABASE_URL=postgres://tenancy_test@127.0.0.1:5432/postgres
cargo test --all-features --test review3                 # 8 sound_* tests pass, 8 ignored
cargo test --all-features --test review3 -- --ignored    # the 8 finding tests, all fail
```

Each ignored test asserts the safe behaviour, so it fails today, and its panic message states what happened instead.

## Summary

| ID | Severity | Finding | Mode |
|---|---|---|---|
| R3-1 | Medium | After a password change (or email verification) through `TenantUsers`, a spare write token stays in the scope. The next `UPDATE` on `users` in that request passes the guard unchecked. Tenant B rewrote tenant A's user | Single database |
| R3-2 | Low | The model hooks check the instance's tenant column, and the statement filters by primary key only. An instance whose `id` is reassigned updates or deletes another tenant's row | Single database |
| R3-3 | Low | Raw SQL passes the allowlist: `UPDATE ONLY` / `DELETE FROM ONLY`, a tenant predicate inside a comment, and a row assignment that sets the tenant column | Single database |
| R3-4 | Low | The central-connection rule misses a tenant table in a comma list, after `ONLY`, with no space after `FROM`, or written `notes*` | Database per tenant |
| R3-5 | Low | A `for_tenant()` builder awaited after its scope has ended reads the central database | Database per tenant |

No critical or high finding: nothing crosses tenants with default configuration, and nothing in database-per-tenant mode crosses tenants through ordinary application code.

---

## Findings

### R3-1: Medium. `TenantUsers` leaves a write token behind

**Test:** `r3_1_a_password_change_leaves_no_write_token_behind`

**Evidence:** a single-database application uses `TenantUsers<model::Users<User>>`, with `User` declared by `belongs_to_tenant!`, as the README directs. Inside tenant B's request:

- `db::table("users").filter(col("id").eq(1)).update(values! { email: … })`, where user 1 is tenant A's, is refused with `UncheckedTenantWrite`. This is the control, and it holds.
- The same update, run after `auth.update_password(..)` in the same request, returned `Ok(1)`. Tenant A's user now has the email tenant B chose.

**Why:**

- `TenantUsers::update_password` and `mark_email_as_verified` call `vouch_for_write`, which leaves an `Update` token for the `users` table (`src/auth.rs:152-160`, `:176-185`, `:205-218`).
- The framework's `model::Users` implements both with `save` (`laravel-rust-0.1.2/src/model/users.rs:123-128`, `:142-153`), and `save` runs the model's `updating` hook (`laravel-rust-database-0.1.2/src/model/update.rs:469`). With `belongs_to_tenant!`, that hook is `tenant_updating`, which leaves a second token (`src/models.rs:154-162`).
- One `UPDATE` runs and consumes one token (`src/tenancy.rs:341-354`). The other stays in the scope until the request ends, and the guard hands it to the next `UPDATE` on `users` from the same task, whatever that statement is (`src/single_guard.rs:105-108`).
- `update_remember_token` is not affected: the framework writes it with a bare builder update and no hook (`users.rs:130-140`), so one token is left and one is consumed.

The same thing happens whenever a hook vouches and no statement follows: `save` returns early when the hook undoes the change (`update.rs:470-472`), and an application hook that calls `tenant_creating` and then fails for its own reasons leaves an `Insert` token.

**Who is affected:** a single-database application where one request changes a password or verifies an email and then runs an update on the users table that the guard should have caught. The second write is an application bug. Catching that bug is the guard's whole job, and here it doesn't.

**Direction:** make the token belong to a statement, not to a scope. For example, `vouch_for_write` should not add a token when the model has hooks that will add their own, or the guard should clear every token for the task when a query on another table, or a second query on the same table, runs. Better, drop tokens and have single-model writes carry the tenant predicate (see R3-2).

### R3-2: Low. The hooks vouch for a row they never looked at

**Tests:** `r3_2_a_model_with_a_reassigned_key_cannot_delete_another_tenants_row`, `r3_2_a_model_with_a_reassigned_key_cannot_update_another_tenants_row`

**Evidence:** inside tenant B, the test loads B's own post, sets `post.id = 1` (tenant A's post), and calls `delete()`. It returned `Ok(())` and tenant A's post was gone. The same instance with `update().title("Defaced by B")` rewrote tenant A's title.

**Why:** `tenant_updating` and `tenant_deleting` compare `self.row_tenant()`, the value in memory, with the scope, then leave a token (`src/models.rs:154-173`). The framework's statement is `… WHERE id = $1` with the instance's key (`laravel-rust-database-0.1.2/src/model/update.rs:495`, `model/write.rs:514-520`). Nothing ties the key to the tenant, and the token tells the guard not to look.

**How far it goes:** models have a hidden `__connection` field and don't implement `Deserialize`, so an instance can't be built from a struct literal or a request body. The route is a loaded instance whose public key field is assigned, as in `post.id = input.id`. That is a developer error, and the README does not warn against it.

**Direction:** inside a tenant scope, refuse a hook-vouched update or delete unless its `WHERE` also has the tenant's literal predicate, and have the package's hooks or a `TenantModel` helper add it. Until then, document that a model's key must never be assigned.

### R3-3: Low. Raw SQL that the allowlist lets through

**Tests:** `r3_3_the_write_guard_reads_only_in_updates_and_deletes`, `r3_3_a_predicate_inside_a_comment_does_not_scope_a_delete`, `r3_3_a_row_assignment_cannot_set_the_tenant_column`

**Evidence, all inside tenant B's scope:**

- `UPDATE ONLY posts SET tenant_id = 'tenant_b', title = 'taken' WHERE id = 1` returned `Ok`. Tenant A's post became B's. `DELETE FROM ONLY posts WHERE tenant_id = 'tenant_a'` also returned `Ok`.
- `DELETE FROM posts WHERE true /* and posts.tenant_id = 'tenant_b' and */` returned `Ok` and left the table empty.
- `UPDATE posts SET (title, tenant_id) = ('planted by B', 'tenant_a') WHERE posts.tenant_id = 'tenant_b'` returned `Ok`. B's post is now in tenant A.

**Why:**

- `referenced_tables` skips the word `only` after `update` and `from`, and reads the following name only for `truncate` (`src/sql.rs:49-65`). The guard then sees no tenant table and returns early (`src/single_guard.rs:60-62`). `target_table` does handle `only`, but it is never reached.
- `top_level_find` tracks quotes and parentheses, not comments (`src/single_guard.rs:197-216`), so `is_scoped` accepts a predicate that the database never evaluates (`:246-275`). Dollar-quoted strings and `E'…\'…'` escapes are not tracked either; I did not test those.
- `assigns_column` splits `SET` on top-level commas and takes the text before `=` as one column name (`src/single_guard.rs:231-240`). A parenthesised column list is one "name" that never equals the tenant column.

Other spellings that `referenced_tables` cannot read by construction, which I did not test in this mode: `posts*`, a comment between keyword and table (`update/**/posts`), and no space after the keyword (`FROM"posts"`). R3-4 shows three of the same shapes passing the central rule, which uses the same function.

**How far it goes:** all of these need raw SQL. With the query builder I could not get a write past the guard: `sound_awkward_keys_scope_their_own_rows_only` covers scoped mass writes, and a builder made for one tenant is refused in another's scope. The README says raw SQL is refused "that binds the tenant instead of spelling it out", which reads as if spelling it out makes raw SQL safe. It doesn't.

**Direction:** treat a statement the reader can't fully tokenise as unknown: refuse any statement in a tenant scope that contains `--`, `/*`, `$$`, `only`, or a `set (`, on any table, or tokenise properly. Decide whether a table is involved by searching for the registered name as a word anywhere in the statement, not by position after a keyword. Say in the README that the guard is not a boundary against raw SQL.

### R3-4: Low. The central-connection rule misses some table references

**Test:** `r3_4_the_central_rule_sees_every_way_to_name_a_table`

**Evidence:** inside a tenant scope, on the central connection, `SELECT body FROM notes` is refused with `TenantTableOnCentral`. These four each read `central secret`:

- `SELECT body FROM (SELECT 1) AS one, notes`
- `SELECT body FROM ONLY notes`
- `SELECT body FROM"notes"`
- `SELECT body FROM notes*`

**Why:** the rule uses `referenced_tables` (`src/central_guard.rs:52`), which only takes the token directly after `from`, `join`, `into`, `update` or `table` (`src/sql.rs:49-58`). The second table of a comma join is never looked at.

**How far it goes:** the rule is documented as a backstop behind the scope check, and these are raw SQL. It matters where the backstop is the only layer: a plain raw query in an inline job, or in an unwrapped stream under rule B.

**Direction:** as for R3-3, match the declared table names as words anywhere in the statement. False positives (a column or alias with a tenant table's name) are the safe side for this rule.

### R3-5: Low. `for_tenant()` is a check, not a binding

**Test:** `r3_5_a_for_tenant_query_never_reads_the_central_database`

**Evidence:** `Note::for_tenant()` was called inside a tenant scope and the builder was awaited after the scope ended. It read `central secret`. No error was raised.

**Why:** in database-per-tenant mode `for_tenant()` calls `require_key()` and returns the unscoped builder (`src/models.rs:78-81`). The builder resolves its connection when it runs. Rule A doesn't apply, because no tenant scope is active by then.

**Who is affected:** code that builds a query in a handler and runs it somewhere else: an unwrapped stream body, a `tokio::spawn`, or inside `tenancy::central`. The README warns about unwrapped streams, but a developer who used `for_tenant()` has reason to think the query is safe. This is the time-of-check, time-of-use gap in the scope check. Within one scope there is none: the check and the query run on the same task with the same task-local connection (`sound_nested_scopes_and_mismatches_fail_closed`).

**Direction:** in database-per-tenant mode, pin the builder to the scope's connection in `for_tenant()` (the framework's builder takes a connection), so a late query either reaches the tenant's database or fails because the connection has been evicted.

---

## Fixes from the earlier reviews that are incomplete or bypassable

| Fix | State |
|---|---|
| R2-3, R2-4, R2-5 (the allowlist) | **Bypassable** with raw SQL (R3-3) and through its own token mechanism (R3-1, R3-2). Sound against the query builder |
| F1b (`TenantUsers` vouching for its writes) | **Incomplete:** it vouches twice for password and verification updates (R3-1) |
| Item 2 (central-connection rule) | **Bypassable** with raw SQL (R3-4). The by-name limit (a second connection to the central database isn't watched) is documented in the README and NOTES.md, so it is not listed as a finding |
| R2-1, R2-6 (unified scope) | Holds. The remaining gap is a builder that outlives its scope (R3-5) |
| R2-2 (`tenancy::stream`) | Holds |
| R2-7, R2-8, F6, F9, F13 (database mode), lease generations, signed URLs, lowercase keys, mode checks on commands | Hold, by test or by reading. See below |

## Unverified suspicions

None of these has a test, so none is a finding.

- **`tenants:drop-database` and a central database with no name in its URL.** The protection compares the target with `database_of(central)` (`src/commands.rs:362-371`, `src/connections.rs:218-238`). For a URL with no path, such as `postgres://tenant_app@host`, that is `None`, while the server uses the user name as the database. A central database whose name is the prefix plus a valid key would then not be protected from `--orphan`, and `enter` would not raise `TenantIsCentral`. PostgreSQL refuses to drop the database the session is connected to, which may save it. I could not set this up as `tenancy_test`.
- **`tenants:doctor` and mixed-case table names.** It lower-cases the declared name and asks `to_regclass` (`src/commands.rs:446-452`). A central table created as `"Notes"` would not be found, so the overlap would not be reported.
- **Dollar-quoted and escape strings in the guard.** As in R3-3.
- **Native SQLx queries.** The framework says they don't call `before_executing`. An application that reaches `laravel::db::sqlx` directly bypasses both guards. That is the framework's design, but the README doesn't mention it.
- **A tenant store as default, and framework features that write in one scope and read in another.** Queue debounce and the SQS payload overflow use the default cache store (`laravel-rust-queue-0.1.2/src/queue/debounce.rs:57`, `sqs.rs:289`). A dispatch inside a tenant scope writes to the tenant's segment and the worker reads the central one. That should fail safely (a missing payload or no debounce), not leak.
- **A negative expiry.** `temporary_signed_route(handler, (-60).seconds(), …)` produced a link that still worked. This looks like the framework's handling of a negative span, not the package's. An expiry given as a past timestamp is refused (`sound_a_tenant_signed_url_cannot_be_moved_to_another_tenant`).

## Areas attacked and found sound

| Area | What was tried | Evidence |
|---|---|---|
| Unified scope and `checked_key()` | `run` in `central` in `run`; the central connection forced under a tenant key; another tenant's connection under a tenant key; a tenant's connection under `central` and under no scope; `central` inside a mismatch, and the mismatch afterwards. `require_key`, `for_tenant`, `JobTenant::current` all refuse | `sound_nested_scopes_and_mismatches_fail_closed` |
| `tenancy::stream` | Polled after the scope ended, inside another tenant's scope, inside `central`, and on a task that never had the scope; dropped mid-poll; made inside `central` within a tenant scope | `sound_a_tenant_stream_keeps_its_scope_wherever_it_is_polled`. From source: the context is captured with its database defaults at creation (`laravel-rust-core-0.1.2/src/context/mod.rs:208-213`), and each poll builds and drops its own scope (`src/tenancy.rs:445-461`) |
| Registry and leases | Two tenants claiming one connection name, registering concurrently and one after the other. Read: `forget` against a concurrent `enter`, eviction under the lock, generations taken from a clock that only increases | `sound_one_connection_name_never_serves_two_tenants`; source `src/connections.rs:71-136`, `:265-275` |
| Inlined tenant-key literal | Keys `or`, `and`, `null`, `-`, `--`, `-1`, `0`, `select`, `x--y` and 64 characters: each scoped update touches one row. A builder made for tenant A is refused in tenant B's scope. The literal is built only from a `TenantKey` (`src/models.rs:525-554`) | `sound_awkward_keys_scope_their_own_rows_only` |
| Keys in database and connection names | A leading hyphen, digits only and a reserved word each reach exactly their own database. A 64-byte key is refused, not truncated | `sound_awkward_keys_reach_their_own_database`, `sound_uppercase_keys_are_rejected_at_every_entry_point` |
| Lowercase-only keys | Header, path (plain and percent-encoded), job payload, `Tenant::tenant_key`, `TenantKey::parse`. Console arguments are parsed with `TenantKey::parse` (`src/commands.rs:59`, `:356`). A host is folded to lower case, which is correct for DNS names | `sound_uppercase_keys_are_rejected_at_every_entry_point` |
| Signed URLs | With `HeaderResolver`: the URL unchanged under another tenant; a second `_tenant` before, after and after the signature; `_tenant` edited, percent-encoded, duplicated, as `_tenant[]`, and dropped; an expired link; a caller-supplied `_tenant`. The framework signs every non-ignored query part as it arrived (`laravel-rust-http-0.1.2/src/routing/signed.rs:159-206`), and the middleware requires exactly one `_tenant` | `sound_a_tenant_signed_url_cannot_be_moved_to_another_tenant` |
| Host normalisation | Double dots, an empty label, nested subdomains, lookalike suffixes, a non-numeric port, an empty port, IPv6 literals with and without a closing bracket, userinfo, a percent-encoded dot, punycode | `sound_host_normalisation_resolves_no_host_to_the_wrong_tenant` |
| Cache boot check | Compared with every place the framework picks a cache store. The password broker, rate limiter, queue debounce and queue control use the default store; only the scheduler and SQS overflow can name another, and both run centrally. `tenant_cache_drivers` is an explicit statement by the application, so listing an unsafe driver is a configuration error, not a bypass | Source: `src/boot_check.rs:77-113`; framework `cache.rs`, `rate_limit.rs:330`, `auth/passwords.rs:116` |
| `BindSessionToTenant` | `scope_decided()` is true only inside `run` or `central`, so the check can't be satisfied by a request no middleware decided for | Source: `src/middleware.rs:245-266`, `src/tenancy.rs:358-360`; existing `r2_7` test |
| Console commands | `--orphan` is refused for a known tenant and required for an unknown one; the four database commands check the mode first; keys are validated before any name is built | Source: `src/commands.rs:147-154`, `:353-405`; existing `tests/commands.rs` |
| `EnsureUserBelongsToTenant` | The central logout applies only in single-database mode; in database-per-tenant mode the middleware returns before it | Source: `src/auth.rs:286-313` |

## Not tested, and why

- **Redis.** `TENANCY_TEST_REDIS_URL` is not set, so nothing was started or connected to. **The `tenancy-redis` store was reviewed by reading only and was not executed.** From the source (`src/cache/redis.rs`): every key and lock name passes through `TenantStore::segment` and then the store's prefix; an empty prefix is refused; `flush` is `SCAN MATCH prefix*` plus `DEL`, reachable only from central code, with the prefix glob-escaped; lock release and refresh compare the owner in a Lua script on the segmented name, so one tenant can't release another's lock; compare-and-swap is one script on one segmented key. I found nothing wrong. On a Redis Cluster `SCAN` covers one node, so `flush` would be incomplete, which is not an isolation problem.
- **MySQL, MariaDB and SQLite.** Only PostgreSQL was available under the database rules.
- **Production host checks.** `TrustHosts` is off in the `testing` environment.
- **`tenants:drop-database` against a central database with an implicit name, and `tenants:doctor` with quoted table names.** Listed under suspicions.
- **Multi-process behaviour and eviction under real load.** The registry is per process.
- **Workflows, broadcasts, queued mail and notifications.** Unchanged since REVIEW-2 except in documentation.

## The hidden framework APIs in NOTES.md

| API | If the framework changed or removed it |
|---|---|
| `laravel::db::Raw::__verbatim` | **Removed or renamed:** a compile error, which is safe. **Kept but changed to quote, escape, parenthesise differently or bind its text:** `for_tenant()` would still filter reads correctly or fail loudly, and the guard would stop recognising the predicate and refuse every scoped mass write. That is a loud, safe failure. The one unsafe case would be the framework turning the text into something that no longer restricts rows; the existing single-database read tests would catch that. Risk: low, fails closed |
| `UserProvider::__resolve` | **Removed:** a compile error. **Its default changed, or the framework stopped calling it:** `TenantUsers<model::Users<_>>` fails to resolve at boot or on the first login. Fails closed |
| `UserProvider::__id_column` | **This is the one that could fail unsafely.** It is a trait method with a default. If the framework renamed it, the package's forwarding method would no longer compile (safe). But if the framework added a *new* hidden method with a default, as it did for these two, `TenantUsers` would silently fall back to the default instead of forwarding to the inner provider. For `__id_column` today that would mean looking users up by `id` instead of the model's key column. A wrong column fails the lookup in most schemas, but the general pattern (a wrapper around a trait that grows defaulted methods) can drop inner behaviour silently. On each re-pin, diff the `UserProvider` trait, not only these two names |
| `laravel::axum` re-export | **Removed:** a compile error. **A major axum version change behind it:** `TenantBound` and the `Auth` extraction stop compiling. Safe |

Two things the package relies on that are behaviour, not API, would fail **unsafely** if they changed, and they deserve a line in the re-pin checklist ahead of the items above:

- **`before_executing` being called for every builder and `query` statement, with the final SQL text.** Both guards are built on it. If a future release skipped it for some path (a new bulk API, cursors, an `unprepared` variant), the guards would silently stop seeing those statements.
- **`Context::current()` capturing the database defaults, and `Context::scope` restoring them.** `tenancy::stream` and the scope check depend on it. If the capture moved, a wrapped stream would keep the key and lose the connection. `checked_key()` would catch that for the helpers; plain queries would read the central database again, as in R2-2.

## Quality bar with `tests/review3.rs` added

- `cargo fmt --check`: passes.
- `cargo clippy --all-targets --all-features -- -D warnings`: passes.
- `cargo test --doc`: passes (61).
- `cargo doc --no-deps --all-features` with warnings as errors: passes.
- `CI=true cargo test --all-features`: **one failure that is not in my file.** `tests/redis_cache.rs::the_default_redis_store_keeps_tenants_apart` panics on purpose when `CI=true` and `TENANCY_TEST_REDIS_URL` is unset, and I was told not to start a Redis. Every other suite passes, including `review3` (8 passed, 8 ignored), `review` (25 passed, 1 ignored) and `review2` (22 passed, 1 ignored). Without `CI=true` the Redis test skips and the whole suite passes.

## Database lists

Every connection was made as `tenancy_test`. Tests created and dropped only `tenancy_test_*` databases.

**Before the first run and after the last (identical by `diff`, 15 databases, none starting with `tenancy_test_`):**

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
laravel
postgres
other_database
other_database
template0
template1
```

This differs from the 25 names REVIEW-2.md recorded: `other_database` and the ten `other_database*` databases are gone, and `other_database` is new. That happened before this review started. I did not investigate or touch them.

## Would I publish?

**Yes, as a beta, with database-per-tenant mode as the supported mode and single-database mode kept behind its experimental warning.** Before publishing I would fix R3-1, because it is a bug in the package's own fix and not a limit of the approach, and I would change the README so it no longer suggests the write guard stops raw SQL. R3-2 to R3-5 can ship as documented limits.

---

## Status of fixes

Recorded by the package author after the review.

| ID | Status | Commit |
|---|---|---|
| R3-1 | **Fixed.** Counted tokens are gone. A task holds at most one token, and it authorises exactly the task's next statement: every statement the guard sees takes the token, and only the token's kind of write to its table is allowed. `TenantUsers` holds a `WriteGuard` across the inner provider's write; dropping it removes every token the task was given meanwhile, the model hook's included, so nothing survives a completed, failed or skipped write. Model hooks can't hold a guard (the framework runs the statement after the hook returns), so their token expires at the next statement; the README says to call the tenant helper last in a custom hook. Audit: the six places that vouch are `TenantUsers::{update_password, update_remember_token, mark_email_as_verified}` and `BelongsToTenant::{tenant_creating, tenant_updating, tenant_deleting}`. New test: `no_write_token_survives_a_completed_or_failed_operation` (`tests/single.rs`). The R3-1 test is un-ignored | R3-1 commit |
| R3-4 | **Fixed.** `src/sql.rs` now lexes the statement (comments, `'…'`, `E'…'`, `"…"`, `$1`, `$$…$$` and `$tag$…$tag$` are recognised) and reads table lists properly: every table of a comma list, after `ONLY`/`LATERAL`, schema-qualified, quoted, with no space after the keyword, written `name*`, after `USING` (but not `JOIN … USING (col)`), and inside subqueries. Both guards use it. Unit cases for each shape in `sql::tests::finds_tables_in_comma_lists_after_only_with_no_space_and_with_a_star`; the R3-4 test is un-ignored | R3-4 commit |
| R3-3 | **Fixed.** The guard strips comments before matching (the predicate is compared against the comment-free text) and reads the write target with the lexer. `UPDATE ONLY`, `DELETE FROM ONLY` and `table*` writes on tenant tables are refused, as are row assignments (`SET (a, b) = (…)`, anywhere in the `SET` list). The README now says the guard is best effort and not a boundary against raw SQL, and that native SQLx queries bypass it. The three R3-3 tests are un-ignored; unit cases in `single_guard::tests::reads_only_star_row_assignments_and_comments` | R3-3 commit |
| R3-5 | **Fixed: the check now runs when the query executes.** In database-per-tenant mode, `for_tenant()` pins its builder to the scope's connection (`Builder::connection`), and a `before_executing` check refuses any query on a connection the registry registered unless that tenant's scope is active on the running task (`TenantConnectionOutsideScope`). A `for_tenant()` builder awaited after its scope fails closed. Consequence: an unwrapped cursor built in a handler and polled after the scope, which REVIEW-2 recorded as sound because it read the tenant's rows, is now refused too; REVIEW-2's `sound_a_cursor_started_in_the_handler…` test was changed to expect the refusal, and to show that `tenancy::stream` streams the tenant's rows. Likewise a `laravel::task::spawn` task's queries on the tenant connection. The R3-5 test is un-ignored | R3-5 commit |
| R3-2 | **Known limit, documented.** Recorded as a limit of experimental single-database mode, closed by row-level security in 0.2: the README's single-database warning now says never to assign a model's key, and NOTES.md explains why the package can't add the predicate (the framework binds the key and builds the statement). The two R3-2 tests stay ignored with that reason | R3-2 commit |
| Suspicion: `--orphan` with a central URL naming no database | **Was a hole; fixed.** `database_of` read `postgres://user@host` as "no database", so neither `tenants:drop-database --orphan` nor `TenantIsCentral` protected the central database, which PostgreSQL takes to be the user name. It now falls back to the user name. Test (offline, port 1): `a_central_url_without_a_database_still_protects_the_central_database`; it fails with the fallback removed | item 6 |
| Suspicion: `tenants:doctor` with a quoted mixed-case table | **Was a hole; fixed.** The doctor now matches names ignoring case, as the guards do, among the schemas on the search path, and shows the central table's real name (`notes (central: "Notes")`). Test: `doctor_finds_a_quoted_mixed_case_central_table` | item 6 |
| Suspicion: dollar-quoted and escape strings in the guard | **Was a hole; fixed.** `DELETE FROM posts WHERE title <> $$ and posts.tenant_id = 'tenant_b' and $$` was recognised as scoped and would delete every tenant's rows. The lexer now flags `$$…$$`, `$tag$…$tag$` and `E'…'`, and the guard doesn't treat a mass write containing one as scoped. Test: `a_predicate_inside_a_dollar_quoted_string_does_not_scope_a_delete`; it fails with the check removed | item 6 |
| Suspicion: native SQLx queries | **Confirmed, by the framework's design.** A query through `laravel::db::sqlx` directly isn't seen by `before_executing`, so it bypasses both guards. The README says so. Test: `native_sqlx_queries_bypass_the_guards_by_design` (records the behaviour) | item 6 |
| Suspicion: debounce and SQS overflow with a tenant store as default | **Confirmed, fails open safely.** On a real worker, two debounced dispatches inside a tenant scope both run (debounce ignored), while centrally the second supersedes the first. Nothing crosses tenants. Documented in the README. SQS overflow wasn't run (no SQS). Test: `debounce_fails_open_for_jobs_dispatched_inside_a_tenant_scope` | item 6 |
| Suspicion: a negative expiry | **Framework behaviour, harmless.** A negative span is clamped to zero, so the link expires now (within the current second), not a minute ago; it stays bound to its tenant. Test: `a_negative_expiry_is_clamped_to_now_and_stays_bound_to_its_tenant` | item 6 |
| `UserProvider` re-pin risk (hidden-API section) | **Tripwire added.** `tests/tripwire.rs` reads the trait from the framework source in the Cargo registry and compares its item list to a recorded snapshot, failing with a message to review `TenantUsers`; a second test checks `TenantUsers` implements every snapshot item. Checked by removing a snapshot entry: it fails with the message | item 7 |
| Item 8 (re-pin) | **Pinned to `=0.1.3`.** All crates' sources are byte-identical to 0.1.2; 0.1.3 only ships `docs/` in the umbrella crate. Full suite passes. Version references updated; NOTES.md lists the departures from `docs/packages.md` | item 8 |
