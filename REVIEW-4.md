# Fourth security review: MySQL, SQLite and the tenant lifecycle

Reviewed 2nd December 2026, on branch `beta-3` at `2bdafeb`. Independent of the code's author. Nothing under `src/` was changed; the only files added are `tests/review4.rs` and this document. Nothing was committed or pushed.

**Scope.** The brief says "the diff between main and beta-3". In this clone, local `main` already holds the MySQL, SQLite and lifecycle work (it is 19 commits ahead of `origin/main`), so that diff is six documentation and example files. I reviewed `origin/main...beta-3` instead: 81 files, from the published 0.1.0-beta.2 to this branch, which is the work the brief describes.

## Verdict

| | PostgreSQL | MySQL | SQLite |
|---|---|---|---|
| **Database per tenant** | **Publish as a beta.** No way found for one tenant to reach another's database. Fix or document R4-13 and R4-14 first if you can; neither is new exposure compared with beta.2's design, but both are reachable from the example's signup route | **Not as "Supported".** The mode's boundary isn't enforced by the database (R4-7), the central-database protection fails where the server folds case (R4-9), and the docs say otherwise. Publish it labelled experimental with R4-7 stated plainly, or after per-tenant credentials exist | **Not as "Supported".** A second process that drops and recreates a tenant leaves the first serving the deleted file's rows (R4-11); `ATTACH` reaches any other tenant's file (R4-7). Publish it labelled experimental, for one process, until R4-11 is fixed |
| **Single database** | Publish as experimental, as labelled. Seven more raw-SQL gaps (R4-1 to R4-6) | Publish as experimental, as labelled. The same, with MySQL's own forms | Publish as experimental, as labelled. Fewest gaps of the three |

No finding is critical by the brief's definition: none gives cross-tenant or out-of-directory access with default configuration and no unusual application code.

## How to run

```bash
# Findings (each fails today, on the drivers its doc comment names)
TENANCY_TEST_DRIVER=sqlite cargo test --all-features --test review4 -- --ignored
TENANCY_TEST_DRIVER=mysql TENANCY_TEST_DATABASE_URL=mysql://tenancy_test@127.0.0.1:3306/information_schema cargo test --all-features --test review4 -- --ignored
TENANCY_TEST_DATABASE_URL=postgres://tenancy_test@127.0.0.1:5432/postgres cargo test --all-features --test review4 -- --ignored

# Areas found sound (pass)
cargo test --all-features --test review4
```

Each `r4_*` test asserts the safe behaviour, so it fails until the finding is fixed, and its message says what happened instead. On a driver where the attack doesn't exist, the test runs the nearest form and passes.

## Summary

Where each finding's test fails, as run on this machine (PostgreSQL 18.6, MySQL 9.7.4 with `lower_case_table_names=2`, SQLite as bundled by `SQLx` 0.9.1 on APFS):

| ID | Severity | Finding | Mode | PostgreSQL | MySQL | SQLite |
|---|---|---|---|---|---|---|
| R4-7 | **High** on MySQL, Medium on SQLite | A tenant connection reads and writes another tenant's database by naming it | Database | sound | **fails** | **fails** |
| R4-9 | Medium | A central database that differs from a tenant's name only in case isn't protected: the tenant is provisioned into it, served from it, and deprovisioning drops it | Database | sound | **fails** | sound here (see finding) |
| R4-11 | Medium on SQLite, Low elsewhere | A database dropped and recreated by another process is still entered as ready; on SQLite the deleted file's rows are served | Database | fails | fails | **fails** |
| R4-13 | Medium | Provisioning a new tenant adopts an orphaned database with its data | Database | fails | fails | fails |
| R4-14 | Medium (availability) | Two valid keys make every tenant walk fail with `ChunkOutOfOrder` | Both | fails | fails | sound |
| R4-10 | Low | A half-migrated database with no marker is served | Database | fails | fails | fails |
| R4-12 | Low | SQLite: a symlink swapped in after registration is followed out of the directory | Database | n/a | n/a | fails |
| R4-8 | Low | The central-connection rule misses table references the lexer can't read | Database | fails | fails | fails |
| R4-1 | Low | A `CASE` expression hides an unscoped `WHERE` | Single | fails | fails | fails |
| R4-2 | Low | An alias makes a delete look scoped, or look like a write elsewhere | Single | fails | fails | sound |
| R4-3 | Low | Comments the lexer and the server read differently | Single | fails | fails | sound |
| R4-4 | Low | Identifier spellings the guard doesn't recognise | Single | fails | fails | fails |
| R4-5 | Low | Dollar quotes the lexer doesn't recognise or look inside | Single | fails | n/a | n/a |
| R4-6 | Low | A non-ASCII identifier panics the write guard | Single | fails | fails | fails |
| R4-15 | Low | A tenant can claim a central domain | Both | fails | fails | fails |
| R4-16 | Low | One tenant can hold another tenant's migration lock | Database | sound | fails | sound |

Severity follows the brief. The single-database raw-SQL findings are Low, as in REVIEW-3: the mode is experimental and the docs say the guard isn't a boundary against raw SQL.

## Findings

### R4-7: High on MySQL, Medium on SQLite. A tenant connection reaches every other tenant's database

**Test:** `r4_7_a_tenant_connection_reaches_another_tenants_database_by_name`.

Inside tenant A's scope, on tenant A's connection:

- MySQL: ``SELECT body FROM `tenancy_test_<b>`.notes`` returns B's row, and an `INSERT` into the same table succeeds. The central database is reachable the same way.
- SQLite: `ATTACH DATABASE '<directory>/tenancy_test_<b>.sqlite' AS other`, then read and write `other.notes`.
- PostgreSQL: "cross-database references are not implemented". Sound.

**Why.** In database-per-tenant mode the query hook checks the connection's *name* against the scope (`src/connections.rs:456-465`) and, on the central connection only, the tables named (`src/provider.rs:93-100`). Nothing reads the SQL on a tenant connection. On PostgreSQL that's enough, because a connection can't leave its database. On MySQL a schema is a database, and every tenant connection is the template with the database swapped (`src/connections.rs:543-549`), so the same user with the same grants. `docs/database/mysql.md:16-23` recommends exactly one user granted `` `tenant\_%`.* ``.

**Why High on MySQL.** No unusual configuration is needed, and the application code needed is one qualified table name, or one SQL injection anywhere in a tenant's request, which on PostgreSQL would be confined to that tenant. `docs/guide/introduction.md:12` says only a database-enforced boundary can stop a raw query crossing tenants, and gives "a database per tenant on any driver" as one. On MySQL it isn't one.

**Direction.** MySQL: either a MySQL user per tenant (created by `MySqlDatabaseManager::create`, granted its own database only, with the template's credentials swapped as well as its database), or say in the support table that MySQL's database-per-tenant mode is application-level isolation. A cheap partial backstop: on tenant connections, refuse statements with a qualified name whose first part isn't the tenant's database, and `USE`. SQLite: refuse `ATTACH` on tenant connections in the hook (and say so), or set `SQLITE_LIMIT_ATTACHED` to 0 if the framework exposes it.

### R4-9: Medium. A central database that differs only in case isn't protected

**Test:** `r4_9_a_central_database_that_differs_only_in_case_is_not_protected`.

With the central database named `tenancy_test_R4CASE_<pid>` and a tenant key `r4case_<pid>`, on MySQL here:

- `Tenants::provision` answered "database tenancy_test_r4case_… exists; nothing to migrate", having written the provisioning marker into the central database and marked it ready;
- `tenancy::run` for that tenant then ran against the central database;
- `Tenants::deprovision` answered "dropped database tenancy_test_r4case_…": **the central database was gone.**

**Why.** `refuse_protected` (`src/provisioning.rs:264-278`), the registration check (`src/connections.rs:103`) and `tenants:drop-database` (`src/commands.rs:360-369`) compare names with `==`. MySQL with `lower_case_table_names` 1 or 2 (the defaults on Windows and macOS) folds database names, so the two names are one database, and `SELECT DATABASE()` reports the name as the connection gave it, so verification passes too. This is the F4/F9 protection from the first two reviews, which doesn't hold on this driver.

**Reach.** It needs a central (or template) database whose name is the tenant prefix followed by something that is a valid key in another case. Unusual, hence Medium, but the result is the worst the package can do.

**SQLite.** On this machine the same setup is refused, by accident rather than design: macOS's `realpath` returns the file's true case, so `checked_file` sees `canonical != candidate` (`src/database/sqlite.rs:298`) and refuses with `OutsideDirectory`. `sound_sqlite_refuses_a_file_that_differs_only_in_case` records that. I couldn't test a case-insensitive file system whose `realpath` keeps the caller's case.

**PostgreSQL** keeps the case of a quoted name: two databases. Sound.

**Direction.** Compare protected names case-insensitively on MySQL and SQLite (refusing too much is the safe side), and ask the server rather than the configuration: on MySQL compare `SCHEMA_NAME` from `information_schema`, on SQLite compare device and inode of the tenant file and the central file.

### R4-11: Medium on SQLite, Low elsewhere. Readiness is cached per process and never rechecked

**Test:** `r4_11_a_database_dropped_and_recreated_by_another_process_is_still_served`.

A process that has registered a tenant keeps `ready: true` until eviction (`src/connections.rs:177-211`). When another process drops the database and creates it again (a worker, or `tenants:drop-database` from a shell, followed by a new signup with the key), this process goes on entering the scope:

- PostgreSQL and MySQL: the scope is entered although the new database has no marker and no tables. Queries fail or see a half-provisioned schema. No other tenant's data.
- **SQLite: the pool's open connection still holds the deleted file. The test reads `the previous tenant's secret` from a database that was dropped and recreated.** A new customer who takes a freed key is shown the previous customer's rows by any process that had the old tenant open, and their writes there go to a file with no name.

The test's "other process" is a second database manager used directly, which is what another process's `deprovision` and `provision` do to the server or directory. I did not run two real processes.

**Direction.** SQLite: record the file's device and inode at registration and compare them when a scope is entered (one `stat`), forgetting the connection on a mismatch; or put a random identity in the marker row and compare it. Servers: recheck the marker when a query on a ready connection fails with "database doesn't exist" or a terminated session, or give entries a short readiness lifetime.

### R4-13: Medium. Provisioning a new tenant adopts an orphaned database

**Test:** `r4_13_provisioning_a_new_tenant_adopts_an_orphaned_database`.

`ensure_database` treats an existing database as success (`src/provisioning.rs:281-295`), and `mark_provisioning` leaves an existing `ready` marker alone (`:127-143`). So when a tenant's row has been deleted and its database hasn't (the orphan that `tenants:drop-database --orphan` exists for), the next signup with that key gets "database … exists; nothing to migrate" and is served the previous owner's data at once. The example's `signup` (`examples/saas/src/handlers.rs:52-64`) inserts the row, calls `provision`, and reports success whatever `report.created` says.

**Direction.** Give creation its own entry point that fails when the database exists (`provision` for "make this new tenant", something else for "carry on with this one"), or at least refuse an existing database that is already marked ready unless the caller opts in. Have the example check `report.created`. Document removal as deprovision first, then delete the row.

### R4-14: Medium (availability). The generated finder pages in the database's collation

**Test:** `r4_14_the_generated_finder_walks_keys_in_the_databases_collation`.

`tenant_finder!` pages with `key > $after ORDER BY key` (`src/resolvers.rs:169-205`) and `check_order` requires byte order (`src/directory.rs:170-185`). Valid keys may contain `-` and `_`. PostgreSQL under `en_US.UTF-8` (this server's default, and a common one) and MySQL under its default collation order those two the other way round from their bytes. With keys `r4ord-x` and `r4ord_x` registered, every walk fails: "tenant finder chunk out of order: `r4ord-x` doesn't sort after `r4ord_x`". `tenants:migrate`, `tenants:list`, `tenants:create-database` and `tenants:migrate:status` stop for every tenant, and anyone who can pick a key at signup can cause it. It fails closed: no tenant is skipped or repeated silently.

**Direction.** Order and compare in bytes: `COLLATE "C"` on PostgreSQL, a `_bin` collation or `BINARY` on MySQL, in both the filter and the `ORDER BY`; or have the built-in `tenants.key` column declared with a binary collation and say so for custom models.

### R4-10: Low. "Has `tenant_migrations`, so ready"

**Test:** `r4_10_a_half_migrated_database_without_a_marker_is_served`.

`readiness` treats a database with no marker but a `tenant_migrations` table as ready (`src/provisioning.rs:67-73`). The migrator creates that table before anything else (`src/migrations.rs:211`). A database made with the manager and migrated with the public `TenantMigrations::migrate`, as beta.2 documented, is therefore "ready" from the migrator's first statement, including after it fails half-way. On MySQL the failed migration's table is left behind and the migration is recorded as partially applied, and the tenant is still served. Only the tenant's own data is involved.

The fallback exists for tenants provisioned before beta.3, which can only be PostgreSQL ones. **Direction:** drop it on MySQL and SQLite; on PostgreSQL require every registered migration to be recorded, or replace it with a one-off `tenants:mark-ready` step in UPGRADE.md.

### R4-12: Low. SQLite checks the path at registration, not when the pool opens it

**Test:** `r4_12_a_symlink_swapped_in_after_registration_is_followed`.

The module's rule is that every file is proven inside the directory before it's opened. For tenant connections the proof happens once (`src/connections.rs:359-380`), then the pool opens the path whenever it needs a connection, following symlinks (`src/database/sqlite.rs:351-358`). The test registers a tenant, replaces its file with a symlink to a database in another temporary directory, and the tenant reads `outside the directory` and inserts a row there. It needs write access to the tenant directory, hence Low. The gap between check and open is unbounded, not a race.

**Direction.** Verify each new pool connection with the `pragma_database_list` query (an `after_connect` hook, if the framework has one, or the template's `init_sql` plus a check), or re-run `checked_file` on scope entry along with R4-11's inode comparison.

### R4-8: Low. The central-connection rule misses what the lexer can't read

**Test:** `r4_8_the_central_rule_misses_table_references_the_lexer_cannot_read`.

Inside a tenant scope, on the central connection, with `notes` declared a tenant table, the plain query is refused and each of these returns the central row:

| Statement | PostgreSQL | MySQL | SQLite |
|---|---|---|---|
| `FROM (notes)`, `FROM (notes CROSS JOIN …)` | leaks | leaks | leaks |
| `FROM<vertical tab>notes` | leaks | leaks | not whitespace there |
| `FROM U&"notes"` | leaks | | |
| `SELECT body -- x<CR>FROM notes` | leaks | | |
| `FROM {OJ notes}` | | leaks | |
| `FROM 'notes'` | | | leaks |

`CentralGuard::check` uses `referenced_tables` only (`src/central_guard.rs:57`); `read_table_list` skips a parenthesised group and relies on a keyword inside it (`src/sql.rs:295-331`). REVIEW-3's direction for R3-4 was to match declared names as words anywhere; the single-database guard got that (`sql::mentions`), this rule didn't.

### R4-1 to R4-6: Low. The single-database write guard

All in `src/single_guard.rs` and `src/sql.rs`. Each test runs the statement as tenant A and fails when tenant B's row was deleted, changed or joined by A's rows.

**R4-1, `r4_1_a_case_expression_hides_an_unscoped_where_clause`. All three drivers.**
`DELETE FROM posts WHERE CASE WHEN false THEN true AND posts.tenant_id = 'tenant_a' AND true ELSE true END`. `is_scoped` splits the clause on top-level ` and ` (`:459`) and finds the predicate between two of them. The `AND`s belong to the `THEN` branch. This is the `BETWEEN … AND` gap again: `CASE … END` needs the same treatment as parentheses.

**R4-2, `r4_2_an_alias_makes_a_delete_look_scoped_or_look_like_a_write_elsewhere`. PostgreSQL and MySQL.**
- PostgreSQL: `DELETE FROM posts AS p USING (SELECT 'tenant_a'::text AS tenant_id) AS posts WHERE posts.tenant_id = 'tenant_a'`. The predicate is about the subquery. Updates through an alias are refused (`:212`); deletes aren't.
- MySQL: `DELETE FROM p USING posts AS p WHERE p.id > 0`. `target_of` reads `p` as the table (`:257-309`), `p` isn't a tenant table, and the statement is allowed as a write elsewhere (`:121-131`). This one is an ordinary MySQL idiom, not a trick.

**R4-3, `r4_3_comments_the_lexer_and_the_server_read_differently`. PostgreSQL and MySQL.**
- PostgreSQL ends `--` at a carriage return; the lexer only at a line feed (`src/sql.rs:455-460`). `-- x\rDELETE FROM posts` is all comment to the guard. (This predates the branch.)
- MySQL: `/*!99999 select 1 from dual where */ DELETE FROM posts`. The server skips the comment; the lexer reads its content, the statement's first word is `select`, and the read shortcut (`:92-95`) returns before the opaque check (`:96-103`).
- MySQL treats `--` followed by any control character as a comment, DEL included; `dash_comment` stops at 0x20 (`src/sql.rs:432-436`). `DELETE FROM posts WHERE 1 --<DEL> AND posts.tenant_id = 'tenant_a'`.

**R4-4, `r4_4_identifier_spellings_the_guard_does_not_recognise`. All three drivers.**
- PostgreSQL: `DELETE FROM U&"\0070osts"` (no tenant table is seen at all) and `SET U&"tenant\005fid" = 'tenant_b'`.
- MySQL: ``SET `tenant_İd` = 'tenant_b'``. Column names fold case, and U+0130 folds to `i`. Confirmed on 9.7.4.
- SQLite: `SET 'tenant_id' = 'tenant_b'`. SQLite accepts a string where a column name is expected; `bare_identifier` strips `"`, `` ` `` and `[]` only (`src/sql.rs:155-159`).

**R4-5, `r4_5_dollar_quotes_the_lexer_does_not_recognise_or_look_inside`. PostgreSQL.** An earlier fix that doesn't hold; see below.

**R4-6, `r4_6_a_non_ascii_identifier_panics_the_write_guard`. All three drivers.**
`top_level_find` slices the statement at every byte offset (`:353`), so a non-ASCII character outside quotes and parentheses panics in the query hook: `UPDATE posts SET année = 2026 WHERE posts.tenant_id = 'tenant_a'`. It fails closed. The builder quotes identifiers, so this needs raw SQL. (It also blocks two attacks by accident: R4-4's MySQL form without backticks, and R4-5's without parentheses.)

**Direction for all six.** The guard decides from text in two languages at once: the lexer's tokens and substring matching on normalised text. Each gap is a place where they, or the server, disagree. Decide everything from one token stream; treat anything the lexer can't classify (control characters, `U&`, non-ASCII outside quotes, a string where an identifier belongs, `{`) as opaque and refuse; check the opaque flag before any early return; require the target of every write to be un-aliased; and treat `CASE … END` as a nested group.

### R4-15: Low. A tenant can claim a central domain

**Test:** `r4_15_a_tenant_can_claim_a_central_domain`.

`TenantDomain::attach` (`src/default_tenant/mod.rs:119-129`) stores any host for any tenant. With `central_domains = ["app.example.test"]`, attaching `APP.Example.test:443` succeeds and `find_domain` then resolves the central host to that tenant, so routes behind `InitializeTenancy` with `DomainResolver` run as that tenant on the central domain. It needs an application that lets tenants attach domains without checking them. **Direction:** refuse `TenancyConfig::is_central_domain(host)` in `attach` and in `find_domain`, and refuse an empty host.

### R4-16: Low. MySQL migration locks are server-wide

**Test:** `r4_16_one_tenant_can_hold_another_tenants_migration_lock`.

The lock name is a fixed function of the database name (`src/migrations.rs:492`), `GET_LOCK` names are shared by the server, and the migrator waits with no timeout (`:563-579`). SQL running as tenant A took tenant B's lock, and B's migration was still waiting three seconds later. It needs raw SQL in a tenant scope. **Direction:** a finite timeout with a clear error; R4-7's per-tenant users don't help here, since `GET_LOCK` needs no privilege.

## Earlier fixes that do not hold

| Earlier finding | Status on the new drivers |
|---|---|
| F4 and F9 (a tenant is never the central database; the central and template databases are never dropped) | **Doesn't hold on MySQL where names fold case: R4-9.** Holds on PostgreSQL, and on SQLite on this machine |
| R3-4 (the central rule reads every way to name a table) | **Doesn't hold on any driver: R4-8.** Parenthesised references on all three, plus one or more forms per driver |
| REVIEW-3's dollar-quote suspicion ("was a hole; fixed") | **Doesn't hold on PostgreSQL: R4-5.** `(title \|\| $é$) and posts.tenant_id = 'tenant_a' and ($é$ <> 'x')` passes as scoped, because the lexer reads a tag as ASCII only (`src/sql.rs:658-663`) while PostgreSQL allows bytes above 0x7f. And `DO $$ BEGIN DELETE FROM posts; END $$` is skipped as a literal, so the guard sees no tenant table and returns before the opaque check (`src/single_guard.rs:82-84`) |
| R3-3 (a predicate inside a comment doesn't scope a delete) | **Doesn't hold where the comment's end is read differently: R4-3**, on PostgreSQL and MySQL |
| R2-3 (updates through a table alias) | Holds for updates on all three. **Deletes through an alias aren't covered: R4-2** |

The ten highest-severity earlier findings, re-run on MySQL and SQLite through the existing suites, which run unchanged on each driver: F1, F2, F3 (both tests), F4 (both tests), F5, F6, F8, R2-1, R2-2, R2-3, R2-4 and R2-6. Every one passed on both drivers with a server URL set and nothing skipped. F2's SQLite form is a `vfs=memdb` template, since SQLite has no `dbname`; I checked `sqlx-mysql-0.9.1/src/options/parse.rs` and MySQL URLs have no parameter that changes the database (`socket` changes the transport only), so `with_database` is sufficient there.

## Unverified suspicions

No failing test for these.

1. **A pre-beta.3 PostgreSQL tenant becomes not ready during `tenants:migrate`.** It has `tenant_migrations` and no marker, so it's ready by the fallback. `mark_provisioning` then inserts `provisioning` (`src/provisioning.rs:127-143`), and until `write_ready`, new registrations in other processes get 503. If a migration fails, it stays that way. The doc comment says provisioning never makes a ready tenant unready; for these tenants it does.
2. **`mark_ready` is by connection name, not by registration.** A provisioning run that finishes after a deprovision and a second provision of the same tenant have started would mark the second run's half-migrated entry ready (`src/connections.rs:468-472`). I couldn't make the interleaving deterministic.
3. **A failed provisioning run forgets the connection under a concurrent run** (`forget_unready`, `src/connections.rs:476-485`). The concurrent run's queries then fail. Fails closed.
4. **A ready MySQL tenant whose later migration fails part-way stays ready** and is served with the half-applied schema. By design, but it's the state the brief asks about: yes, it's served; `status` and re-runs report `PartiallyApplied`; and `provisioning::mark_ready` will mark anything ready, with no check.
5. **A MySQL central URL with no database** has no protected name (`central_database` is `None`), so nothing refuses a tenant whose database is the schema the application uses for central tables by qualified name.
6. **MariaDB behind a `mysql://` URL.** The boot check refuses `Driver::MariaDb`; I didn't find out whether the framework reports that driver from the URL scheme or from the server, and had no MariaDB to try.
7. **`sqlite_directory` that is a symlink** is resolved afresh on every registration and every `from_config()` (`src/connections.rs:368-369`, `src/database/sqlite.rs:85-94`), so repointing it moves later tenants silently. The "must still canonicalise to the same path" check holds only within one manager value.
8. **The central SQLite file reached through a symlink with another stem** isn't recognised as central: the protection compares stems.
9. **`AnyConnection::typed()`** hands out the raw `SQLx` pool, which no hook sees. Worth one sentence in the docs.
10. **Whether the panic in R4-6 leaves anything locked** in the framework's connection handling.
11. **PostgreSQL before 15** lexes `0or` as `0 or`; the lexer reads one literal, hiding an `OR`. PostgreSQL 18 rejects it.
12. **`verify_tenant_database = false`** turns off the readiness check as well as the identity check. The docs present it as for tests only.

## Areas attacked and found sound

| Area | What was tried | Evidence |
|---|---|---|
| SQLite paths | Traversal and absolute names, symlinked and hard-linked database files, a directory swapped for a symlink (existing tests); sidecar and lock files that are symlinks out of the directory (the drop stops, the target and the link survive); a name differing only in case; hostile names on every manager | `sound_sqlite_drop_never_removes_a_file_through_a_sidecar_or_lock_symlink`, `sound_sqlite_refuses_a_file_that_differs_only_in_case`, `tests/drivers.rs` |
| SQLite identity | The central file spelled with a percent-escape, a `./` segment and query parameters is still recognised (enter, provision and deprovision all refuse, and the file survives). Two tenants can't share a file: keys are lower-case ASCII, names can't contain `.`, so no name equals another's sidecar. `SQLx` accepts only `mode`, `cache`, `immutable` and `vfs`, as NOTES.md says | `sound_sqlite_central_file_is_recognised_through_other_spellings` |
| Write guard | 21 statements common to all drivers and 11 to 19 per dialect are refused outright: several statements per call, vertical tabs, `INSERT … SELECT`, upserts on each driver, `REPLACE`, CTEs that write or wrap a write, `MERGE`, multi-table `UPDATE` and `DELETE` forms, `UPDATE … FROM`, subqueries assigning the tenant column, predicates under `NOT`, `IS NOT TRUE`, `= false`, `EXISTS`, `IN`, both MySQL `sql_mode` readings of quotes and backslashes, bracket and backtick tricks, DDL. Five ordinary scoped writes are allowed | `sound_the_write_guard_refuses_these_on_each_driver` |
| PostgreSQL `standard_conforming_strings = off` | By reasoning: the guard's strings are never longer than the server's, so the guard sees more SQL than runs, never less, and the predicate must be followed by its exact literal | not tested live |
| Cross-database on PostgreSQL | Qualified names from a tenant connection | `r4_7` passes there |
| The not-ready path | No database, an empty database, and a marker saying `provisioning`: the request gets 503 even with `unresolved = Central`; `tenancy::run` and `TenantEntry::run` return `TenantNotReady` without polling the body; `tenants:migrate:status` exits 1. Jobs: `TenantAware` propagates the error (`src/jobs.rs:263`). Streams and the cache need a scope, which is never entered | `sound_a_tenant_that_is_not_ready_never_falls_through_to_central`, `tests/lifecycle.rs` |
| Provisioning races | Two provisions at once; deprovision during a request; a crash after create, after the marker, and during migrations (each leaves a state `readiness` reports as not ready, apart from R4-10's no-marker case) | `tests/lifecycle.rs`, reading |
| Name validation and limits | 63 bytes, 64 and 128 characters at the boundary; quoting can't be escaped by a validated name | `tests/drivers.rs` |
| MySQL lock names | No collision between tenants (a hash of the database name), and a prefix the application is unlikely to share. But see R4-16 | reading |
| SQLite lock file | Path checked like the database's, removed by deprovision, no deadlock after a crash | `tests/drivers.rs` |
| Tenant domains | One normal form for storing and looking up; a host belongs to one tenant in every spelling; a domain needs a tenant row; rows go with their tenant on all three drivers; lookalike hosts, double dots, non-numeric ports and punycode don't resolve | `sound_tenant_domains_are_unique_normalised_and_follow_their_tenant` |
| `tenant_finder!` | Can't skip or repeat a tenant: every page is checked to ascend after the cursor, so a disagreement is an error (R4-14), never a silent skip. Unusual column names end in a SQL error |  reading |
| Signup | A reserved key (central or template) is refused by `provision`; a taken key by the example's unique index; racing signups by that index and `O_EXCL`/`CREATE DATABASE`. An orphaned database isn't: R4-13 | `tests/lifecycle.rs`, `r4_13` |

## Not tested, and why

- **MariaDB, MySQL 8.4, MySQL with `lower_case_table_names=0`** (Linux, where R4-9 shouldn't reproduce), and PostgreSQL before 18: only this machine's servers were used, and nothing was installed.
- **A case-sensitive file system, and Windows.** `checked_file`'s hard-link check and my symlink tests are Unix-only.
- **Two real processes.** R4-11's second process is simulated.
- **A symlink swapped between `checked_file` and the open inside `create` or the lock file.** A true race; I didn't build a harness for it. R4-12 shows the larger gap.
- **MySQL with `ANSI_QUOTES`, `NO_BACKSLASH_ESCAPES` or `PIPES_AS_CONCAT` set on the server.** The lexer's two readings were tested as text only.
- **Redis.** Not in this diff; the existing Redis test ran and passed.
- **The example application's own test suite and `smoke.sh`.** It's a separate crate whose `.env` on this machine points at the developer's own example databases. `smoke.sh` expects an empty central database, and one test creates the `acme` tenant database, which already exists there. I read its signup route and tests and didn't run them.

## The docs' support table

`docs/guide/introduction.md:8-12`:

- **PostgreSQL, database per tenant: "Supported".** Fair.
- **MySQL, database per tenant: "Supported", with "a database per tenant on any driver" named as a boundary the database enforces.** Not accurate. With the grant `docs/database/mysql.md` recommends, the database enforces nothing between tenants (R4-7). The page should say that a tenant connection can name any tenant's database and the central one, and that this mode on MySQL is application-level isolation unless each tenant has its own MySQL user. It should also warn against a central database named with the tenant prefix (R4-9), and note that key order depends on collation (R4-14, which applies to PostgreSQL too).
- **SQLite, database per tenant: "Supported".** Overstated. `docs/database/sqlite.md` says every file the package opens is checked to resolve inside the directory; that's true at registration and not afterwards (R4-12), `ATTACH` isn't mentioned (R4-7), and nothing says that dropping a tenant from another process leaves running processes serving the old file (R4-11).
- **Single database: "Experimental … cannot stop a raw or unscoped query from crossing tenants" on all three.** Honest, and the right label given R4-1 to R4-6.
- `docs/database/creating-and-removing-tenants.md` says a not-ready tenant never falls through to central or another tenant. True (see the sound test). It should add that readiness is per process and cached, and that `provision` adopts an existing database.

## Quality bar with `tests/review4.rs` added

| Check | Result |
|---|---|
| `cargo fmt --check` | passes |
| `cargo clippy --all-targets --all-features -- -D warnings` | passes |
| `cargo clippy --lib --no-default-features --features "<driver>,testing,default-tenant" -- -D warnings`, each driver | passes |
| `cargo test --all-features` (tests and doc tests) on SQLite | 323 passed, 0 failed, 20 ignored |
| the same on MySQL | 323 passed, 0 failed, 20 ignored |
| the same on PostgreSQL | 323 passed, 0 failed, 20 ignored |

The 20 ignored are this review's 16 findings and the 4 known limits from earlier reviews. `cargo doc --no-deps --all-features` with `RUSTDOCFLAGS="-D warnings"` also passes, as do the 72 doc tests on their own.

## Databases on this machine

- Listed before the first run and after the last on both servers, connected only as `tenancy_test`: **both lists are identical.** MySQL showed no `tenancy_test_*` database before or after. No Redis key with the `tenancy_test_` prefix existed before or after. Nothing was installed or started.
- PostgreSQL had four `tenancy_test_example*` databases at the start, owned by `tenancy_test` (the example application's, from the Herd guide). The test suites' own `sweep` drops every leftover `tenancy_test_*` database, these included, so I dumped them with `pg_dump` first and restored them with `pg_restore` at the end. **They were dropped and recreated during the review.** Their table counts match; I didn't compare rows. Any run of the suite on PostgreSQL will drop them again.
- My probe databases (`tenancy_test_r4probe*`) were swept by the suites. SQLite work stayed in each test process's own temporary directory, which the existing helper leaves behind; path-escape targets were directories inside it.

## Would I publish?

- **PostgreSQL: yes**, as a beta, database per tenant as supported and single database as experimental.
- **MySQL: not with the current support table.** Yes once database-per-tenant on MySQL is described as application-level isolation (or gets per-tenant users) and R4-9 is fixed. Single database: yes, as experimental.
- **SQLite: not with the current support table.** Yes once R4-11 is fixed or the mode is labelled experimental and single-process, with `ATTACH` and R4-12 documented. Single database: yes, as experimental.
