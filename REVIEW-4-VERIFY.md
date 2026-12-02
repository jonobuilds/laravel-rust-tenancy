# Verification of the REVIEW-4 fixes

2nd December 2026. Branch `beta-3` at `5f89263`, compared with `review-4` at `46b14f0` (the state REVIEW-4 reviewed). `laravel-rust` 0.1.4, PostgreSQL 18.6, MySQL 9.7.4 (`lower_case_table_names=2`), SQLite as bundled by SQLx 0.9.1.

This is a check of the fixes, not a new review. Nothing under `src/` was changed. New tests are in `tests/review4_verify.rs`.

## Verdict

| Driver | Mode | Label in the docs | Publish 0.1.0-beta.3? |
|---|---|---|---|
| PostgreSQL | Database per tenant | Supported | **Yes**, after the three doc corrections under [The labels](#the-labels). I found no way from one tenant's connection to another tenant's database. V-7 and V-8 apply and should be fixed or documented first |
| MySQL | Database per tenant | Experimental: application-level isolation | **Yes, as labelled.** The label is right: V-4 and V-5 go through the backstop |
| SQLite | Database per tenant | Experimental: application-level isolation | **Yes, as labelled.** I didn't get through the backstop or the path checks |
| All three | Single database | Experimental | **Yes, as labelled.** V-1, V-2 and V-3 are raw SQL the write guard misreads, which is what the label says can happen |

Of the sixteen original findings, nine are closed, six are partly closed and one (R4-7) is open by design on MySQL and relabelled. There are eight new findings: two medium (V-7, V-8) and six low. None is critical or high.

## How to run

```bash
# SQLite
TENANCY_TEST_DRIVER=sqlite cargo test --all-features --test review4_verify -- --ignored
# MySQL
TENANCY_TEST_DRIVER=mysql TENANCY_TEST_DATABASE_URL=mysql://USER@HOST:3306/information_schema \
  cargo test --all-features --test review4_verify -- --ignored
# PostgreSQL
TENANCY_TEST_DATABASE_URL=postgres://USER@HOST:5432/postgres \
  cargo test --all-features --test review4_verify -- --ignored
```

The `v_*` tests are `#[ignore]`d and fail today on the drivers named below. The `holds_*` and `documents_*` tests pass on every driver and run with the ordinary suite. On SQLite, `v2` leaves one driver thread spinning until the test process exits (see V-2).

| Test | SQLite | MySQL | PostgreSQL |
|---|---|---|---|
| `v1_case_and_end_as_names_unbalance_the_guards_nesting` | fails | fails | passes |
| `v2_a_nul_byte_in_a_comment_ends_the_statement_early` | fails | passes | passes |
| `v3_sql_inside_a_string_runs_unread` | passes | fails | fails |
| `v4_a_prepared_statement_reaches_another_tenants_database` | passes | fails | passes |
| `v5_another_tenants_schema_is_listed_through_one_part_names` | passes | fails | passes |
| `v6_inside_the_interval_a_database_being_provisioned_again_is_served` | passes | fails | fails |
| `v7_an_orphaned_database_still_reaches_the_next_tenant_with_its_key` | fails | fails | fails |
| `http::v8_a_forwarded_host_through_a_trusted_proxy_chooses_the_tenant` | fails | fails | fails |

## 1. The original findings

| Finding | Status | Evidence |
|---|---|---|
| R4-1 `CASE` hides an unscoped `WHERE` | **Partly closed** | `r4_1` passes on all three. The guard now nests `CASE … END` (`src/single_guard.rs:282`). The same nesting is fooled by `case` and `end` used as names: V-1 |
| R4-2 Alias makes a delete look scoped | **Closed** | `r4_2` passes. Aliased targets and the table's name used as an alias are refused (`src/single_guard.rs:189`, `:403`). More alias forms in `holds_the_write_guard_refuses_these` |
| R4-3 Comments read differently | **Partly closed** | `r4_3` passes. Control characters between tokens are refused. Inside a comment they aren't looked at: V-2 on SQLite |
| R4-4 Identifier spellings | **Closed** | `r4_4` passes. Non-ASCII outside quotes, `U&`, MySQL non-ASCII quoted names and SQLite string-as-identifier are refused (`src/sql.rs:110`) |
| R4-5 Dollar quotes | **Partly closed** | `r4_5` passes. Dollar-quoted bodies are refused. A `DO` body in an ordinary string is not read: V-3 |
| R4-6 Non-ASCII identifier panics | **Closed** | `r4_6` passes with its changed expectation (a refusal). No panic; `fixes::a_refused_statement_leaves_the_connection_working` shows the connection survives |
| R4-7 Tenant connection reaches another database | **MySQL: open by design, relabelled. SQLite: closed as far as I could attack it** | `r4_7` passes. `holds_the_backstop_refuses_these` runs 42 MySQL and 17 SQLite forms, all refused. V-4 and V-5 get through on MySQL |
| R4-8 Central rule misses unreadable references | **Closed** | `r4_8` passes. The rule now matches declared names as words anywhere (`src/central_guard.rs`). The dynamic SQL of V-3 passes it too, which I count under V-3 |
| R4-9 Central database differing in case | **Closed** | `r4_9` passes on MySQL here (`lower_case_table_names=2`). Names compare without case on MySQL and SQLite, and by `SCHEMA_NAME` or device and inode (`src/protected.rs`). A MySQL central URL with no database now refuses provisioning and dropping (`CentralDatabaseUnknown`), tested in `tests/review3_suspicions.rs` |
| R4-10 Half-migrated database without a marker | **Closed** | `r4_10` passes. No marker means not ready, except fully migrated PostgreSQL tenants from before beta.3 (`src/provisioning.rs:103`) |
| R4-11 Dropped and recreated database still served | **Partly closed** | SQLite: closed, every entry checks the inode. PostgreSQL and MySQL: checked every 30 seconds or after a failed query, so there is a window: V-6 |
| R4-12 Symlink swapped in after registration | **Closed** | `r4_12` passes. Path and inode are checked on every entry (`src/connections.rs:643`) and every new pool connection checks the file it opened (`src/database/sqlite.rs`, `verify_file_sql`) |
| R4-13 Provisioning adopts an orphaned database | **Partly closed** | `r4_13` passes because `provision` now fails. The new tenant still gets the old database by being entered, and from the console: V-7 |
| R4-14 Finder walks in the database's collation | **Closed** | `r4_14` passes. `holds_the_generated_finder_walks_awkward_keys_in_byte_order` walks 36 keys (digits, `-`, `_`, prefixes, keys that are only punctuation) on a default-collation column in chunks of 1, 2, 3, 5, 7 and 100, in byte order on all three |
| R4-15 Tenant claims a central domain | **Closed** | `r4_15` passes. `find_domain` refuses central and empty hosts at lookup, whatever the table holds (`src/default_tenant/mod.rs:147`) |
| R4-16 One tenant holds another's migration lock | **Partly closed (mitigated)** | `r4_16` passes. The wait is finite and the error is clear. Tenant A can still hold the lock, so tenant B's migrations fail for as long as A wants. MySQL named locks are server-wide whatever the user, so only the docs can close this |

Every `r4_*` test passes on SQLite, MySQL and PostgreSQL (22 tests in `tests/review4.rs`, 15 in `tests/review4_fixes.rs`, on each).

## 2. Changes to my tests

I diffed `tests/review4.rs` between `review-4` and `beta-3`.

| Change | Verdict |
|---|---|
| All sixteen `#[ignore]` attributes removed; module comment updated | Fair |
| **R4-6**: expects a refusal instead of a successful update | **Fair for the finding, with a cost.** The finding was the panic, and the panic is gone. The test passes for the right reason on every driver: `UncheckedTenantWrite`. My original assertion also said an ordinary scoped update of an accented column should work, and that is given up. The cost is wider than the test shows. In single-database mode the "can't read" check now runs first, on every statement in a tenant scope, including reads and statements that name no tenant table (`src/single_guard.rs:98`). See [Harmless statements now refused](#harmless-statements-now-refused) |
| **R4-11**: on PostgreSQL and MySQL, a first entry whose query fails is accepted, and the second entry must be refused | **A weakening, honestly described.** My assertion was that a database with no marker is never entered. On PostgreSQL and MySQL it now is, once. The test passes only because the recreated database is empty, so the query fails and that failure triggers the check. Give the new database one table and the entry succeeds and keeps succeeding: that is V-6, which is this test with four more statements. `fixes::r4_11_with_no_interval` does assert the strict property, with the interval set to zero |
| **R4-16**: the app sets `migration_lock_timeout` to one second, and on MySQL the test also requires `MigrationLockTimeout` | **Fair.** The default (30 seconds) is longer than the test's three, so it had to be set. The added assertion is stronger than mine. The test's name is still true: A holds B's lock. What changed is that B fails instead of hanging |
| **Not-ready test**: `provision` became `resume_provisioning(.., IfReady::Refuse)` | **Fair.** The database exists by then with a `provisioning` marker, so resuming is the right call under the new API. What the test checks (no fall-through to central) is unchanged |
| `tests/review.rs`, `tests/review2.rs`: `reserved_keys.clear()` | Fair. Those tests use tenants named `app` and `central` to attack other things |
| `tests/review3_suspicions.rs`: asserts `CentralDatabaseUnknown` | A strengthening |
| `tests/support/mod.rs`: `check_tenant_readiness` follows reachability; the sweep skips `tenancy_test_example*` | Fair |

One test of mine was too weak and passes for a reason I should have closed off: `r4_13` asserts `second.is_err() || <the new tenant can't read the old row>`. `provision` now fails, so it passes, while the new tenant does read the old row. V-7 asserts both.

## 3. New findings

### V-7: Medium. An orphaned database still reaches the next tenant with its key

**Every driver; database-per-tenant mode. R4-13, partly closed.**

`Tenants::provision` refuses a database that exists. Nothing else changed, and two paths still hand the previous owner's database to the new tenant:

1. **Entering.** Readiness belongs to the database, not to the tenant's row. Once a new row with the key exists, any request for it finds the database, reads `ready`, and is served (`src/connections.rs:166`). It makes no difference whether `provision` was refused or never called. The documented flow for busy applications is to insert the row and dispatch `ProvisionTenant`. The job refuses the ready database and fails; the row stays; requests are served the old data.
2. **The console.** `tenants:create-database --migrate` and `tenants:migrate` resume with `IfReady::Migrate` for every tenant the finder knows (`src/commands.rs:123`, `:340`). For the new tenant: "database exists", exit 0.

The example's `signup` is safe only because it deletes the new row when `provision` is refused (`examples/saas/src/handlers.rs`).

Test: `v7_an_orphaned_database_still_reaches_the_next_tenant_with_its_key`. After `provision` is refused, a request for the key reads `the previous owner's secret`, and `tenants:create-database --migrate` exits 0.

Fix direction: tie the database to its owner, not to the key. For example, store the marker's identity on the tenant (returned by `provision`, supplied through the finder or `Tenant`), and refuse to enter when they differ. Short of that, document that a row for a key whose database exists is served that database, and correct the two sentences listed under [The labels](#the-labels).

### V-8: Medium. A forwarded host through a trusted proxy chooses the tenant

**Every driver, both modes; with `trust_proxies`, as the docs now recommend behind a TLS-terminating proxy.**

With a proxy trusted, the framework's `Request::host()` is the first value of `X-Forwarded-Host`, falling back to `Host` (`laravel-rust-http` 0.1.4, `src/http/request.rs`, `origin`). Every resolver and central-domain check in the package reads `Request::host()`: `SubdomainResolver` (`src/resolvers.rs:431`), `DomainResolver` (`:480`), `PreventAccessFromCentralDomains` (`src/middleware.rs:137`) and `EnsureCentral` (`:167`). They agree with each other, and all of them follow the header.

So the answer depends on the proxy. One that overwrites `X-Forwarded-Host` is fine. One that sets `X-Forwarded-Proto` and passes `X-Forwarded-Host` through lets the client choose. nginx passes it through unless told otherwise, and AWS's Application Load Balancer doesn't set it. One that appends its own value doesn't help either, because the first value wins.

Test: `http::v8_…`, with `trust_proxies(["127.0.0.1"])` and the test client connecting from 127.0.0.1:

| Request | `X-Forwarded-Host` | Result |
|---|---|---|
| `http://acme.saas.test/whoami` | `globex.saas.test` | 200, `globex` |
| `http://acme.saas.test/whoami` | `globex.saas.test, acme.saas.test` | 200, `globex` |
| `http://acme.saas.test/by-domain` | `globex.customer.test` | 200, `globex` |
| `http://acme.saas.test/central-only` (`EnsureCentral`) | `saas.test` | 200, `central` |

`http::holds_an_untrusted_forwarded_host_is_ignored` shows the default (no trusted proxy) is safe.

Two things limit this. **Herd is not affected**: I read Herd's nginx configuration (read only) and it sets `X-Forwarded-Host $host`, overwriting the client's. And a client that reaches the app directly can send any `Host` header anyway, so the header alone doesn't raise anyone's privileges. What it adds is that the tenant the app runs as stops matching the origin the browser and the proxy see. A page on `globex.saas.test` can make a same-origin request that runs as `acme` or as central with whatever cookies the browser holds for the site, and a cache or per-host rule in front of the app keys on a different host from the one the app serves. That is why it's medium and not high.

Fix direction: in the docs' two `trust_proxies` sections, say the proxy must overwrite `X-Forwarded-Host` (for nginx, `proxy_set_header X-Forwarded-Host $host;`), and that one that can't must strip it. In the package, consider resolving tenants from the `Host` header unless the application opts in to the forwarded host.

### V-1: Low. `case` and `end` as names unbalance the guard's nesting

**MySQL and SQLite; single-database mode. The next member of R4-1's class.**

`depths` counts the words `case` and `end` wherever they stand (`src/single_guard.rs:291`, `:300`). Both can be names:

- MySQL lexes `@case` as `@` and the word `case`. That opens a `CASE` that never closes, so a top-level `OR` after it isn't seen. `@end` closes one early, so the `AND`s inside a real `CASE` look top-level.
- On SQLite `END` falls back to a name, so a derived table aliased `end` does the same.

```sql
-- MySQL: updates every tenant's rows
UPDATE posts SET title = 'x' WHERE posts.tenant_id = 'tenant_a' AND @case IS NULL OR 1 = 1
-- MySQL: deletes every other tenant's rows
DELETE FROM posts WHERE CASE WHEN @end IS NULL AND posts.tenant_id = 'tenant_a' AND true THEN false ELSE true END
-- SQLite: updates every other tenant's rows
UPDATE posts SET title = 'x' FROM (SELECT 1 AS x) AS end
 WHERE CASE WHEN end.x = 1 AND posts.tenant_id = 'tenant_a' AND 1 THEN 0 ELSE 1 END
```

PostgreSQL reserves both words. `posts.case` and `posts.end` parse there, but need a column of that name, which I didn't count.

Fix direction: on MySQL lex `@name` and `@@name` as one literal, as the SQLite lexer already does for `:name`, `@name` and `$name` (`src/sql.rs:669`). Don't count `case` or `end` next to a `.`. Refuse `end` where the depth is already zero, and refuse a statement whose depth isn't zero at its end.

### V-2: Low. A NUL byte in a `--` comment ends the statement early on SQLite

**SQLite; single-database mode. The next member of R4-3's class.**

The lexer refuses control characters between tokens, but skips a comment's bytes without looking at them (`src/sql.rs:566`, `:754`). SQLite stops reading at a NUL.

```
DELETE FROM posts -- \0\n WHERE posts.tenant_id = 'tenant_a'
```

The guard reads a scoped delete. SQLite runs `DELETE FROM posts --`. Every tenant's rows go. The call then never returns: the driver spins on the rest of the text at full CPU, and that connection's thread is lost until the process exits.

PostgreSQL and MySQL refuse the statement or run it whole, and the `/*\0*/` form is a syntax error on SQLite.

Fix direction: refuse any statement containing a NUL (or any control character other than tab, line feed and carriage return) anywhere, including inside comments and strings, before lexing.

### V-3: Low. SQL inside a string runs unread

**PostgreSQL and MySQL; single-database mode. The next member of R4-5's class.**

A tenant table counts as named only when its name is a word or quoted identifier outside strings (`src/sql.rs:201`), and several statements in one call are refused only once a tenant table is named (`src/single_guard.rs:104`).

```sql
-- PostgreSQL: DO takes any string constant, not only a dollar-quoted one
DO 'BEGIN DELETE FROM posts; END'
-- MySQL, through unprepared()
PREPARE s FROM 'DELETE FROM posts'; EXECUTE s
```

Both delete every tenant's rows. The same statements pass the central-table rule in database-per-tenant mode. On MySQL the binary protocol that `statement()` uses can't send `PREPARE`, so this needs `unprepared()`. SQLite has no dynamic SQL.

Fix direction: inside a tenant scope refuse statements whose first word is `do`, `prepare`, `execute`, `call` or `deallocate`, and refuse several statements in one call whatever they name.

### V-4: Low. A prepared statement reaches another tenant's database on MySQL

**MySQL; database-per-tenant mode. R4-7's backstop.**

The backstop reads names in the statement it's given (`src/tenant_guard.rs:132`). `PREPARE … FROM 'text'`, sent with `unprepared()`, names the other database only inside a string. Tenant A's connection wrote a row into tenant B's table, and created a view in its own database through which it then read B's row with an ordinary `SELECT`.

The MySQL page says the backstop "can't prove a statement stays in the tenant's database" and that "a form it doesn't know" isn't seen, so this is inside the documented limit. It's a finding because it's one line to refuse and the page doesn't name it.

Fix direction: on MySQL tenant connections refuse `PREPARE`, `EXECUTE` and `DEALLOCATE` as first words. Name them on the MySQL page either way.

### V-5: Low. Another tenant's schema is listed through one-part names on MySQL

**MySQL; database-per-tenant mode. R4-7's backstop.**

`SHOW TABLES FROM other_database` names the database with a one-part name, which the backstop takes for a table. `information_schema` is allowed by design (`src/tenant_guard.rs:163`), and `information_schema.COLUMNS` filtered by `TABLE_SCHEMA` lists another tenant's columns. `SHOW COLUMNS … FROM database` gets through the same way. `SHOW CREATE DATABASE` is refused.

This is metadata, not rows, and the MySQL page already says `information_schema` shows every schema. `SHOW … FROM` isn't mentioned.

Fix direction: refuse `SHOW` followed anywhere by `FROM` or `IN` and a name other than the tenant's own database. Per-tenant users (0.2) close it properly.

### V-6: Low. Inside the revalidation interval, a database being provisioned again is served

**MySQL always; PostgreSQL when the process holds no open connection to the tenant. Database-per-tenant mode. R4-11, partly closed.**

A registered connection is checked again only after `readiness_revalidate_interval`, or after a query on it failed (`src/connections.rs:321`). If another process drops the database and starts provisioning a new one under the same key, a process that has the tenant registered serves the new database as soon as it has the table a query asks for, with its marker saying `provisioning`.

- MySQL: a pooled session survives `DROP DATABASE` and `CREATE DATABASE` and keeps its default database, so queries succeed against the new one. The test read `half provisioned` on three entries in a row.
- PostgreSQL: a database is dropped only once its sessions are gone, so a pooled connection's next query fails and triggers the check. A process with the tenant registered and no connection open has no such signal. The test closes the pool first and then fails the same way.
- SQLite: refused at entry.

The data is the same key's new database, never another key's, and the window is 30 seconds by default.

Fix direction: this is the cost of not checking on every entry, and the docs describe it. The description is wrong in one detail: see [The labels](#the-labels). Applications that reuse keys can set the interval to zero.

## 4. Attacks on the fixes that held

| Area | What I tried | Result |
|---|---|---|
| R4-7 backstop, MySQL | Qualified names in every position: quoted, upper case, split by comments and newlines, inside executable comments, in subqueries, after `PARTITION` and after `JOIN … ON`, three-part names, `TABLE`, `HANDLER`, `INSERT`/`REPLACE` without `INTO`, multi-table `UPDATE` and `DELETE`, `TRUNCATE`, `RENAME`, `ALTER … RENAME`, `CREATE TABLE … LIKE`/`AS SELECT`, `CREATE VIEW`, `CREATE TRIGGER`, `LOCK TABLES`; `USE` in four spellings; `DROP`/`ALTER DATABASE`; ODBC braces; a vertical tab; `mysql` and `performance_schema` | All refused with `OutsideTenantDatabase`; B's table untouched (`holds_the_backstop_refuses_these`) |
| R4-7 backstop, SQLite | `ATTACH` in ten spellings (quoting, comments, newline, form feed, URI filename, after another statement, under `EXPLAIN`), `DETACH`, `VACUUM INTO` in four. `load_extension` is off in SQLx by default. Temp tables are per connection, and each tenant has its own pool | All refused. No copy file written |
| R4-11, R4-12 marker identity | The identity lives in the tenant's own database, so a tenant with raw SQL can read and change its own. That lets it make itself not ready. It can't make another database pass as its own, because the registry compares against what it registered, by name | No cross-tenant use found |
| R4-13 opt-in | `provision` twice, `resume_provisioning(.., Refuse)` on a ready database, then `Migrate`. The `ProvisionTenant` job and `testing::with_tenant_database` use `Refuse` (read, `src/provisioning.rs:710`, `src/testing.rs:112`) | Refused as documented (`holds_provisioning_refuses_a_ready_database_without_the_opt_in`). The console commands are V-7 |
| R4-14 byte order | 36 keys chosen to sort differently under `en_US.UTF-8`, `utf8mb4_0900_ai_ci` and bytes | One order, every chunk size, all three drivers |
| Single token stream | 19 statements common to all drivers and 13 to 14 per driver from the classes of R4-1 to R4-5: operators after the predicate (`IS NULL`, `IN`, `<>`, `LIKE`, `ISNULL`, `<=>`, `DIV`, `GLOB`, `COLLATE`), `BETWEEN … AND`, nested comments, `--\r`, executable comments, a backslash-escaped quote, `OPERATOR(pg_catalog.=)`, `ONLY`, `table *`, missing spaces around `OR`, Cyrillic `о` in `posts`, quoted and upper-case targets, SQLite string identifiers, several statements | All refused, rows unchanged (`holds_the_write_guard_refuses_these`). Six ordinary writes pass |
| Reserved keys | Subdomain, header, domain and path resolvers; `WWW`, a trailing dot, a port; `tenancy::run`; the console's `--tenant`. Jobs parse the stored key too (`src/jobs.rs:198`) | 404 or `ReservedKey` everywhere (`http::holds_reserved_keys_resolve_nowhere`) |
| R4-9 | `r4_9` on this server; the SQLite symlink test in `review4_fixes.rs`; the no-database central URL test | Pass |

Two statements the guards allow and the server refuses, so nothing happens: on PostgreSQL `INSERT INTO others … WITH gone AS (DELETE FROM posts RETURNING id) SELECT …` (a data-modifying `WITH` must be at the top level), and on MySQL `EXECUTE IMMEDIATE CONCAT('DELETE FROM ', 'posts')` (MariaDB syntax). The second would run on MariaDB: see the suspicions.

### Harmless statements now refused

Not security findings. `documents_harmless_statements_the_guard_refuses` records them so the changelog can. The first group is new in this fix, because the "can't read" check now runs before anything else on every statement in a tenant scope in single-database mode:

- Any statement with a character outside ASCII outside quotes, such as `SELECT note AS café FROM others`.
- PostgreSQL: any statement with `E'…'` or a dollar-quoted string, on any table.
- MySQL: any statement with a `"…"` string or a backslash in a string, on any table, such as `WHERE note LIKE '50\%'`. Reads included.
- MySQL, both modes: a table or column whose name has a character outside ASCII can't be used on a tenant connection at all, quoted or not.

These were refused before too:

- A scoped update whose own filter has a top-level `BETWEEN`.
- Reads of a tenant table that don't start with `SELECT`: a `WITH … SELECT`, or a parenthesised `UNION`.

The central rule now matches names as words anywhere, so a central query that mentions a column or alias spelled like a tenant table is refused where the rule applies. The configuration docs say so.

## 5. Trusted proxies

See V-8. In short:

- With no proxy trusted (the default), the framework removes `X-Forwarded-*` and the package sees the `Host` header. Safe.
- With a proxy trusted, `request.host()` is the first `X-Forwarded-Host` value, and every resolver and central-domain check uses it consistently.
- Whether a client can choose that value is the proxy's doing. Herd overwrites it. nginx's defaults and AWS's ALB don't.
- The docs recommend `trust_proxies` in two places and say nothing about `X-Forwarded-Host`.

I tested at the framework level only, and changed no Herd or system configuration.

## 6. The labels

**Is "Experimental: application-level isolation" right for MySQL and SQLite database per tenant?** Yes for both.

- MySQL: V-4 writes to another tenant's table through the backstop. The label and the MySQL page say that can happen.
- SQLite: I couldn't get through. The boundary is still the package's lexer and path checks, and `typed()` goes round both, so the label is right, if conservative.

Claims that are true as written: the support table rows; the introduction's definition of application-level isolation; the MySQL page's "backstop, not a boundary" paragraph and its list of what is refused; the SQLite isolation paragraph; "PostgreSQL: a tenant connection can't name another database" (with one qualification under the suspicions).

Three sentences are not true and should change before publishing:

1. `docs/database/creating-and-removing-tenants.md:118`: "`provision` refuses it for the next tenant that takes the key, **so nobody inherits its data**". A request for the key is served the orphan as soon as the new row exists, and the console commands adopt it (V-7).
2. `docs/database/creating-and-removing-tenants.md:126`: "`tenants:create-database --migrate` | `provision` for each tenant". It's `resume_provisioning` with `IfReady::Migrate`, as `docs/reference/console-commands.md` says correctly.
3. `docs/database/creating-and-removing-tenants.md:110` and `docs/project/known-limits.md`: "Within the interval a process can still enter a tenant whose database was just dropped; **its queries fail**". They fail only while the new database lacks what they ask for (V-6).

Worth adding: `PREPARE`/`EXECUTE` and `SHOW … FROM` to the MySQL page's list of what the backstop doesn't see; the `X-Forwarded-Host` requirement to both proxy sections; and the newly refused statements above to the changelog.

## Unverified suspicions

I have no test for these.

1. **PostgreSQL with `dblink` or `postgres_fdw`.** Every tenant connection logs in with the template's credentials, which are good for every tenant database. If the template role is a superuser, or either extension is installed in tenant databases, raw SQL can open a second connection to another tenant's database. Both extensions are available on this server, but the `tenancy_test` role isn't a superuser and can't create them. If this holds, "the database enforces the boundary" needs "for a role that isn't a superuser, without `dblink` or `postgres_fdw`".
2. **MariaDB behind a `mysql://` URL in single-database mode.** `refuse_mariadb_server` is called only from the database-per-tenant paths (`src/connections.rs:586`, `src/protected.rs:129`). Single-database mode never asks, and the write guard lets `EXECUTE IMMEDIATE CONCAT(…)` through, which MariaDB runs. No MariaDB server here.
3. **MariaDB detection by `VERSION()`.** A server whose `version` variable was overridden wouldn't say "MariaDB". Not tested.
4. **MySQL `KILL`.** Tenant connections share one user, so tenant A's raw SQL can presumably kill tenant B's sessions. Availability only, like R4-16.
5. **A hard link swapped in on SQLite.** By reading: the next entry's `checked_file` refuses a file with more than one link, so it's refused. A connection the pool opens inside a scope that was already entered passes the per-connection check, because the path is the same. It needs write access to the directory.

## Not tested, and why

- **MariaDB**: no server, and I didn't install one.
- **Herd end to end**: I read its nginx configuration and tested the framework. I didn't send requests through Herd.
- **The example app's tests and `smoke.sh`**: its `.env` points at the developer's own example databases.
- **The remembered SQLite directory and the `verify_tenant_database`/`check_tenant_readiness` split**: I read the code and relied on the fixes' own tests (`a_repointed_sqlite_directory_is_refused`, `turning_off_the_identity_check_keeps_the_readiness_check`), which pass.
- **`lower_case_table_names` 0 or 1**: this server is 2.

## Quality bar

With `tests/review4_verify.rs` added, on each of SQLite, MySQL and PostgreSQL:

| Check | Result |
|---|---|
| `cargo fmt --check` | clean |
| `cargo clippy --all-targets --all-features -- -D warnings` | clean |
| `cargo test --all-features` on SQLite | 374 passed, 0 failed, 12 ignored |
| `cargo test --all-features` on MySQL | 374 passed, 0 failed, 12 ignored |
| `cargo test --all-features` on PostgreSQL | 374 passed, 0 failed, 12 ignored |
| `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --all-features` | clean |

The 12 ignored tests are this file's eight findings and four that were ignored before. Run with `--ignored`, the eight fail or pass per driver exactly as the table under [How to run](#how-to-run) says.

## Databases on this machine

I listed the databases on both servers before the first run and after the last, as the `tenancy_test` role and user. The two lists are identical on PostgreSQL and on MySQL: no database was added, removed or left behind, and the example application's databases were not touched (the sweep skips them now, and I didn't dump or restore them). SQLite ran only in temporary directories the test processes made. Redis was used only by the suite, in database 15 with the `tenancy_test_` prefix; a scan for that prefix afterwards found no keys left.
