# Security reviews

## Introduction

This page is the history of the package's security reviews: what each one looked at, what it found, and what was done about it. Every review had one question: **can one tenant read, write or affect another tenant's data, or can tenant-scoped code run with no tenant or the wrong one?**

Each finding came with a test that asserts the safe behaviour, so it failed until the finding was fixed. Nothing under `src/` was changed by a reviewer. Finding IDs (`R4-7`, `V7-1`) appear here, in the changelog and in [Known limits](/project/known-limits), where a limit a review found points back to its evidence.

## Which releases were reviewed {#which-releases-were-reviewed}

The package was reviewed three times before its first release, a fourth time before 0.1.0-beta.3, which added MySQL, SQLite and the tenant lifecycle (whose fixes were then verified), a fifth time before 0.1.0-beta.4 (whose fixes were also verified), a seventh time before 0.1.0-beta.7 (whose fixes were also verified), and an eighth time before 0.2.0-beta.3. Newest first:

**0.2.0-beta.3 was reviewed by REVIEW-8**, before release, by a reviewer who didn't write the package. It covered the pending tenant databases, database servers, lifecycle events, backup and restore, and the identity compare-and-set, on PostgreSQL, MySQL and SQLite. It found no way for a request for one tenant to be served another tenant's database. Its findings were fixed or documented before release: see [Eighth review](#eighth-review). Pending databases and database servers ship without an Experimental label on the strength of it.

**0.2.0-beta.2 wasn't independently reviewed.** Like 0.1.0-beta.8 and beta.9, it adds features beside the isolation code without changing it. Two are marked experimental for that reason. Scheduled deletion drops tenant databases and accounts unattended, from the scheduler, and has not had an independent review; it deprovisions through the same code as `Tenants::deprovision`, and calls the application's handler only once a tenant's database and accounts are gone. Login handoff signs a user in on a tenant's domain from a token made on the central domain, and has not had an independent review; it redeems tokens with exactly impersonation's checks, which REVIEW-5 covered.

**0.1.0-beta.9 wasn't independently reviewed.** Like 0.1.0-beta.8, it adds features beside the isolation code without changing it. Resource syncing, which writes into every tenant holding a copy, is marked experimental for that reason. Its writes happen inside each tenant's scope, through the application's own tenant models.

**0.1.0-beta.8 wasn't independently reviewed.** It adds features beside the isolation code without changing it: the tenant guards, connections, provisioning, per-tenant accounts, locks and database managers are as reviewed for 0.1.0-beta.7. Its new commands enter tenants only through the existing scope, and `tenants:restore`, which drops and recreates a tenant's database, is marked experimental for that reason.

**0.1.0-beta.7 was reviewed by REVIEW-7**, before release. It adds [a PostgreSQL role per tenant](/database/postgresql#a-postgresql-role-per-tenant), the server-side fix for 0.1.0-beta.6's finding. Each statement from that finding was sent raw on a tenant connection, with the package's refusal switched off, on PostgreSQL 18.6, and the server refused each one that reaches beyond the tenant's own data; see [What the server refuses](/database/postgresql#what-the-server-refuses). The review then attacked the roles themselves: see [Seventh review](#seventh-review).

**0.1.0-beta.6 fixes a finding in released code, made outside the reviews.** On PostgreSQL in database-per-tenant mode, a tenant connection could run server-wide statements its role allowed, such as dropping another tenant's database. The reviews had taken PostgreSQL's per-database connections as the boundary, and that holds for rows only. See the changelog's Security section for 0.1.0-beta.6, and [What a tenant connection's role can do](/database/postgresql#what-a-tenant-connection-s-role-can-do).

**0.1.0-beta.5 wasn't reviewed again.** It changes no package code: it pins `laravel-rust` 0.1.5, whose changes were compared file by file against what the package relies on (NOTES.md, "Re-pin to 0.1.5").

**0.1.0-beta.4 was reviewed by REVIEW-5**, which covered its seven features: the database identity, per-tenant MySQL users, impersonation, tenant storage, maintenance mode, `tenants:seed` and `tenants:migrate-fresh`, and tenant URLs. Its findings were fixed or documented before release, and the fixes verified: see [Fifth review](#fifth-review) and [its verification](#verification-of-the-fifth-review-s-fixes).

## The reports {#the-reports}

The full reviews, with every finding, its evidence and the author's record of each fix, are in the repository:

| Review | Reviewed | Reviewer | Evidence |
|---|---|---|---|
| [REVIEW.md](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/REVIEW.md) | 1st December 2026, commit `cd2af12` (milestone 6), `laravel-rust` 0.1.2 | The agent that wrote the package, attacking it as an outsider would | [`tests/review.rs`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/tests/review.rs) |
| [REVIEW-2.md](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/REVIEW-2.md) | 1st December 2026, commit `e8f522b`, `laravel-rust` 0.1.2 | A reviewer who did not write the package | [`tests/review2.rs`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/tests/review2.rs) |
| [REVIEW-3.md](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/REVIEW-3.md) | 1st December 2026, commit `74cf7e9`, `laravel-rust` 0.1.2 | A reviewer who did not write the package; scope: the fixes for the first two reviews | [`tests/review3.rs`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/tests/review3.rs) |
| [REVIEW-4.md](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/REVIEW-4.md) | 2nd December 2026, branch `beta-3` at `2bdafeb`, `laravel-rust` 0.1.4 | A reviewer who did not write the package; scope: 0.1.0-beta.2 to beta.3 (MySQL, SQLite, both modes on every driver, the tenant lifecycle) | [`tests/review4.rs`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/tests/review4.rs), and the fixes' own tests in [`tests/review4_fixes.rs`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/tests/review4_fixes.rs) |
| [REVIEW-5.md](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/REVIEW-5.md) | 2nd December 2026, branch `beta-4` at `93efa14`, `laravel-rust` 0.1.4 | A reviewer who did not write the package; scope: the seven features of 0.1.0-beta.4 | [`tests/review5.rs`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/tests/review5.rs) |
| [REVIEW-5-VERIFY.md](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/REVIEW-5-VERIFY.md) | 2nd December 2026, branch `beta-4` at `1db0e58`, `laravel-rust` 0.1.4 | A reviewer who did not write the package; scope: the fixes for REVIEW-5 | The end of [`tests/review5.rs`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/tests/review5.rs), under "Verification of the fixes" |
| [REVIEW-4-VERIFY.md](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/REVIEW-4-VERIFY.md) | 2nd December 2026, branch `beta-3` at `5f89263`, `laravel-rust` 0.1.4 | A reviewer who did not write the package; scope: the fixes for REVIEW-4 | [`tests/review4_verify.rs`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/tests/review4_verify.rs) |

The seventh and eighth reviews' tests are in [`tests/review7.rs`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/tests/review7.rs), [`tests/review7_verify.rs`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/tests/review7_verify.rs), [`tests/review7_followups.rs`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/tests/review7_followups.rs) and [`tests/review8.rs`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/tests/review8.rs); their findings are summarised [below](#seventh-review).

## First review

Fourteen findings (F1 to F13, and F1b), one critical and four high. The critical one: **sessions weren't bound to a tenant**, so a login on tenant A was accepted on tenant B. The high ones: in single-database mode, a user of one tenant was accepted on another through remember-me cookies, password login and API tokens; a template URL with `?dbname=` sent every tenant to one database; writes from `for_tenant()` and upserts didn't check the tenant column; and an empty `database_prefix` let a tenant key name any database.

**Outcome:** `BindSessionToTenant`, `TenantUsers` and `EnsureUserBelongsToTenant`; the template and prefix are refused at registration and boot; `JobTenant::scope` for `failed` hooks and callbacks; tenant-segmented cache stores; connection names checked against their tenant; `tenants:drop-database` restricted to known tenants or `--orphan`. Relations not being tenant-scoped in single-database mode (F12) is deferred to row-level security in 0.2.

## Second review

Eight findings (R2-1 to R2-8), two high, both in database-per-tenant mode. **The tenant key and the tenant connection were two separate task-locals, and the framework could reset one without the other.** A job run inline kept the key but queried the central database, so `for_tenant()` and `TenantRef::load` returned central rows (R2-1). A streamed response body ran after the scope had ended and sent central rows to a tenant's client (R2-2). In single-database mode, the write guard was a string match the query builder got past, and a scoped `truncate` emptied every tenant's rows.

The reviewer's verdict was not to publish as it stood, and to keep single-database mode behind its experimental warning.

**Outcome:** the scope became one value, the key with its connection, and every tenant helper checks it through `tenancy::checked_key()` (fails closed with `ScopeConnectionMismatch`). `tenancy::stream` re-enters the scope for streamed bodies. The single-database write guard became an allowlist. The central-connection rule and `tenants:doctor` were added. Host normalisation, tenant-bound signed URLs, lowercase-only keys and the default-cache boot check followed from its other findings and suspicions.

**Fixed upstream in `laravel-rust` 0.1.5:** the framework itself now refuses a `truncate` on a query with a filter, join, `having`, order, limit or offset ([laravel/rust-framework#423](https://github.com/laravel/rust-framework/pull/423)), so a scoped `truncate` no longer empties the whole table in any application. The package keeps its own refusal as a second layer: in single-database mode it still refuses `truncate` and raw `TRUNCATE` on a tenant table inside a tenant scope, which the framework allows for an unfiltered query. R2-4's test passes either way.

## Third review

Five findings (R3-1 to R3-5), none critical or high. **Its verdict: database-per-tenant mode is safe to publish as a beta.** The unified scope, `tenancy::stream`, the connection registry, tenant-bound signed URLs, lowercase-only keys and host normalisation all held. The medium finding was in single-database mode: a password change through `TenantUsers` left a spare write token that let the next unchecked update through (R3-1). It also asked that the documentation stop suggesting the write guard stops raw SQL.

**Outcome:** write tokens authorise exactly the task's next statement and nothing survives a completed or failed write (R3-1); the SQL lexer reads every way the review found of naming a table (R3-3, R3-4); the scope check now runs when each query executes, so a `for_tenant()` builder awaited after its scope fails closed (R3-5). A model whose key is reassigned (R3-2) is a documented limit of single-database mode until row-level security. The `UserProvider` tripwire was added for re-pins.

## Fourth review

Sixteen findings (R4-1 to R4-16) and twelve unverified suspicions, none critical (no cross-tenant or out-of-directory access with default configuration and ordinary application code). **Its verdict: publish PostgreSQL's database-per-tenant mode as supported; not MySQL's or SQLite's.** On PostgreSQL it found no way for one tenant to reach another's database.

The findings that shaped the release:

- **On MySQL a tenant connection reached every tenant's database by naming it, and on SQLite by `ATTACH` (R4-7, high on MySQL).** Every MySQL tenant connection logs in as one user, and a SQLite connection can open any file. The database doesn't enforce the boundary on either.
- **The central-database protection compared names byte for byte (R4-9).** Where MySQL folds case, a central database differing from a tenant's only in case was provisioned into, served, and dropped by deprovisioning.
- **Provisioning a new tenant adopted an orphaned database (R4-13)**, with the previous owner's data, through the example's signup route.
- **Readiness was cached per process and never checked again (R4-11)**: a database another process dropped and recreated was still served, and on SQLite the deleted file's rows. SQLite's path check ran only at registration (R4-12).
- **Two valid keys stopped every command that walks tenants (R4-14)**: the finder paged in the database's collation, which orders `-` and `_` differently from their bytes.
- Smaller ones: a half-migrated database with no marker counted as ready (R4-10); the central rule missed table references the lexer couldn't read (R4-8); six ways past the single-database write guard, one of them a panic (R4-1 to R4-6); a tenant could claim a central domain (R4-15); and one tenant could hold another's MySQL migration lock indefinitely (R4-16).

**Outcome:** the support table says what the review found. PostgreSQL database per tenant is supported; MySQL and SQLite database per tenant are experimental, described as application-level isolation. On those two drivers a backstop on tenant connections refuses statements that name another database (MySQL) and `ATTACH`, `DETACH` and `VACUUM INTO` (SQLite), and says it's a backstop; per-tenant MySQL users are planned for 0.2. The protections compare as the server and file system do (case, `SCHEMA_NAME`, device and inode). `Tenants::provision` creates new tenants only and fails when the database exists; `Tenants::resume_provisioning` continues existing ones and never adopts a ready database without an opt-in. Each tenant database carries a random identity, checked again on an interval, after a failed query, and on SQLite (with the path and inode) on every scope entry and by every new pool connection. The "has tenant migrations, so ready" fallback is gone except for fully migrated PostgreSQL tenants from before beta.3, with `tenants:mark-ready` for upgrades. Keys are walked in byte order, and the built-in `tenants.key` column is binary. The central rule matches declared tables as words anywhere. The write guard decides everything from one token stream and refuses what it can't classify. Central domains and empty hosts are never a tenant's; the MySQL migration lock has a finite timeout; reserved keys (`www`, `admin`, …) are never tenants.

Of the suspicions, a pre-beta.3 PostgreSQL tenant could become not ready during `tenants:migrate`, provisioning marked a tenant ready by connection name rather than by registration, a MySQL central connection with no database protected nothing, a MariaDB server behind a `mysql://` URL wasn't refused, and a repointed `sqlite_directory` symlink moved tenants: each is fixed, with a test. Turning off `verify_tenant_database` no longer turns off the readiness check. A ready tenant whose later migration fails stays ready, by design, and is documented.

Every finding's test (`r4_*`) passes on PostgreSQL, MySQL and SQLite. Four of them were changed with their fixes, each saying why in the test: R4-6 expects a refusal rather than success (a name outside ASCII can't be classified), R4-11 allows one failed query within the revalidation interval on PostgreSQL and MySQL before the refusal, R4-16 sets a one-second lock timeout, and the not-ready test resumes provisioning rather than create a database that exists.

## Verification of the fourth review's fixes

A check of the fixes, not a new review. Of the sixteen findings, nine were closed, six partly closed, and one (R4-7) open by design on MySQL and relabelled. It found eight new findings, two medium and six low, none critical or high. **Its verdict: publish every driver as labelled**, PostgreSQL database per tenant as supported and the rest as experimental, once three sentences in the docs were corrected.

| Finding | Severity | Status in 0.1.0-beta.3 |
|---|---|---|
| **V-8**: a forwarded host through a trusted proxy chose the tenant (every driver, both modes, **0.1.0-beta.1 onwards**, for anyone who trusted a proxy) | Medium | **Fixed.** Tenants come from the `Host` header; forwarded hosts are opt-in (`HostSource::ForwardedHost`) and refused when there's more than one. See [Behind a proxy](/features/custom-domains#behind-a-proxy) |
| **V-7**: an orphaned database still reaches the next tenant with its key | Medium | **Open until 0.1.0-beta.4.** Documented in [Orphaned databases](/database/creating-and-removing-tenants#orphaned-databases) and [Known limits](/project/known-limits); `tenants:doctor` reports orphans |
| V-1: `case` and `end` as names unbalanced the write guard (MySQL, SQLite; single database) | Low | Fixed |
| V-2: a NUL byte in a comment ended the statement early on SQLite (single database) | Low | Fixed: a NUL is refused everywhere the package reads SQL |
| V-3: SQL inside a string (`DO '…'`, `PREPARE … FROM '…'`) ran unread (PostgreSQL, MySQL; single database) | Low | Fixed: `DO`, `PREPARE`, `EXECUTE` and `DEALLOCATE` are refused in a tenant scope |
| V-4: a prepared statement reached another tenant's database (MySQL; database per tenant) | Low | Fixed, as V-3 |
| V-5: another tenant's schema was listed through `SHOW … FROM` (MySQL; database per tenant) | Low | Fixed. `information_schema` still lists every schema the user can see, as the [MySQL page](/database/mysql#isolation-between-tenants) says |
| **V-6**: inside the revalidation interval, a database being provisioned again is served (PostgreSQL, MySQL) | Low | **Open until 0.1.0-beta.4.** Documented in [Readiness is per process](/database/creating-and-removing-tenants#readiness-is-per-process); the same key's new database, never another key's |

Both open findings were closed in 0.1.0-beta.4 by the same change, a database identity stored on the tenant row, for tenants that store it; untracked tenants keep the old behaviour and a one-time warning. See [Database identity](/database/database-identity). Every finding's test in `tests/review4_verify.rs` now runs, none ignored, and passes on PostgreSQL, MySQL and SQLite.

## Fifth review

Nine findings (R5-1 to R5-9), three medium and six low, none critical or high: none gave cross-tenant access, another user's session or out-of-prefix file access with the default configuration and ordinary application code. As a tenant's own MySQL user, with the package's SQL backstop off, the reviewer reached no other tenant's database and not the central one, which is what makes MySQL database-per-tenant mode **supported with `mysql_tenant_users` on** (experimental without it). Its verdict was to publish every mode as labelled.

| Finding | Severity | Status in 0.1.0-beta.4 |
|---|---|---|
| **R5-1**: an orphaned database whose marker the previous owner set to `provisioning` was adopted by the next tenant with its key, through the `ProvisionTenant` job | Medium | **Fixed.** The tenant's row is the authority: a new database's identity is stored on the row before the database is created, and an existing database is continued only when its marker carries the stored identity. See [Database identity](/database/database-identity) |
| **R5-2**: an orphaned database whose marker had no identity was adopted through `tenants:migrate` | Medium | **Fixed**, as R5-1: a tenant with no identity stored never continues an existing database, whatever its marker says. Only `tenants:record-identity`, run by an operator, adopts one |
| **R5-7**: on MySQL, a look-alike domain (`àcmé.test`) resolved another tenant's host (`acme.test`), and blocked its owner from attaching it | Medium | **Fixed.** Domains are lower-case ASCII only (punycode for IDNs), the column compares bytes, and the lookup checks the row exactly. See [Custom domains](/features/custom-domains) |
| R5-3: a tenant with raw DDL in its own database made itself immune to `tenants:down` | Low | **Documented** in [Known limits](/project/known-limits) and [Maintenance mode](/features/maintenance#where-the-state-lives): maintenance and readiness aren't enforceable against code that can run arbitrary SQL in its own database. Only that tenant is affected |
| R5-4: `tenants:migrate-fresh` brought a tenant out of maintenance | Low | Fixed: the state is carried to the new database |
| R5-5: tenant URLs were built on a central domain, or on another tenant's subdomain | Low | Fixed: `urls` refuses both, and `TenantDomain::attach` refuses another tenant's subdomain |
| R5-6: code in one tenant's scope could create an impersonation token for any tenant | Low | Fixed: `Impersonation::create` is refused inside any tenant scope. The [impersonation page](/features/impersonation) now opens with who authorises impersonation: the application, not the package |
| R5-8: a tenant's MySQL password reached query listeners in clear text | Low | Fixed: the server generates the password, which never appears in a statement. The fix introduced V5-2, below, also fixed |
| R5-9: a tenant whose stored password couldn't be decrypted kept its MySQL account after deprovisioning | Low | Fixed: the account is dropped by name; a failed drop is reported and listed by `tenants:doctor` |

The review's string-equality audit then found two more places a security-relevant value was matched by a collation, both fixed: `Tenants::find` (and every lookup by key) now refuses a tenant whose key isn't exactly the one asked for (`FinderReturnedOtherTenant`), and the `tenant_database_users` key and user name columns compare bytes. Its test for R5-3 stays ignored, as a documented limit; every other finding's test passes on PostgreSQL, MySQL and SQLite.

## Verification of the fifth review's fixes

A check of the fixes, not a new review. Of the nine findings, eight were closed and one (R5-3) is open by design and documented. It found one new finding, medium, and confirmed one documented limit with a test. **Its verdict: publish every mode as labelled, except MySQL with `mysql_tenant_users`, until V5-2 was fixed.** It was fixed before release, so MySQL database per tenant with per-tenant users is supported in 0.1.0-beta.4.

| Finding | Severity | Status in 0.1.0-beta.4 |
|---|---|---|
| **V5-2**: rotating one tenant's MySQL password three or more times in one process stored a password that didn't work, then left the account accepting an **empty password** (MySQL with `mysql_tenant_users`; introduced by the fix for R5-8) | Medium | **Fixed.** The rotation ran through a cached prepared statement, and MySQL 9.7.4 mishandles a re-executed prepared `ALTER USER … IDENTIFIED BY RANDOM PASSWORD RETAIN CURRENT PASSWORD`, as the `mysql` client alone shows (9.7.4 and 8.4.13 alike). Account statements are now sent as text and never prepared; a new password is logged in with, and an empty one tried, before it's stored, and the account is locked if either check fails; a rotation whose password can't be stored gives the account back the stored one; after any failed account statement the account is checked for an empty password and locked if it accepts one; and `tenants:doctor` lists tenants with a missing or empty credential. See [MySQL](/database/mysql#a-mysql-user-per-tenant). Its test rotates one tenant ten times in one process |
| V5-1: two provisioning runs for one tenant at once can leave it refused by its own identity | Low | **Fixed in 0.2.0-beta.3**: the identity store is a compare-and-set, and the losing run fails with `IdentityConflict` having created nothing. See [Two runs for one tenant at once](/database/creating-and-removing-tenants#two-runs-for-one-tenant-at-once) |

It also asked for three changes, all made: `tenants:record-identity` gained `--dry-run` and now says whether it recorded the identity a marker carried or wrote a new one; new identities come from `laravel::str::random`, the operating system's secure generator, rather than the standard library's hasher (earlier releases hashed a counter, the time and the process ID with the standard library's randomly keyed hasher; identities they made stay valid, since any marker identity of 1 to 64 ASCII letters and digits is read as one); and the [impersonation page](/features/impersonation#the-tenant-scope-refusal-catches-mistakes-not-deliberate-code) now says that tenant-scoped code can still create a token through `tenancy::central`, because the refusal exists to catch mistakes, not to stop deliberate code.

The test for R5-3 stays ignored, as a documented limit; every other finding's test, V5-1's and V5-2's included, passes on PostgreSQL, MySQL and SQLite.

## Seventh review

Twelve findings (R7-1 to R7-12) in the PostgreSQL role per tenant, one high, six medium and five low. Ten were fixed before release; two (R7-10 and R7-11) are answered in the documentation. Where a finding's weakness also existed on MySQL with per-tenant users, it was fixed there too. Its tests are in `tests/review7.rs`.

| Finding | Severity | Status in 0.1.0-beta.7 |
|---|---|---|
| **R7-1**: with `tenant_temporary_tables` on, a temporary object shadowed what an unpinned `SECURITY DEFINER` routine looked up, so a tenant ran SQL as the admin account | High | **Fixed.** After every tenant migration run, and in `tenants:db-users` and `tenants:doctor`, such routines have `EXECUTE` revoked and the run fails, naming each and the fix. Its verification found two ways past the check (V7-1, V7-2, below); since then tenant roles get no `TEMPORARY` and `EXECUTE` is default-deny. See [Functions that run as the admin account](/database/postgresql#functions-that-run-as-the-admin-account) |
| **R7-2**: a tenant's role could take the migration advisory lock, and `tenants:migrate` waited forever | Medium | **Fixed.** With roles on, the lock is a table no tenant role can lock in any mode; on every driver the wait ends at `migration_lock_timeout` with an error naming the session holding it. MySQL's `GET_LOCK` had the same weakness: with per-tenant users it's a central lock row too. See [Migrations](/database/postgresql#migrations) |
| **R7-3**: `--rotate` discarded a working password when logging in failed for another reason | Medium | **Fixed**, on both drivers: only a password the server rejects is discarded, and only with `--rotate --repair`. Any other failure, or one that can't be decrypted, changes nothing |
| **R7-4**: `--rotate` and `--discard-old` read the stored credential before taking the lock, so together they left a dead credential | Medium | **Fixed**, on both drivers (MySQL had no lock at all): every change takes the tenant's lock, reads the row inside it, and ends by logging in with what's stored |
| **R7-5**: the roles advisory lock lived in a database tenant roles could connect to, so a tenant could block another's rotation and deprovisioning | Medium | **Fixed**: a row in the central `tenant_database_user_locks` table, which tenant roles can't reach; its wait ends at `migration_lock_timeout`, naming the holder. Deprovisioning removes it |
| **R7-6**: a rotation lost the tenant's large objects, which belonged to the old login role | Medium | **Fixed**: `--rotate`, `--repair` and `--discard-old` give them to the group. See [Rotating passwords](/database/postgresql#rotating-passwords) |
| **R7-7**: a missing login role wasn't reported or repaired | Medium | **Fixed**: `tenants:doctor` reports it, `tenants:db-users` makes it again. See [Missing roles](/database/postgresql#missing-roles) |
| R7-8: `--dry-run` didn't show everything the real run does | Low | Fixed: it shows grants, revokes, roles made again, repairs and what would fail |
| R7-9: an object another role owns failed `tenants:db-users` without saying what to do | Low | Fixed: the error names the object, its owner and the fix |
| R7-10: a running process keeps the old login role after a rotation | Low | **Documented**: [Rotating passwords](/database/postgresql#rotating-passwords) says the previous role works until `--discard-old` |
| R7-11: every tenant role can list every other tenant (database names, roles, sessions) | Low | **Documented**: [What every tenant role can see](/database/postgresql#what-every-tenant-role-can-see). PostgreSQL shows these to every role |
| R7-12: the `tenant_migrations` sequence was granted to tenant roles | Low | Fixed: the package's tables and sequences are never granted, and `PUBLIC` holds nothing on them |

The tests for R7-10 and R7-11 stay ignored, their assertions unchanged, as documented limits; every other finding's test passes on PostgreSQL 18.6.

## Verification of the seventh review's fixes

A check of the fixes, attacking each again. Ten of the twelve findings were fixed as reported, and R7-10 and R7-11 were documented. It found eight new findings: two high, both ways a tenant still ran SQL as the admin account through a `SECURITY DEFINER` routine when tenant roles could make temporary objects, two medium and four low. **Its verdict: don't release 0.1.0-beta.7 until V7-1 and V7-2 are closed.** Both were fixed before release with three layers: no tenant role gets `TEMPORARY`, the check reads `search_path` as the server does, and `EXECUTE` is default-deny. The tests run each attack unchanged, and again with `TEMPORARY` granted by hand, which shows the later layers hold without the first; with the layer each attack meets next switched off as well, the by-hand test fails. Its tests are in `tests/review7_verify.rs`.

| Finding | Severity | Status in 0.1.0-beta.7 |
|---|---|---|
| **V7-1**: the definer check read `search_path` as text, so `SET search_path = 'public, pg_temp'` (one quoted string: a single schema named `public, pg_temp`) passed, and a temporary type ran a tenant's SQL as the admin account | High | **Fixed.** The check splits the setting as the server does and accepts only `pg_temp` as the last element of its own; tenant roles are never granted `TEMPORARY` (`tenant_temporary_tables` is withdrawn: setting it stops the application booting, and `tenants:doctor` reports a tenant role that holds it); and `EXECUTE` is granted only on routines that pass the check. See [Functions that run as the admin account](/database/postgresql#functions-that-run-as-the-admin-account) |
| **V7-2**: a migration run that failed after a migration made an unpinned definer never reached the check, and default privileges had already made the routine executable | High | **Fixed.** `EXECUTE` is default-deny: `PUBLIC` holds it on none of the admin account's routines, now or by default, the tenant's role gets it only from a grant run that checked the routine, and a failed run takes it from any unpinned definer before it reports the failure. `tenants:db-users` applies this to existing tenants |
| **V7-3**: `idle_in_transaction_session_timeout` ended the migration lock's session part-way through a run, so two runs ran one migration at once | Medium | **Fixed**: the lock's session (and the central per-tenant lock's) sets the timeout to 0 for itself, and a run checks it still holds the lock before each migration and after the last, stopping with an error that says the lock was lost |
| **V7-4**: `--rotate` moved large objects in one transaction, one lock each, so past the server's lock table ("out of shared memory") they were stranded with a discarded role; the error then said to run `migrate` | Medium | **Fixed**: they move 1,000 to a transaction, before the switch, so a failure leaves the tenant on its current role; 100,000 objects rotate and are discarded in a few seconds. Only a missing table (`42P01`, `42S02`, naming it) says to run `migrate` |
| V7-5: large objects made before the switch belong to the admin account and are unreadable to the tenant's role | Low | **Documented** in [Known limits](/project/known-limits) and the upgrade guide, with the statements that move them; planned for the next feature release |
| V7-6: per-tenant lock connections aren't bounded by the central pool | Low | **Documented** in [Known limits](/project/known-limits), with the measured numbers; a bounded lock pool is planned |
| V7-7: the rotation docs still said processes register the tenant again after `readiness_revalidate_interval` | Low | Fixed |
| V7-8: the test suite's SQLite sweep removed directories it didn't make | Low | Fixed: only a directory named as the suite names its own, holding its free lock file, is removed |

It also found that an expired password (`VALID UNTIL` in the past) is answered by the server as a wrong one, so `--repair` treats it as one; that's documented in [Known limits](/project/known-limits). The tests for V7-5, V7-6 and the expired password stay ignored, as documented limits; every other test in the file passes on PostgreSQL 18.6.

## Eighth review

Fourteen findings (R8-1 to R8-14) in 0.2.0-beta.3's features, reviewed on branch `tenant-infra` at `718dd1c`: no high, five medium and nine low. Eleven were fixed before release and three (R8-6, R8-7, R8-10) are documented, with their recovery, in [Known limits](/project/known-limits). Its tests are in [`tests/review8.rs`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/tests/review8.rs). Each fix was shown to matter: its test passes, and fails again with the fix taken out.

| Finding | Severity | Status in 0.2.0-beta.3 |
|---|---|---|
| **R8-1** (MySQL): a tenant adopted by `tenants:db-users` kept views, routines, triggers and events defined by the admin account, through which its own account could read other tenants | Medium | **Fixed.** `tenants:db-users` makes each one again with the tenant's own account as definer (`--dry-run` lists them), `tenants:restore` does the same, and `tenants:doctor` reports any that remain. Affects 0.1.0-beta.4 to 0.2.0-beta.2, confirmed by test on 0.1.0-beta.10; running `tenants:db-users` on this release fixes existing tenants. See the CHANGELOG's Security section |
| **R8-2** (PostgreSQL, MySQL): after a tenant's server name was changed, deprovisioning, scheduled deletion, `drop-database` and `restore` destroyed a same-named database on the other server, and `backup` and `usage` read it | Medium | **Fixed.** Before any destructive or data-reading step, the database's marker must carry the tenant's stored identity; otherwise `DatabaseNotOwned`, naming both, and nothing is changed. A deprovision marks the database `dropping` before it clears the identity, so one that stops part-way is finished by running it again |
| **R8-3** (PostgreSQL, SQLite): a claim from the pending pool racing a deprovision reported a ready tenant that was then refused | Medium | **Fixed.** A deprovision holds the tenant's claim lock while the pool is on, so the two never interleave, and the claim reads the row again after its rename |
| **R8-4** (MySQL): with per-tenant users, `tenants:restore` dropped the database and then failed on any view or trigger; `tenants:backup` failed on a stored procedure | Medium | **Fixed.** Restore checks before dropping anything that the dump can be loaded (whose definers, by which account); PostgreSQL loads into a scratch database and swaps it in, MySQL loads as the definers' own account into a database marked as being restored, which a second run finishes. Backup logs in as the tenant's account. A failed restore leaves the live database, or is finished by running it again |
| **R8-5** (SQLite): a claim killed between the link and the unlink of its rename couldn't be finished or cleared, and stopped `pending-list` and `pending-clear` for the whole pool | Medium | **Fixed.** `tenants:pending-clear --stale` recognises that state and finishes the rename; a file the pool can't use is reported and the rest of the pool is listed and cleared |
| R8-6: a provisioning run killed between `CREATE DATABASE` and its marker can't be resumed | Low | **Documented** in [Known limits](/project/known-limits), with the recovery by hand; its test stays ignored |
| R8-7: a lifecycle listener that panics leaves a scheduled deletion half-done | Low | **Documented** in [Known limits](/project/known-limits) and [Lifecycle events](/features/lifecycle-events), with the recovery (fix the listener; the next sweep finishes); its test stays ignored |
| R8-8 (PostgreSQL, MySQL): the dump file was world-readable while it was written | Low | **Fixed.** The file is made `0600` under a random name before the tool writes to it |
| R8-9: a backup of a superseded database was refused only after the live database was dropped | Low | **Fixed.** Manifests record the identity and server, and restore checks them before dropping anything |
| R8-10: `--fill` counts rows a killed `pending-create` left in `creating` | Low | **Documented** in [Known limits](/project/known-limits), with the recovery; its test stays ignored |
| R8-11 (PostgreSQL, SQLite): `pending-clear --unrecorded` dropped any database under the prefix | Low | **Fixed.** Only one whose marker says `pending` |
| R8-12: `IdentityConflict` said nothing was created, and left the database the run had created | Low | **Fixed.** The run drops the database it created, and the message says what happened |
| R8-13 (PostgreSQL, MySQL): before `migrate` had run, the error for the missing `server` column didn't say to run it | Low | **Fixed.** The error and `tenants:doctor` say to run `migrate` |
| R8-14 (MySQL): the backup suite failed about one run in four on a colliding directory name | Low | **Fixed.** The option file's directory, and the tests' backup directories, have names no other run uses. A unit test making option files from 16 threads at once fails on the old names with the reported error; the MySQL backup suite passed 30 runs in 30 |

Older tests that asserted what R8-2 and R8-11 now refuse were changed to assert the refusal and the recovery: a deprovision of a database with no marker (`tests/review5.rs`, `tests/identity.rs`), `tenants:drop-database --orphan` of a database with no marker (`tests/review.rs`, `tests/review4_verify.rs`), and `--unrecorded` of a database that isn't pending (`tests/pending_tenants.rs`).

## Running the review tests

Each review's tests run with the rest of the suite. The finding tests that are still ignored are documented limits, and fail by design with `-- --ignored`:

```bash
TENANCY_TEST_DATABASE_URL=postgres://tenancy_test@127.0.0.1:5432/postgres cargo test --all-features --test review3
TENANCY_TEST_DRIVER=sqlite cargo test --all-features --test review4 --test review4_fixes --test review4_verify --test review5
```

See [Known limits](/project/known-limits) for everything that remains.
